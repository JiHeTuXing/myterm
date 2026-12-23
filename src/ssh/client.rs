//! The SSH engine: one actor task owns each connection.
//!
//! `russh` hands out a non-clonable [`client::Handle`], so the handle lives in a
//! dedicated task and everything else talks to it through [`Command`]s. That
//! keeps the UI thread free while still allowing many shell / SFTP / tunnel
//! channels to share a single TCP connection.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use russh::client::{self, ChannelOpener, Msg};
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::{load_secret_key, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::MethodKind;
use russh::{Channel, ChannelMsg, Disconnect, Pty};
use russh_sftp::client::SftpSession;
use serde_json::{json, Value};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use zeroize::Zeroizing;

use crate::config::{Tunnel, TunnelKind, WorkspaceConfig};
use crate::ssh::hostkeys;
use crate::ssh::workspace::{
    mount_command, start_sftp_service, unmount_command, SftpService, WorkspaceInfo,
    WorkspaceService,
};

type RemoteTargets = Arc<Mutex<HashMap<u16, (String, u16)>>>;

// ---------------------------------------------------------------------------
// Interaction with the user (passwords, passphrases, host keys)
// ---------------------------------------------------------------------------

/// Everything the UI needs to show when approving a server key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyInfo {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint: String,
    /// `Some(...)` when the host was already known with a different key.
    pub recorded: Option<String>,
}

impl HostKeyInfo {
    pub fn is_conflict(&self) -> bool {
        self.recorded.is_some()
    }
}

/// What the engine is asking the user about.
#[derive(Debug, Clone)]
pub enum Challenge {
    HostKey(HostKeyInfo),
    Password {
        host: String,
        username: String,
        /// Part of the identity: the same host on two ports is two sessions,
        /// and a password saved for one must not land on the other. The UI
        /// used to guess this by scanning open tabs and falling back to 22.
        port: u16,
        incorrect: bool,
    },
    KeyboardInteractive {
        host: String,
        username: String,
        /// Part of the identity, like `Password`'s: a password answered here is
        /// for one bookmark, and the same host on two ports is two bookmarks.
        port: u16,
        name: String,
        instructions: String,
        prompts: Vec<SecretPrompt>,
    },
    Passphrase {
        key: PathBuf,
        incorrect: bool,
    },
    /// The user chose "always trust" but the known-hosts file could not be
    /// written. The connection continues with a one-time acceptance.
    HostKeyNotSaved {
        host: String,
        port: u16,
    },
}

/// One `keyboard-interactive` question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretPrompt {
    pub text: String,
    pub echo: bool,
}

/// The user's answer.
#[derive(Debug, Clone)]
pub enum Reply {
    TrustKey(Trust),
    Secret(String),
    Responses(Vec<String>),
    Cancel,
}

/// How far a host key approval extends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    Always,
    Once,
    Never,
}

/// A pending question waiting for an answer from the UI.
pub struct Request {
    pub challenge: Challenge,
    pub reply: oneshot::Sender<Reply>,
    /// Resolved when the UI actually displays the dialog. The answer deadline
    /// starts then, not while the request is queued behind another prompt.
    pub displayed: Option<oneshot::Sender<()>>,
}

/// Callback bridge: the engine pushes [`Request`]s, the UI answers them.
#[derive(Clone)]
pub struct Prompter {
    tx: mpsc::UnboundedSender<Request>,
}

impl core::fmt::Debug for Prompter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Prompter").finish_non_exhaustive()
    }
}

impl Prompter {
    /// Create a linked prompter/receiver pair.
    pub fn channel() -> (Prompter, mpsc::UnboundedReceiver<Request>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Prompter { tx }, rx)
    }

    /// Ask a question and wait for the answer.
    pub async fn ask(&self, challenge: Challenge) -> Reply {
        let (tx, rx) = oneshot::channel();
        let (displayed_tx, displayed_rx) = oneshot::channel();
        if self
            .tx
            .send(Request {
                challenge,
                reply: tx,
                displayed: Some(displayed_tx),
            })
            .is_err()
        {
            return Reply::Cancel;
        }
        // The UI shows one prompt at a time. Do not start the answer deadline
        // until this one is actually on screen, or a prompt queued behind a
        // slow dialog would expire unseen. A non-UI prompter (the test harness,
        // or a caller that answers immediately) may never send the display
        // acknowledgement; its reply is accepted first.
        let mut rx = rx;
        let mut displayed_rx = displayed_rx;
        enum First {
            Replied(Reply),
            Displayed,
            Gone,
        }
        let first = tokio::time::timeout(PROMPT_TIMEOUT, async {
            tokio::select! {
                biased;
                reply = &mut rx => First::Replied(reply.unwrap_or(Reply::Cancel)),
                shown = &mut displayed_rx => {
                    if matches!(shown, Ok(())) {
                        First::Displayed
                    } else {
                        First::Gone
                    }
                }
            }
        })
        .await;
        match first {
            Ok(First::Replied(reply)) => return reply,
            Ok(First::Displayed) => {}
            Ok(First::Gone) => return Reply::Cancel,
            Err(_) => {
                log::warn!(
                    "the UI did not display a prompt within {}s; cancelling",
                    PROMPT_TIMEOUT.as_secs()
                );
                return Reply::Cancel;
            }
        }
        // An unanswered dialog is a cancellation, not an indefinite wait. The
        // UI stops taking new prompts while one is already open, and stops
        // taking any when the window is not painting, so without this a dialog
        // the user walked away from parked the handshake for ever.
        match tokio::time::timeout(PROMPT_TIMEOUT, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Reply::Cancel,
            Err(_) => {
                log::warn!(
                    "a prompt went unanswered for {}s; cancelling",
                    PROMPT_TIMEOUT.as_secs()
                );
                Reply::Cancel
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Terminal channels
// ---------------------------------------------------------------------------

/// Something that happens on an open shell channel.
#[derive(Debug, Clone)]
pub enum TermEvent {
    /// Output from before this view attached to a session daemon. The screen
    /// is rebuilt from it, and the replies a live feed would send are dropped:
    /// replaying an old query must not answer it a second time.
    Replay {
        data: Vec<u8>,
        truncated: bool,
    },
    /// The rest of a replayed screen. Fed like output, but the query replies
    /// are dropped for the same reason as [`Self::Replay`].
    ReplayData(Vec<u8>),
    Data(Vec<u8>),
    Closed {
        exit: Option<u32>,
    },
}

/// A destination for shell output.
///
/// Callback sinks remain for tests and for callers that already own a worker.
/// The UI uses a bounded channel so a server that prints faster than a frame
/// can be drawn applies backpressure to the transport instead of growing an
/// unbounded queue or holding the emulator lock on the reader thread.
#[derive(Clone)]
pub enum TermSink {
    Callback(Arc<dyn Fn(TermEvent) + Send + Sync + 'static>),
    Channel {
        tx: tokio::sync::mpsc::Sender<TermEvent>,
        wake: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    },
}

impl TermSink {
    pub fn new(f: impl Fn(TermEvent) + Send + Sync + 'static) -> Self {
        Self::Callback(Arc::new(f))
    }

    /// A bounded sink and the receiver the UI drains every frame.
    pub fn bounded(capacity: usize) -> (Self, tokio::sync::mpsc::Receiver<TermEvent>) {
        Self::bounded_with_wake(capacity, || {})
    }

    /// A bounded sink that wakes the UI after each accepted chunk.
    ///
    /// Without the wake an idle window would not know a reader had something
    /// ready; the old callback called `request_repaint` from the reader, and
    /// that is the one part of the callback worth keeping.
    pub fn bounded_with_wake(
        capacity: usize,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> (Self, tokio::sync::mpsc::Receiver<TermEvent>) {
        let (tx, rx) = tokio::sync::mpsc::channel(capacity.max(1));
        (
            Self::Channel {
                tx,
                wake: Some(Arc::new(wake)),
            },
            rx,
        )
    }

    pub fn emit(&self, event: TermEvent) {
        match self {
            Self::Callback(callback) => callback(event),
            Self::Channel { tx, wake } => {
                if tx.try_send(event).is_ok() {
                    if let Some(wake) = wake {
                        wake();
                    }
                } else {
                    log::warn!("terminal output queue is full; a reader is applying backpressure");
                }
            }
        }
    }

    /// Send output, waiting for room when the UI has not drained yet. SSH
    /// callers use this from their channel task; the receiver's bounded queue
    /// is what ultimately backpressures the remote side.
    pub async fn send(&self, event: TermEvent) -> bool {
        match self {
            Self::Callback(callback) => {
                callback(event);
                true
            }
            Self::Channel { tx, wake } => {
                if tx.send(event).await.is_err() {
                    return false;
                }
                if let Some(wake) = wake {
                    wake();
                }
                true
            }
        }
    }

    /// The blocking equivalent for the local PTY reader thread.
    pub fn blocking_send(&self, event: TermEvent) -> bool {
        match self {
            Self::Callback(callback) => {
                callback(event);
                true
            }
            Self::Channel { tx, wake } => {
                if tx.blocking_send(event).is_err() {
                    return false;
                }
                if let Some(wake) = wake {
                    wake();
                }
                true
            }
        }
    }
}

/// Input accepted by an open shell channel.
#[derive(Debug, Clone)]
pub enum TermInput {
    Data(Vec<u8>),
    Resize { rows: u16, cols: u16 },
    Eof,
}

/// Reserve `len` bytes in a bounded input queue.
///
/// Returns the count before the reservation, or the current count when the
/// chunk would exceed [`MAX_PENDING_INPUT`]. A CAS loop keeps concurrent
/// senders from both seeing the same free slot.
pub(crate) fn reserve_bytes(
    pending: &AtomicUsize,
    len: usize,
    max: usize,
) -> Result<usize, usize> {
    let mut queued = pending.load(Ordering::SeqCst);
    loop {
        let next = queued.saturating_add(len);
        if next > max {
            return Err(queued);
        }
        match pending.compare_exchange_weak(queued, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(queued),
            Err(actual) => queued = actual,
        }
    }
}

pub(crate) fn reserve_input(pending: &AtomicUsize, len: usize) -> Result<usize, usize> {
    reserve_bytes(pending, len, MAX_PENDING_INPUT)
}

/// Run a filesystem operation off the async worker and bound it.
///
/// `known_hosts` and private keys live in the home directory, which can be a
/// hung NFS/FUSE mount. A blocking `read_to_string` inside a timed future is
/// not cancelled by `tokio::time::timeout`; `spawn_blocking` at least lets the
/// connection fail instead of staying on "Connecting" for ever.
async fn bounded_blocking<T, F>(work: F) -> Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    bounded_blocking_with(FILE_IO_TIMEOUT, work).await
}

async fn bounded_blocking_with<T, F>(limit: Duration, work: F) -> Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match tokio::time::timeout(limit, tokio::task::spawn_blocking(work)).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(anyhow!("a filesystem helper failed: {err}")),
        Err(_) => Err(anyhow!(
            "a filesystem operation timed out after {}s",
            limit.as_secs()
        )),
    }
}

/// Handle used to drive an interactive shell / command channel.
pub struct TerminalHandle {
    tx: mpsc::UnboundedSender<TermInput>,
    /// Bytes queued and not yet handed to the channel task.
    ///
    /// The queue is unbounded, so without a budget a program that stops reading
    /// its stdin (`Ctrl+S`, a full-screen app, a stuck `read`) turned every
    /// paste into unbounded growth. The daemon path has carried the same
    /// ceiling since it was written; this is the direct-connection half.
    pending: Arc<AtomicUsize>,
}

impl TerminalHandle {
    #[cfg(test)]
    pub(crate) fn test_channel() -> (Self, mpsc::UnboundedReceiver<TermInput>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                pending: Arc::new(AtomicUsize::new(0)),
            },
            rx,
        )
    }

    /// Write raw bytes to the remote PTY.
    ///
    /// Input past [`MAX_PENDING_INPUT`] is dropped rather than queued: the UI
    /// thread calls this, so it must never wait for a shell that is not
    /// reading, and dropping a whole chunk keeps a command from being cut in
    /// half.
    pub fn send(&self, bytes: Vec<u8>) -> Result<()> {
        let len = bytes.len();
        if let Err(queued) = reserve_input(&self.pending, len) {
            log::warn!(
                "terminal input backlog is full ({queued} bytes queued); dropping {len} bytes"
            );
            return Ok(());
        }
        if self.tx.send(TermInput::Data(bytes)).is_err() {
            self.pending.fetch_sub(len, Ordering::SeqCst);
            return Err(anyhow!("channel is closed"));
        }
        Ok(())
    }

    /// Propagate a window resize (`SIGWINCH` on the server).
    pub fn resize(&self, rows: u16, cols: u16) {
        let _ = self.tx.send(TermInput::Resize { rows, cols });
    }

    /// Send end-of-file; the channel closes once the input queue drains.
    pub fn close(&self) {
        let _ = self.tx.send(TermInput::Eof);
    }
}

/// Result of a non-interactive `exec`.
#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit: Option<u32>,
}

impl ExecResult {
    pub fn ok(&self) -> bool {
        self.exit == Some(0)
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}
// ---------------------------------------------------------------------------
// russh handler
// ---------------------------------------------------------------------------

struct Handler {
    prompter: Prompter,
    host: String,
    port: u16,
    banner: Arc<Mutex<Option<String>>>,
    remote_targets: RemoteTargets,
    persist_host_keys: bool,
    /// Why the server ended the session, if it supplied a disconnect message.
    disconnected: Arc<Mutex<Option<String>>>,
    /// Fires when the actor tears the connection down, so reverse-forward
    /// pump tasks do not outlive it.
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl client::Handler for Handler {
    type Error = russh::Error;

    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        match reason {
            client::DisconnectReason::ReceivedDisconnect(info) => {
                let message = info.message.trim();
                let text = if message.is_empty() {
                    format!("the server closed the connection ({:?})", info.reason_code)
                } else {
                    format!("the server closed the connection: {message}")
                };
                *self.disconnected.lock().unwrap() = Some(text);
                Ok(())
            }
            client::DisconnectReason::Error(err) => Err(err),
        }
    }

    async fn kex_done(
        &mut self,
        _shared_secret: Option<&[u8]>,
        names: &russh::Names,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        log::debug!(
            "ssh {}:{} kex complete: kex={} cipher={} mac={}/{}",
            self.host,
            self.port,
            names.kex.as_ref(),
            names.cipher.as_ref(),
            names.client_mac.as_ref(),
            names.server_mac.as_ref(),
        );
        Ok(())
    }

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_public_key.public_key();
        let host = self.host.clone();
        let port = self.port;
        let check_key = key.clone();
        let recorded = match bounded_blocking(move || hostkeys::check(&host, port, &check_key)).await
        {
            Ok(status) => status,
            Err(err) => {
                log::warn!("could not read known_hosts: {err}");
                return Ok(false);
            }
        };
        let previous = match &recorded {
            hostkeys::Status::Trusted => return Ok(true),
            // The operator revoked this key. There is nothing to ask: offering
            // a "trust it anyway" prompt for a key that was explicitly
            // withdrawn would make the revocation advisory.
            hostkeys::Status::Revoked => {
                log::error!(
                    "{}:{} presented a revoked host key ({}); refusing the connection",
                    self.host,
                    self.port,
                    hostkeys::fingerprint(&key)
                );
                return Ok(false);
            }
            hostkeys::Status::Changed { recorded } => Some(hostkeys::fingerprint(recorded)),
            hostkeys::Status::Unknown => None,
        };

        let info = HostKeyInfo {
            host: self.host.clone(),
            port: self.port,
            algorithm: key.algorithm().as_str().to_string(),
            fingerprint: hostkeys::fingerprint(&key),
            recorded: previous,
        };
        match self.prompter.ask(Challenge::HostKey(info)).await {
            Reply::TrustKey(Trust::Always) => {
                let trust_host = self.host.clone();
                let trust_port = self.port;
                let trust_key = key.clone();
                let stored = self.persist_host_keys
                    && match bounded_blocking(move || {
                        hostkeys::trust(&trust_host, trust_port, &trust_key)
                    })
                    .await
                    {
                        Ok(Ok(())) => true,
                        Ok(Err(err)) => {
                            log::warn!("could not update known_hosts: {err}");
                            false
                        }
                        Err(err) => {
                            log::warn!("could not update known_hosts: {err}");
                            false
                        }
                    };
                if !stored {
                    // Do not fail a connection the user just approved, but
                    // say plainly that the approval did not persist. The
                    // prompt is fire-and-forget: it must not hold the
                    // handshake open while the UI is busy connecting.
                    let prompter = self.prompter.clone();
                    let host = self.host.clone();
                    let port = self.port;
                    tokio::spawn(async move {
                        let _ = prompter
                            .ask(Challenge::HostKeyNotSaved { host, port })
                            .await;
                    });
                }
                Ok(true)
            }
            Reply::TrustKey(Trust::Once) => Ok(true),
            _ => Ok(false),
        }
    }

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        *self.banner.lock().unwrap() = Some(banner.to_string());
        Ok(())
    }

    /// A remote (`-R`) tunnel: the server connected back to us, so dial the
    /// requested local endpoint and pump bytes in both directions.
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let target = u16::try_from(connected_port)
            .ok()
            .and_then(|port| self.remote_targets.lock().unwrap().get(&port).cloned());
        log::debug!("workspace/forwarded channel port={connected_port} target={target:?}");
        let Some((host, port)) = target else {
            drop(reply);
            return Ok(());
        };
        let mut shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            let mut reply = Some(reply);
            let connect = tokio::time::timeout(
                FORWARD_REQUEST_TIMEOUT,
                TcpStream::connect((host.as_str(), port)),
            );
            tokio::pin!(connect);
            let socket = tokio::select! {
                biased;
                _ = wait_cancelled(&mut shutdown) => return,
                result = &mut connect => match result {
                    Ok(Ok(socket)) => socket,
                    Ok(Err(err)) => {
                        log::warn!("remote forward to {host}:{port} failed: {err}");
                        return;
                    }
                    Err(_) => {
                        log::warn!("remote forward to {host}:{port} timed out");
                        return;
                    }
                },
            };
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut shutdown) => return,
                _ = async {
                    if let Some(reply) = reply.take() {
                        reply.accept().await;
                    }
                } => {}
            }
            pump_socket_until(channel, socket, wait_cancelled(&mut shutdown)).await;
        });
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Commands understood by the actor
// ---------------------------------------------------------------------------

enum Command {
    Shell {
        cols: u16,
        rows: u16,
        term: String,
        command: Option<String>,
        sink: TermSink,
        reply: oneshot::Sender<Result<TerminalHandle>>,
    },
    Exec {
        command: String,
        reply: oneshot::Sender<Result<ExecResult>>,
    },
    Sftp {
        reply: oneshot::Sender<Result<Arc<SftpSession>>>,
    },
    StartTunnel {
        tunnel: Tunnel,
        reply: oneshot::Sender<Result<()>>,
    },
    StartWorkspace {
        config: WorkspaceConfig,
        reply: oneshot::Sender<Result<WorkspaceInfo>>,
    },
    RunWorkspace {
        command: String,
        cwd: String,
        timeout_secs: u64,
        reply: oneshot::Sender<Result<u64>>,
    },
    WorkspaceJob {
        id: u64,
        reply: oneshot::Sender<Result<Value>>,
    },
    /// A locally accepted socket that must be wired to a `direct-tcpip` channel.
    Pump {
        host: String,
        port: u16,
        socket: Box<TcpStream>,
        /// Kept alive until the forwarding task ends. The semaphore is the
        /// bound on active connections, not just on handshakes.
        permit: tokio::sync::OwnedSemaphorePermit,
    },
    Close,
}

// ---------------------------------------------------------------------------
// Connection
// ---------------------------------------------------------------------------

/// Parameters for a new connection.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<Zeroizing<String>>,
    pub private_key: Option<PathBuf>,
    pub use_agent: bool,
    /// Probe interval. The application fixes this at
    /// [`crate::config::KEEPALIVE_INTERVAL`]; there is no user setting for it.
    pub keepalive: Option<Duration>,
    /// How many keepalive probes may go unanswered before the session is
    /// abandoned.
    ///
    /// Zero means keep probing forever: a session that is only idle, or whose
    /// network drops for a while, stays open until the user or the far end
    /// closes it. A machine on a flaky link or a laptop that sleeps wants
    /// that; a server that has really gone will be noticed the moment a
    /// command is typed. The SSH layer reads zero the same way, so it is
    /// handed straight through.
    pub keepalive_max: usize,
    pub prompter: Prompter,
    /// Whether a "trust always" answer may change the known-hosts file. A
    /// read-only window still connects, but must leave the shared profile
    /// untouched.
    pub persist_host_keys: bool,
}

fn parse_ssh_cipher(raw: &str) -> Option<russh::cipher::Name> {
    let name = raw.trim();
    if name.is_empty() {
        return None;
    }
    match russh::cipher::Name::try_from(name) {
        Ok(cipher)
            if russh::Preferred::DEFAULT
                .cipher
                .iter()
                .any(|allowed| *allowed == cipher) =>
        {
            Some(cipher)
        }
        Ok(_) => {
            log::warn!(
                "ignoring MYTERM_SSH_CIPHER value {name:?}: it is not in the default secure cipher list"
            );
            None
        }
        Err(_) => {
            log::warn!("ignoring unknown MYTERM_SSH_CIPHER value {name:?}");
            None
        }
    }
}

/// Optional cipher restriction used to compare transport behaviour with a
/// server. Normal sessions leave the default preference list untouched.
fn configured_ssh_cipher() -> Option<russh::cipher::Name> {
    static CIPHER: std::sync::OnceLock<Option<russh::cipher::Name>> = std::sync::OnceLock::new();
    *CIPHER.get_or_init(|| match std::env::var("MYTERM_SSH_CIPHER") {
        Ok(raw) => parse_ssh_cipher(&raw),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            log::warn!("ignoring MYTERM_SSH_CIPHER: the value is not valid Unicode");
            None
        }
    })
}

/// The transport config for one connection.
///
/// Kept separate from [`Connection::connect`] so a test can see the values
/// actually handed to russh: an unanswered probe limit is only useful if the
/// fixed interval reaches the transport too.
fn client_config(keepalive: Option<Duration>, keepalive_max: usize) -> client::Config {
    client_config_with_cipher(keepalive, keepalive_max, configured_ssh_cipher())
}

fn client_config_with_cipher(
    keepalive: Option<Duration>,
    keepalive_max: usize,
    cipher: Option<russh::cipher::Name>,
) -> client::Config {
    let mut config = client::Config {
        keepalive_interval: keepalive,
        // Unanswered probes before the connection is declared dead. The
        // session decides: zero keeps probing indefinitely while a peer that
        // has really gone is still noticed the moment anything is typed.
        keepalive_max,
        ..Default::default()
    };
    if let Some(cipher) = cipher {
        log::info!("SSH cipher preference restricted to {}", cipher.as_ref());
        let mut preferred = config.preferred.clone();
        preferred.cipher = std::borrow::Cow::Owned(vec![cipher]);
        config.preferred = preferred;
    }
    config
}

impl ConnectOptions {
    /// Build options from a saved session.
    pub fn from_session(session: &crate::config::Session, prompter: Prompter) -> Self {
        Self {
            host: session.host.clone(),
            port: session.port,
            username: session.username.clone(),
            password: Some(session.password.clone()).filter(|p| !p.is_empty()),
            private_key: Some(session.private_key.clone())
                .filter(|p| !p.trim().is_empty())
                .map(PathBuf::from),
            use_agent: session.use_agent,
            keepalive: Some(crate::config::KEEPALIVE_INTERVAL),
            keepalive_max: session.keepalive_max(),
            prompter,
            persist_host_keys: true,
        }
    }
}

/// A live SSH connection. Cloning is cheap: every clone drives the same actor.
#[derive(Clone)]
pub struct Connection {
    host: Arc<String>,
    port: Arc<u16>,
    username: Arc<String>,
    cmds: mpsc::UnboundedSender<Command>,
    alive: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    banner: Arc<Mutex<Option<String>>>,
    sftp: Arc<AsyncMutex<Option<Arc<SftpSession>>>>,
    /// Serialises callers that are about to open the SFTP subsystem. The cache
    /// lock above cannot do it: the actor takes that lock itself to store the
    /// session it opened, so holding it across the round trip would deadlock.
    sftp_opening: Arc<AsyncMutex<()>>,
    tunnels: Arc<Mutex<Vec<Tunnel>>>,
    workspace: Arc<Mutex<Option<WorkspaceInfo>>>,
    workspace_error: Arc<Mutex<Option<String>>>,
}

/// Alias kept for readability at call sites.
pub type SshClient = Connection;

impl Connection {
    /// Connect and authenticate.
    pub async fn connect(opts: ConnectOptions) -> Result<Self> {
        let ConnectOptions {
            host,
            port,
            username,
            keepalive,
            keepalive_max,
            prompter,
            password,
            private_key,
            use_agent,
            persist_host_keys,
        } = opts;

        let config = Arc::new(client_config(keepalive, keepalive_max));
        let banner = Arc::new(Mutex::new(None));
        let remote_targets = Arc::new(Mutex::new(HashMap::new()));
        let disconnected = Arc::new(Mutex::new(None));
        let shutdown = tokio::sync::watch::channel(false).0;
        let handler = Handler {
            prompter: prompter.clone(),
            host: host.clone(),
            port,
            banner: banner.clone(),
            remote_targets: remote_targets.clone(),
            persist_host_keys,
            disconnected: disconnected.clone(),
            shutdown: shutdown.subscribe(),
        };

        let mut handle = tokio::time::timeout(
            CONNECT_TIMEOUT,
            client::connect(config, (host.as_str(), port), handler),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "connecting to {host}:{port} timed out after {}s",
                CONNECT_TIMEOUT.as_secs()
            )
        })?
        .with_context(|| format!("connecting to {host}:{port}"))?;

        let auth = AuthContext {
            username: username.clone(),
            host: host.clone(),
            port,
            password,
            private_key,
            use_agent,
            prompter,
        };
        // Authentication is a series of "wait for the server's next packet"
        // round trips, and keepalive does not run until it succeeds, so a
        // server that stalls mid-handshake has nothing else to time it out.
        let auth_result = tokio::time::timeout(AUTH_TIMEOUT, auth.run(&mut handle)).await;
        let auth_error = match auth_result {
            Ok(Ok(())) => None,
            Ok(Err(err)) => Some(err),
            Err(_) => Some(anyhow!(
                "authenticating to {host}:{port} timed out after {}s",
                AUTH_TIMEOUT.as_secs()
            )),
        };
        if let Some(err) = auth_error {
            // A stalled server must not also stall the disconnect that reports
            // the failure.
            disconnect_bounded(&mut handle, "authentication failed").await;
            return Err(err);
        }

        let alive = Arc::new(AtomicBool::new(true));
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let sftp: Arc<AsyncMutex<Option<Arc<SftpSession>>>> = Arc::new(AsyncMutex::new(None));
        let tunnels: Arc<Mutex<Vec<Tunnel>>> = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::unbounded_channel();
        let workspace = Arc::new(Mutex::new(None));
        let workspace_error = Arc::new(Mutex::new(None));

        tokio::spawn(actor(
            handle,
            rx,
            tx.clone(),
            alive.clone(),
            error.clone(),
            disconnected,
            shutdown,
            sftp.clone(),
            tunnels.clone(),
            remote_targets,
            workspace.clone(),
            workspace_error.clone(),
        ));

        Ok(Self {
            host: Arc::new(host),
            port: Arc::new(port),
            username: Arc::new(username),
            cmds: tx,
            alive,
            error,
            banner,
            sftp,
            sftp_opening: Arc::new(AsyncMutex::new(())),
            tunnels,
            workspace,
            workspace_error,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        *self.port
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    /// `true` while the actor is running.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// A connection whose transport has already gone.
    ///
    /// For tests that need "a tab that was connected and is not any more" -
    /// the state `poll_connections` exists to notice. Nothing behind it works:
    /// the command channel is closed, so every request fails the way it would
    /// on a dropped connection.
    #[cfg(test)]
    pub(crate) fn test_dead() -> Self {
        Self::test_dead_with_error(None)
    }

    #[cfg(test)]
    pub(crate) fn test_dead_with_error(error: Option<&str>) -> Self {
        // The command channel is closed at once, so every request through it
        // fails the way it would on a dropped connection.
        let (cmds, rx) = mpsc::unbounded_channel();
        drop(rx);
        Self {
            host: Arc::new("test".into()),
            port: Arc::new(22),
            username: Arc::new("test".into()),
            cmds,
            alive: Arc::new(AtomicBool::new(false)),
            error: Arc::new(Mutex::new(error.map(str::to_owned))),
            banner: Arc::new(Mutex::new(None)),
            sftp: Arc::new(AsyncMutex::new(None)),
            sftp_opening: Arc::new(AsyncMutex::new(())),
            tunnels: Arc::new(Mutex::new(Vec::new())),
            workspace: Arc::new(Mutex::new(None)),
            workspace_error: Arc::new(Mutex::new(None)),
        }
    }

    /// Last transport error, if the connection dropped.
    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    /// Pre-login banner sent by the server.
    pub fn banner(&self) -> Option<String> {
        self.banner.lock().unwrap().clone()
    }

    /// Open an interactive shell (or run `command` inside a PTY).
    pub async fn shell(
        &self,
        cols: u16,
        rows: u16,
        term: &str,
        command: Option<String>,
        sink: TermSink,
    ) -> Result<TerminalHandle> {
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Command::Shell {
                cols,
                rows,
                term: term.to_string(),
                command,
                sink,
                reply,
            })
            .map_err(|_| anyhow!("connection closed"))?;
        rx.await.map_err(|_| anyhow!("connection closed"))?
    }

    /// Run a command without a PTY and capture its output.
    pub async fn exec(&self, command: &str) -> Result<ExecResult> {
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Command::Exec {
                command: command.to_string(),
                reply,
            })
            .map_err(|_| anyhow!("connection closed"))?;
        rx.await.map_err(|_| anyhow!("connection closed"))?
    }

    /// The working directory of this connection's interactive shell, as best
    /// the kernel can tell us.
    ///
    /// This is a fallback for shells that never send `OSC 7`, and it is
    /// deliberately modest: SSH has no "where is your shell" request, so the
    /// only source is `/proc`, and the process layout around it is a guess.
    ///
    /// This walks the sshd process tree carefully. On this server the exec
    /// channel and the pty share the interactive `sshd` process, so the shell
    /// is a sibling of this script. Servers that give the exec channel its own
    /// `sshd: user@notty` put both under the same `[priv]`, so the second pass
    /// looks there. Reading an `sshd` process's own `cwd` is never enough:
    /// only the shell process moves.
    ///
    /// Returns **all** unique candidates. The caller accepts one only when
    /// exactly one exists: another login of the same user has a different
    /// `[priv]`, but a wrong directory still drags the file pane somewhere the
    /// user never was, which is worse than not following.
    pub async fn probe_cwd(&self) -> Vec<String> {
        let user = crate::util::shell_quote(&self.username);
        // `\0` is spelled out through `{:?}` style escaping below: the script
        // runs under `sh`, where a literal NUL cannot appear in a string.
        //
        // Every candidate is printed, not just the newest: with two sessions
        // for the same user, guessing which one is ours can make the file pane
        // jump to another shell. The caller accepts only a unique answer.
        let script = cwd_probe_script(&user);
        let result = match tokio::time::timeout(CWD_PROBE_TIMEOUT, self.exec(&script)).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => return Vec::new(),
            Err(_) => {
                log::debug!("cwd probe timed out after {}s", CWD_PROBE_TIMEOUT.as_secs());
                return Vec::new();
            }
        };
        let mut unique = std::collections::BTreeSet::new();
        for line in result.stdout_text().lines().map(str::trim) {
            if line.starts_with('/') && line.len() < 4096 && !line.contains('\u{0}') {
                unique.insert(line.to_string());
            }
        }
        let paths: Vec<String> = unique.into_iter().collect();
        log::debug!("cwd probe returned {} candidate(s): {paths:?}", paths.len());
        paths
    }

    /// The connection's SFTP subsystem, opened once and shared by every caller.
    pub async fn sftp(&self) -> Result<Arc<SftpSession>> {
        // Two callers that both saw an empty cache used to each send
        // `Command::Sftp`, open a subsystem, and have the second write overwrite
        // the first - leaking a session per race. Serialising the openers makes
        // the second caller wait and then find what the first stored.
        let _opening = self.sftp_opening.lock().await;
        let cached = self.sftp.lock().await.clone();
        if let Some(existing) = cached {
            if !existing.is_closed() {
                return Ok(existing);
            }
            *self.sftp.lock().await = None;
        }
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Command::Sftp { reply })
            .map_err(|_| anyhow!("connection closed"))?;
        let session = rx.await.map_err(|_| anyhow!("connection closed"))??;
        *self.sftp.lock().await = Some(session.clone());
        Ok(session)
    }

    /// Start a tunnel and keep listening until the connection closes.
    pub async fn start_tunnel(&self, tunnel: &Tunnel) -> Result<()> {
        if self
            .active_tunnels()
            .iter()
            .any(|t| t.listen_port == tunnel.listen_port)
        {
            bail!("port {} is already forwarded", tunnel.listen_port);
        }
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Command::StartTunnel {
                tunnel: tunnel.clone(),
                reply,
            })
            .map_err(|_| anyhow!("connection closed"))?;
        rx.await.map_err(|_| anyhow!("connection closed"))??;
        self.tunnels.lock().unwrap().push(tunnel.clone());
        Ok(())
    }

    /// Tunnels currently listening.
    pub fn active_tunnels(&self) -> Vec<Tunnel> {
        self.tunnels.lock().unwrap().clone()
    }

    /// How many tunnels are running.
    ///
    /// The status bar asks this every frame; cloning the whole list to read
    /// its length allocated on every one of them.
    pub fn tunnel_count(&self) -> usize {
        self.tunnels.lock().unwrap().len()
    }

    /// Share one selected local directory for the lifetime of this connection.
    pub async fn start_workspace(&self, config: &WorkspaceConfig) -> Result<WorkspaceInfo> {
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Command::StartWorkspace {
                config: config.clone(),
                reply,
            })
            .map_err(|_| anyhow!("connection closed"))?;
        rx.await.map_err(|_| anyhow!("connection closed"))?
    }

    pub fn workspace_info(&self) -> Option<WorkspaceInfo> {
        self.workspace.lock().unwrap().clone()
    }

    pub fn workspace_error(&self) -> Option<String> {
        self.workspace_error.lock().unwrap().clone()
    }

    /// Start a command through the local workspace service. This keeps the
    /// command runner inside the client UI; no helper script is required on
    /// the SSH server.
    pub async fn run_workspace(&self, command: &str, cwd: &str, timeout_secs: u64) -> Result<u64> {
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Command::RunWorkspace {
                command: command.to_string(),
                cwd: cwd.to_string(),
                timeout_secs,
                reply,
            })
            .map_err(|_| anyhow!("connection closed"))?;
        rx.await.map_err(|_| anyhow!("connection closed"))?
    }

    pub async fn workspace_job(&self, id: u64) -> Result<Value> {
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Command::WorkspaceJob { id, reply })
            .map_err(|_| anyhow!("connection closed"))?;
        rx.await.map_err(|_| anyhow!("connection closed"))?
    }

    /// Ask the actor to hang up.
    pub async fn close(&self) {
        let _ = self.cmds.send(Command::Close);
    }
}
// ---------------------------------------------------------------------------
// Actor
// ---------------------------------------------------------------------------

async fn actor(
    mut handle: client::Handle<Handler>,
    mut rx: mpsc::UnboundedReceiver<Command>,
    self_tx: mpsc::UnboundedSender<Command>,
    alive: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    disconnected: Arc<Mutex<Option<String>>>,
    shutdown: tokio::sync::watch::Sender<bool>,
    sftp: Arc<AsyncMutex<Option<Arc<SftpSession>>>>,
    tunnels: Arc<Mutex<Vec<Tunnel>>>,
    remote_targets: RemoteTargets,
    workspace: Arc<Mutex<Option<WorkspaceInfo>>>,
    workspace_error: Arc<Mutex<Option<String>>>,
) {
    let mut workspace_service = None;
    let mut sftp_services: Vec<SftpService> = Vec::new();
    let mut mounted_paths: Vec<String> = Vec::new();
    // One handle per local/dynamic listener, so shutdown can stop them all.
    let mut listeners: Vec<tokio::task::AbortHandle> = Vec::new();
    // Slow execs must not accumulate without bound while the actor keeps
    // serving shells, SFTP and tunnels.
    let exec_slots = Arc::new(tokio::sync::Semaphore::new(4));
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let opener = handle.channel_opener();
    loop {
        tokio::select! {
            cmd = rx.recv() => {
                tasks.retain(|task| !task.is_finished());
                match cmd {
                    None => break,
                    Some(Command::Close) => break,
                    Some(Command::Shell { cols, rows, term, command, sink, reply }) => {
                        let opener = opener.clone();
                        let mut cancel = shutdown.subscribe();
                        tasks.push(tokio::spawn(async move {
                            let mut reply = reply;
                            match open_shell(
                                &opener, cols, rows, &term, command, sink, &mut cancel, &mut reply,
                            )
                            .await
                            {
                                Ok(OpenShell {
                                    terminal,
                                    channel,
                                    input,
                                    sink,
                                    pending,
                                }) => {
                                    if reply.is_closed() || *cancel.borrow() {
                                        drop(terminal);
                                        close_channel_bounded(channel).await;
                                        return;
                                    }
                                    if reply.send(Ok(terminal)).is_err() {
                                        close_channel_bounded(channel).await;
                                        return;
                                    }
                                    pump_shell(channel, input, sink, pending, cancel).await;
                                }
                                Err(err) => {
                                    if !reply.is_closed() && !*cancel.borrow() {
                                        let _ = reply.send(Err(err));
                                    }
                                }
                            }
                        }));
                    }
                    Some(Command::Exec { command, reply }) => {
                        if reply.is_closed() {
                            continue;
                        }
                        let permit = match exec_slots.clone().try_acquire_owned() {
                            Ok(permit) => permit,
                            Err(_) => {
                                let _ = reply.send(Err(anyhow!(
                                    "too many remote commands are still running"
                                )));
                                continue;
                            }
                        };
                        let opener = opener.clone();
                        let mut cancel = shutdown.subscribe();
                        tasks.push(tokio::spawn(async move {
                            let _permit = permit;
                            let mut reply = reply;
                            let channel = match open_session_cancellable(
                                &opener,
                                "opening the remote command",
                                wait_cancel(&mut cancel, &mut reply),
                            )
                            .await
                            {
                                Ok(channel) => channel,
                                Err(err) => {
                                    if !reply.is_closed() {
                                        let _ = reply.send(Err(err));
                                    }
                                    return;
                                }
                            };
                            let mut channel = ExecChannel::new(channel);
                            if reply.is_closed() || *cancel.borrow() {
                                let _ = channel.close().await;
                                return;
                            }
                            let start = start_exec(channel, &command);
                            tokio::pin!(start);
                            let started = {
                                let wait = wait_cancel(&mut cancel, &mut reply);
                                tokio::pin!(wait);
                                tokio::select! {
                                    biased;
                                    _ = &mut wait => return,
                                    result = &mut start => result,
                                }
                            };
                            let channel = match started {
                                Ok(channel) => channel,
                                Err(err) => {
                                    if !reply.is_closed() && !*cancel.borrow() {
                                        let _ = reply.send(Err(err));
                                    }
                                    return;
                                }
                            };
                            let result = read_exec(
                                channel,
                                tokio::time::Instant::now() + EXEC_TIMEOUT,
                                &mut cancel,
                                Some(&mut reply),
                            )
                            .await;
                            if !reply.is_closed() {
                                let _ = reply.send(result);
                            }
                        }));
                    }
                    Some(Command::Sftp { reply }) => {
                        let opener = opener.clone();
                        let sftp = sftp.clone();
                        let mut cancel = shutdown.subscribe();
                        tasks.push(tokio::spawn(async move {
                            let mut reply = reply;
                            let result = open_sftp(&opener, &mut cancel, &mut reply).await;
                            if reply.is_closed() || *cancel.borrow() {
                                return;
                            }
                            if let Ok(session) = &result {
                                *sftp.lock().await = Some(session.clone());
                            }
                            let _ = reply.send(result);
                        }));
                    }
                    Some(Command::StartTunnel { tunnel, reply }) => {
                        let result = match tunnel.kind {
                            TunnelKind::Remote => {
                                if tunnel.listen_port == 0 {
                                    Err(anyhow!("a remote tunnel requires a nonzero listen port"))
                                } else if remote_targets.lock().unwrap().contains_key(&tunnel.listen_port) {
                                    Err(anyhow!("remote port is already forwarded"))
                                } else {
                                    remote_targets.lock().unwrap().insert(tunnel.listen_port,
                                        (tunnel.remote_host.clone(), tunnel.remote_port));
                                    let result = tcpip_forward_bounded(&opener, u32::from(tunnel.listen_port)).await;
                                    if result.is_err() { remote_targets.lock().unwrap().remove(&tunnel.listen_port); }
                                    result.map(|_| ())
                                }
                            },
                            _ => {
                                let started = start_local_listener(&self_tx, &tunnel).await;
                                // Hold the listener's handle so shutdown can
                                // stop it. Without this the task outlives the
                                // connection, keeps the port bound, and the
                                // next attempt to use the same tunnel binds
                                // over a listener nobody can reach.
                                if let Ok(abort) = &started {
                                    listeners.push(abort.clone());
                                }
                                started.map(|_| ()).map_err(anyhow::Error::from)
                            }
                        };
                        let _ = reply.send(result);
                    }
                    Some(Command::StartWorkspace { config, reply }) => {
                        *workspace_error.lock().unwrap() = None;
                        let mut control_forward = None;
                        let result = async {
                            if workspace_service.is_some() { bail!("this connection already has a shared workspace") }
                            if !config.enabled { bail!("workspace sharing is disabled") }
                            if config.remote_port != 0 && remote_targets.lock().unwrap().contains_key(&config.remote_port) {
                                bail!("workspace remote port is already forwarded");
                            }
                            let mut service = WorkspaceService::start(&config).await?;
                            // Keep a control endpoint for commands typed in the
                            // server shell, including when real sshfs mounts are
                            // enabled.
                            {
                                let port = tcpip_forward_bounded(&opener, u32::from(config.remote_port))
                                    .await.context("sshd must allow remote TCP forwarding for workspace sharing")?;
                                let port = if config.remote_port == 0 { u16::try_from(port)? } else { config.remote_port };
                                if port == 0 { bail!("sshd did not allocate a workspace port") }
                                remote_targets.lock().unwrap().insert(port, ("127.0.0.1".into(), service.port));
                                control_forward = Some(port);
                                service.info.url = format!("http://127.0.0.1:{port}");
                            }
                            if config.mount {
                            for (index, mapping) in config.effective_mappings().into_iter().enumerate() {
                                let sftp = start_sftp_service(
                                    tokio::fs::canonicalize(&mapping.local_path).await
                                        .with_context(|| format!("opening local mount {}", mapping.local_path))?,
                                    config.writable,
                                ).await?;
                                let mount_port = tcpip_forward_bounded(&opener, 0).await
                                    .context("sshd must allow remote forwarding for the SFTP mount")?;
                                remote_targets.lock().unwrap().insert(
                                    u16::try_from(mount_port)?,
                                    ("127.0.0.1".into(), sftp.port),
                                );
                                let mut token =
                                    Zeroizing::new(sftp.token.as_bytes().to_vec());
                                // `read` treats EOF before a newline as failure; the
                                // remote command uses `read || exit 1`.
                                token.push(b'\n');
                                let result = run_exec_with_input(
                                    &opener,
                                    &mount_command(mount_port, &mapping.remote_path),
                                    Some(token),
                                )
                                .await?;
                                if !result.ok() {
                                    // A missing sshfs (or another per-directory mount
                                    // error) must not turn a usable SSH connection into
                                    // a failed connection. Remove the forward and retain
                                    // the diagnostic in the workspace status instead.
                                    let mount_port = u16::try_from(mount_port)?;
                                    remote_targets.lock().unwrap().remove(&mount_port);
                                    cancel_forward_bounded(&mut handle, u32::from(mount_port)).await;
                                    let detail = result.stderr_text().trim().to_string();
                                    let detail = if detail.is_empty() {
                                        format!("sshfs mount exited with status {:?}", result.exit)
                                    } else {
                                        detail
                                    };
                                    if let Some(mount) = service.info.mounts.get_mut(index) {
                                        mount.mounted = false;
                                        mount.error = Some(detail);
                                    }
                                    continue;
                                }
                                if let Some(mount) = service.info.mounts.get_mut(index) {
                                    mount.mounted = true;
                                }
                                mounted_paths.push(mapping.remote_path);
                                sftp_services.push(sftp);
                            }
                            }
                            let info = service.info.clone();
                            *workspace.lock().unwrap() = Some(info.clone());
                            workspace_service = Some(service);
                            Ok(info)
                        }.await;
                        if result.is_err() {
                            *workspace_error.lock().unwrap() = result.as_ref().err().map(|err| format!("{err:#}"));
                            if let Some(port) = control_forward {
                                remote_targets.lock().unwrap().remove(&port);
                                cancel_forward_bounded(&mut handle, u32::from(port)).await;
                            }
                            for path in mounted_paths.drain(..).rev() {
                                let _ = run_exec(&opener, &unmount_command(&path)).await;
                            }
                            sftp_services.clear();
                        }
                        let _ = reply.send(result);
                    }
                    Some(Command::RunWorkspace { command, cwd, timeout_secs, reply }) => {
                        let result = match workspace_service.as_ref() {
                            Some(service) => workspace_request(
                                service.port,
                                &service.info.token,
                                "POST",
                                "/run",
                                match serde_json::to_vec(&json!({
                                    "command": command,
                                    "cwd": cwd,
                                    "timeout_secs": timeout_secs,
                                })) {
                                    Ok(body) => body,
                                    Err(err) => {
                                        let _ = reply.send(Err(err.into()));
                                        continue;
                                    }
                                },
                            ).await.and_then(|value| {
                                value.get("id").and_then(Value::as_u64)
                                    .context("workspace service returned no job id")
                            }),
                            None => Err(anyhow!("reverse workspace is not connected")),
                        };
                        let _ = reply.send(result);
                    }
                    Some(Command::WorkspaceJob { id, reply }) => {
                        let result = match workspace_service.as_ref() {
                            Some(service) => workspace_request(
                                service.port,
                                &service.info.token,
                                "GET",
                                &format!("/jobs/{id}"),
                                Vec::new(),
                            ).await,
                            None => Err(anyhow!("reverse workspace is not connected")),
                        };
                        let _ = reply.send(result);
                    }
                    Some(Command::Pump { host, port, socket, permit }) => {
                        let opener = opener.clone();
                        let mut cancel = shutdown.subscribe();
                        tasks.push(tokio::spawn(async move {
                            let _permit = permit;
                            match open_direct_tcpip_bounded(
                                &opener,
                                &host,
                                port,
                                wait_cancelled(&mut cancel),
                            )
                            .await
                            {
                                Ok(channel) => {
                                    pump_socket_until(
                                        channel,
                                        *socket,
                                        wait_cancelled(&mut cancel),
                                    )
                                    .await
                                }
                                Err(err) => {
                                    log::warn!("cannot forward to {host}:{port}: {err}");
                                }
                            }
                        }));
                    }
                }
            }
            result = &mut handle => {
                // Publish the reason before `alive` turns false: the UI polls
                // that flag from another thread and uses `error()` to replace
                // the generic "connection was closed" notice with the cause.
                match result {
                    Ok(()) => {
                        log::info!("ssh connection closed");
                        if let Some(reason) = disconnected.lock().unwrap().take() {
                            *error.lock().unwrap() = Some(reason);
                        }
                    }
                    Err(err) => {
                        log::warn!("ssh connection error: {err:?}");
                        *error.lock().unwrap() = Some(format!("{err:?}"));
                    }
                }
                alive.store(false, Ordering::SeqCst);
                break;
            }
        }
    }
    alive.store(false, Ordering::SeqCst);
    // Cancel in-flight opens, pumps and execs before teardown, then unmount
    // exactly once. This used to unmount in the Close branch and again here.
    let _ = shutdown.send(true);
    for path in mounted_paths.iter().rev() {
        let _ = run_exec(&opener, &unmount_command(path)).await;
    }
    disconnect_bounded(&mut handle, "connection closed").await;
    let deadline = tokio::time::Instant::now() + EXEC_CLOSE_TIMEOUT;
    for mut task in tasks.drain(..) {
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
    }
    // Stop the listeners before their record is dropped: a task still holding
    // the TCP port is a port the next session with the same tunnel cannot
    // bind, and the error it reports names a port nothing appears to be using.
    for listener in listeners.drain(..) {
        listener.abort();
    }
    tunnels.lock().unwrap().clear();
    remote_targets.lock().unwrap().clear();
    *workspace.lock().unwrap() = None;
    *workspace_error.lock().unwrap() = None;
    drop(workspace_service);
    drop(sftp_services);
}

/// Terminal modes advertised with the PTY request.
fn terminal_modes() -> Vec<(Pty, u32)> {
    vec![
        (Pty::VERASE, 0x7f),
        (Pty::VINTR, 0x03),
        (Pty::VQUIT, 0x1c),
        (Pty::VEOF, 0x04),
        (Pty::VKILL, 0x15),
        (Pty::VSUSP, 0x1a),
        (Pty::VSTART, 0x11),
        (Pty::VSTOP, 0x13),
        (Pty::ECHO, 1),
        (Pty::ICRNL, 1),
        (Pty::ONLCR, 1),
    ]
}

struct OpenShell {
    terminal: TerminalHandle,
    channel: Channel<Msg>,
    input: mpsc::UnboundedReceiver<TermInput>,
    sink: TermSink,
    pending: Arc<AtomicUsize>,
}

async fn open_shell(
    opener: &ChannelOpener,
    cols: u16,
    rows: u16,
    term: &str,
    command: Option<String>,
    sink: TermSink,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    reply: &mut oneshot::Sender<Result<TerminalHandle>>,
) -> Result<OpenShell> {
    let channel = open_session_cancellable(
        opener,
        "opening the shell",
        wait_cancel(cancel, reply),
    )
    .await?;
    let setup = {
        let channel = &channel;
        async move {
            channel
                .request_pty(
                    false,
                    term,
                    cols.max(2) as u32,
                    rows.max(2) as u32,
                    0,
                    0,
                    &terminal_modes(),
                )
                .await?;
            // Servers only hand out 24-bit colour once they know we can take it;
            // a server that refuses the env request simply keeps sending what
            // it did.
            let _ = channel.set_env(false, "COLORTERM", "truecolor").await;
            match command {
                Some(command) if !command.trim().is_empty() => channel.exec(true, command).await?,
                _ => channel.request_shell(true).await?,
            }
            Ok::<(), anyhow::Error>(())
        }
    };
    match run_bounded(setup, EXEC_OPEN_TIMEOUT, wait_cancel(cancel, reply)).await {
        RunOutcome::Done(Ok(())) => {}
        RunOutcome::Done(Err(err)) => {
            close_channel_bounded(channel).await;
            return Err(err);
        }
        RunOutcome::TimedOut => {
            close_channel_bounded(channel).await;
            bail!(
                "opening the shell timed out after {}s",
                EXEC_OPEN_TIMEOUT.as_secs()
            );
        }
        RunOutcome::Cancelled => {
            close_channel_bounded(channel).await;
            bail!("opening the shell was cancelled");
        }
    }
    if *cancel.borrow() || reply.is_closed() {
        close_channel_bounded(channel).await;
        bail!("opening the shell was cancelled");
    }

    let (tx, rx) = mpsc::unbounded_channel();
    let pending = Arc::new(AtomicUsize::new(0));
    Ok(OpenShell {
        terminal: TerminalHandle {
            tx,
            pending: pending.clone(),
        },
        channel,
        input: rx,
        sink,
        pending,
    })
}

async fn pump_shell(
    mut channel: Channel<Msg>,
    mut input: mpsc::UnboundedReceiver<TermInput>,
    sink: TermSink,
    pending: Arc<AtomicUsize>,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) {
    let mut exit = None;
    loop {
        tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel) => break,
            msg = channel.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        if !sink.send(TermEvent::Data(data.to_vec())).await { break }
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        if !sink.send(TermEvent::Data(data.to_vec())).await { break }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => exit = Some(exit_status),
                    Some(ChannelMsg::Close) | None => break,
                    Some(_) => {}
                }
            }
            input = input.recv() => {
                match input {
                    Some(TermInput::Data(bytes)) => {
                        // Release the budget once the chunk has left the
                        // queue, whether or not the channel accepted it.
                        pending.fetch_sub(bytes.len(), Ordering::SeqCst);
                        if channel.data_bytes(bytes).await.is_err() { break }
                    }
                    Some(TermInput::Resize { rows, cols }) => {
                        let _ = channel
                            .window_change(cols.max(2) as u32, rows.max(2) as u32, 0, 0)
                            .await;
                    }
                    Some(TermInput::Eof) => { let _ = channel.eof().await; }
                    None => break,
                }
            }
        }
    }
    // A pane closing its input, dropping the handle, or actor teardown ends
    // this loop without the server necessarily closing the far shell first.
    // Send CLOSE explicitly and keep the retry guard; a raw Channel drop would
    // leave the shell channel open on the server.
    close_channel_bounded(channel).await;
    let _ = sink.send(TermEvent::Closed { exit }).await;
}

/// A server-side command that never closes its channel used to park the
/// connection actor for ever, taking SFTP, tunnels and new shells with it.
const EXEC_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(not(test))]
const EXEC_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
// Unit tests run the real socket/server path with the same state machine on
// shorter deadlines so a late-confirmation regression stays fast.
#[cfg(test)]
const EXEC_OPEN_TIMEOUT: Duration = Duration::from_millis(600);
const EXEC_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// A cwd probe is an optional fallback for shells that do not report OSC 7;
/// it must let go quickly rather than occupy an exec slot for the full
/// channel-open deadline on a loaded host.
const CWD_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_EXEC_OUTPUT: usize = 16 * 1024 * 1024;

/// How much keyboard and paste input may sit unread in a shell's queue.
///
/// The consumer is the channel task, which awaits `data_bytes` and therefore
/// stops draining while the far side is not reading. Without a budget a
/// program that stops reading stdin turned every paste into unbounded growth.
/// This matches the daemon's `MAX_CLIENT_INPUT`, so both paths behave alike.
pub const MAX_PENDING_INPUT: usize = 16 * 1024 * 1024;

/// A remote-forward request is the same kind of "wait for the server to
/// confirm" round trip as a channel open, and parks the actor just as hard: it
/// runs inside the command loop, so a server that never answers
/// `SSH_MSG_GLOBAL_REQUEST` froze every shell, SFTP transfer and tunnel on the
/// connection while `is_alive()` still reported true.
const FORWARD_REQUEST_TIMEOUT: Duration = EXEC_OPEN_TIMEOUT;

/// The whole connect and host-key check, from the first SYN through the
/// version exchange and key exchange. `client::connect` waits inside those
/// exchanges, where russh applies no timeout of its own (keepalive only starts
/// after authentication), so a host that accepts TCP and then stops talking
/// left a tab on "Connecting" for ever. This also has to leave room for the
/// host-key prompt, which runs inside `client::connect`; a 60 s network
/// deadline would cut that dialog off.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(360);

/// A question the user never answers must not park a handshake. A host-key
/// prompt in particular needs time for someone to check the fingerprint on
/// another machine, so this is deliberately generous; what matters is that the
/// wait ends.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(300);

/// A filesystem read of `known_hosts` or a private key must not outlive this.
/// A hung network home would otherwise defeat the surrounding connect/auth
/// deadlines because a blocking poll cannot be cancelled.
const FILE_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// The whole authentication sequence, including the time a person spends in
/// prompts. It leaves room for two full dialogs (password plus a second
/// factor) before a server that stalls ends the attempt, and it is separate
/// from `CONNECT_TIMEOUT` so a prompt is not cut short by the network limit.
const AUTH_TIMEOUT: Duration = Duration::from_secs(660);

/// A server that keeps asking keyboard-interactive questions is not going to
/// stop, and every round costs the user a dialog. A real PAM stack needs a
/// handful.
const MAX_KEYBOARD_INTERACTIVE_ROUNDS: usize = 8;
/// A SOCKS5 client that connects and then stops talking must not hold a tunnel
/// slot for the rest of the session.
const SOCKS5_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Concurrent connections one local tunnel may carry. Anything that opens more
/// than this is refused rather than allowed to spawn tasks without end.
const MAX_TUNNEL_CONNECTIONS: usize = 16;
/// The workspace helper is a local process this actor calls inline, so every
/// step of the exchange needs a deadline of its own.
const WORKSPACE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The workspace API bounds its own request bodies at 16 MiB; the response read
/// needs the same ceiling or a helper that never closes its end grows `response`
/// until the process dies.
const MAX_WORKSPACE_RESPONSE: usize = 16 * 1024 * 1024;

/// An exec channel whose owner has not installed a reader yet. Dropping it
/// (a reply cancellation or the actor's open timeout) spawns a bounded CLOSE
/// instead of dropping the bare channel, which has no close-on-drop.
struct ExecChannel {
    channel: Option<Channel<Msg>>,
}

impl ExecChannel {
    fn new(channel: Channel<Msg>) -> Self {
        Self {
            channel: Some(channel),
        }
    }

    fn get_mut(&mut self) -> &mut Channel<Msg> {
        self.channel.as_mut().expect("exec channel already closed")
    }

    /// Returns true when CLOSE was queued successfully. On timeout the
    /// channel remains in `self`, so Drop gets another bounded attempt.
    async fn close(&mut self) -> bool {
        let Some(channel) = self.channel.as_ref() else {
            return true;
        };
        match tokio::time::timeout(EXEC_CLOSE_TIMEOUT, channel.close()).await {
            Ok(Ok(())) => {
                self.channel = None;
                true
            }
            Ok(Err(err)) => {
                log::debug!("closing an exec channel failed: {err}");
                false
            }
            Err(_) => {
                log::debug!("closing an exec channel timed out");
                false
            }
        }
    }
}

impl Drop for ExecChannel {
    fn drop(&mut self) {
        if let Some(channel) = self.channel.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = tokio::time::timeout(EXEC_CLOSE_TIMEOUT, channel.close()).await;
                });
            }
        }
    }
}

async fn disconnect_bounded(handle: &mut client::Handle<Handler>, reason: &'static str) {
    if tokio::time::timeout(
        EXEC_CLOSE_TIMEOUT,
        handle.disconnect(Disconnect::ByApplication, reason, "en"),
    )
    .await
    .is_err()
    {
        log::warn!("ssh disconnect timed out: {reason}");
    }
}

/// Ask the server to forward a remote port, with a deadline.
///
/// A timeout fails only this request: disconnecting would sacrifice every
/// shell on the connection because the server was slow to answer one global
/// request. The pending request is kept in a bounded task; if the server's
/// late answer allocates a listener, that task immediately cancels it, so a
/// timed-out request does not leave an orphan forward blocking a retry. After
/// the bounded wait, a still-unanswered request is dropped (the connection
/// stays usable; a server that answers even later may hold a loopback
/// listener until the connection closes).
async fn tcpip_forward_bounded(opener: &ChannelOpener, port: u32) -> Result<u32> {
    let forward_opener = opener.clone();
    let cancel_opener = opener.clone();
    let mut forward = Box::pin(async move {
        forward_opener.tcpip_forward("127.0.0.1", port).await
    });
    tokio::select! {
        biased;
        _ = tokio::time::sleep(FORWARD_REQUEST_TIMEOUT) => {}
        result = &mut forward => return match result {
            Ok(port) => Ok(port),
            Err(err) => Err(err).context("sshd did not grant remote TCP forwarding"),
        },
    }
    let requested_port = port;
    tokio::spawn(async move {
        match tokio::time::timeout(EXEC_TIMEOUT, forward).await {
            Ok(Ok(allocated)) => {
                // A fixed-port success reply carries no port (russh reports
                // 0); the port to withdraw is the one originally requested.
                let allocated = if requested_port == 0 {
                    allocated
                } else {
                    requested_port
                };
                if allocated == 0 {
                    log::warn!(
                        "lagging remote-forward request for port 0 answered without an allocated port; cannot cancel it"
                    );
                    return;
                }
                log::warn!(
                    "lagging remote-forward request answered after timeout; cancelling port {allocated}"
                );
                match tokio::time::timeout(
                    FORWARD_REQUEST_TIMEOUT,
                    cancel_opener.cancel_tcpip_forward("127.0.0.1", allocated),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => log::warn!(
                        "cancelling the late remote forward on port {allocated} failed: {err}"
                    ),
                    Err(_) => log::warn!(
                        "cancelling the late remote forward on port {allocated} timed out"
                    ),
                }
            }
            Ok(Err(err)) => {
                log::debug!("lagging remote-forward request ended with an error: {err}");
            }
            Err(_) => log::warn!(
                "remote-forward request for port {requested_port} was still unanswered after the late-cleanup wait; giving up"
            ),
        }
    });
    bail!(
        "the server did not answer the remote-forward request within {}s",
        FORWARD_REQUEST_TIMEOUT.as_secs()
    )
}

/// Withdraw a remote forward on a best-effort basis.
///
/// The callers are rollback paths that already report the failure that got
/// them here, so a timeout here is logged rather than propagated: turning a
/// failed cleanup into a second error would hide the first one.
async fn cancel_forward_bounded(handle: &mut client::Handle<Handler>, port: u32) {
    match tokio::time::timeout(
        FORWARD_REQUEST_TIMEOUT,
        handle.cancel_tcpip_forward("127.0.0.1", port),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => log::warn!("cancelling the remote forward on port {port} failed: {err}"),
        Err(_) => log::warn!("cancelling the remote forward on port {port} timed out"),
    }
}

/// Close one channel without blocking the caller for longer than `EXEC_CLOSE_TIMEOUT`.
///
/// A raw `Channel` has no close-on-drop. Wrapping it in `ExecChannel` means a
/// timed-out or failed close leaves a guard that retries in the background
/// instead of abandoning an open server-side channel.
async fn close_channel_bounded(channel: Channel<Msg>) {
    let mut guard = ExecChannel::new(channel);
    if !guard.close().await {
        log::debug!("closing a channel timed out; retrying in the background");
    }
}

enum OpenOutcome {
    Ready(Result<Channel<Msg>, russh::Error>),
    TimedOut,
    Cancelled,
}

/// Open a channel with a deadline and an optional cancellation signal.
///
/// The opener future owns a `PendingChannelGuard` inside russh. Dropping it
/// here (timeout or cancellation) tells the session to remove the pending
/// channel entry, and any later confirmation is closed rather than leaking a
/// server-side channel. A biased select checks cancellation before polling
/// the opener, so an already-cancelled caller never sends a fresh OPEN.
async fn open_channel_bounded<F, C>(open: F, operation: &str, cancel: C) -> Result<Channel<Msg>>
where
    F: Future<Output = Result<Channel<Msg>, russh::Error>> + Send + 'static,
    C: Future<Output = ()>,
{
    let mut open = Box::pin(open);
    tokio::pin!(cancel);
    let outcome = tokio::select! {
        biased;
        _ = &mut cancel => OpenOutcome::Cancelled,
        _ = tokio::time::sleep(EXEC_OPEN_TIMEOUT) => OpenOutcome::TimedOut,
        result = &mut open => OpenOutcome::Ready(result),
    };
    match outcome {
        OpenOutcome::Ready(Ok(channel)) => Ok(channel),
        OpenOutcome::Ready(Err(err)) => Err(err.into()),
        OpenOutcome::TimedOut => {
            log::debug!("ssh channel open timed out: {operation}");
            drop(open);
            bail!(
                "{operation} timed out after {}s",
                EXEC_OPEN_TIMEOUT.as_secs()
            )
        }
        OpenOutcome::Cancelled => {
            log::debug!("ssh channel open cancelled: {operation}");
            drop(open);
            bail!("{operation} was cancelled")
        }
    }
}

/// Wait until the caller has gone away or the actor is shutting down.
async fn wait_cancel<T>(
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    reply: &mut oneshot::Sender<T>,
) {
    if *cancel.borrow() {
        return;
    }
    tokio::select! {
        _ = cancel.changed() => {}
        _ = reply.closed() => {}
    }
}

/// Wait for actor shutdown only.
async fn wait_cancelled(cancel: &mut tokio::sync::watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    let _ = cancel.changed().await;
}

enum RunOutcome<T> {
    Done(T),
    TimedOut,
    Cancelled,
}

/// Run a setup future with a deadline and a cancellation signal.
async fn run_bounded<F, C>(future: F, timeout: Duration, cancel: C) -> RunOutcome<F::Output>
where
    F: Future,
    C: Future<Output = ()>,
{
    let mut future = Box::pin(future);
    tokio::pin!(cancel);
    tokio::select! {
        biased;
        _ = &mut cancel => RunOutcome::Cancelled,
        _ = tokio::time::sleep(timeout) => RunOutcome::TimedOut,
        result = &mut future => RunOutcome::Done(result),
    }
}

/// Open a session channel with a deadline without abandoning a late OPEN.
async fn open_session_bounded(opener: &ChannelOpener, operation: &str) -> Result<Channel<Msg>> {
    let opener = opener.clone();
    open_channel_bounded(
        async move { opener.channel_open_session().await },
        operation,
        std::future::pending(),
    )
    .await
}

/// Open a session channel unless the caller drops its reply first.
async fn open_session_cancellable<C: Future<Output = ()>>(
    opener: &ChannelOpener,
    operation: &str,
    cancel: C,
) -> Result<Channel<Msg>> {
    let opener = opener.clone();
    open_channel_bounded(
        async move { opener.channel_open_session().await },
        operation,
        cancel,
    )
    .await
}

async fn open_direct_tcpip_bounded<C: Future<Output = ()>>(
    opener: &ChannelOpener,
    host: &str,
    port: u16,
    cancel: C,
) -> Result<Channel<Msg>> {
    let opener = opener.clone();
    let target = host.to_string();
    let operation = format!("forwarding to {host}:{port}");
    open_channel_bounded(
        async move {
            opener
                .channel_open_direct_tcpip(target, u32::from(port), "127.0.0.1", 0)
                .await
        },
        &operation,
        cancel,
    )
    .await
}

/// Submit `exec` on a channel that already exists. A send timeout is not an
/// unconfirmed OPEN; close this channel instead of taking down the shells that
/// share the connection. Taking the `ExecChannel` guard by value means even a
/// future dropped before its first poll still closes the opened channel.
async fn start_exec(mut channel: ExecChannel, command: &str) -> Result<ExecChannel> {
    match tokio::time::timeout(EXEC_OPEN_TIMEOUT, channel.get_mut().exec(true, command)).await {
        Ok(Ok(())) => Ok(channel),
        Ok(Err(err)) => {
            let _ = channel.close().await;
            Err(err.into())
        }
        Err(_) => {
            let _ = channel.close().await;
            bail!(
                "sending the remote command timed out after {}s",
                EXEC_OPEN_TIMEOUT.as_secs()
            )
        }
    }
}

fn append_exec_output(
    out: &mut ExecResult,
    data: &[u8],
    stderr: bool,
    total: &mut usize,
    limit: usize,
) -> Result<()> {
    let next = total
        .checked_add(data.len())
        .filter(|next| *next <= limit)
        .with_context(|| format!("remote command output exceeded {limit} bytes"))?;
    *total = next;
    if stderr {
        out.stderr.extend_from_slice(data);
    } else {
        out.stdout.extend_from_slice(data);
    }
    Ok(())
}

/// Read an exec channel to its close, keeping the channel so a timeout or an
/// output-limit error can still send CLOSE.
///
/// `cancelled` is polled on every message: when the caller drops the reply
/// receiver nobody will use the result, so continuing to run the remote
/// command only wastes a channel and memory.
async fn read_exec(
    mut channel: ExecChannel,
    deadline: tokio::time::Instant,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    mut caller: Option<&mut tokio::sync::oneshot::Sender<Result<ExecResult>>>,
) -> Result<ExecResult> {
    let mut out = ExecResult::default();
    let mut total = 0usize;
    let mut interrupted = false;
    let failure = loop {
        if *cancel.borrow() {
            break Some(anyhow!("the remote command was cancelled"));
        }
        // Closing the reply receiver must interrupt an idle read, not wait
        // for the next message or the 30 second deadline.
        let caller_closed = async {
            if let Some(reply) = caller.as_mut() {
                (**reply).closed().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let message = tokio::select! {
            _ = cancel.changed() => {
                break Some(anyhow!("the remote command was cancelled"));
            }
            _ = caller_closed => {
                break Some(anyhow!("the remote command was cancelled"));
            }
            message = tokio::time::timeout_at(deadline, channel.get_mut().wait()) => message,
        };
        match message {
            Err(_) => {
                break Some(anyhow!(
                    "remote command timed out after {}s",
                    EXEC_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => {
                // The actor saw the transport end without a channel CLOSE.
                interrupted = true;
                break None;
            }
            Ok(Some(ChannelMsg::Data { data })) => {
                if let Err(err) =
                    append_exec_output(&mut out, &data, false, &mut total, MAX_EXEC_OUTPUT)
                {
                    break Some(err);
                }
            }
            Ok(Some(ChannelMsg::ExtendedData { data, .. })) => {
                if let Err(err) =
                    append_exec_output(&mut out, &data, true, &mut total, MAX_EXEC_OUTPUT)
                {
                    break Some(err);
                }
            }
            Ok(Some(ChannelMsg::ExitStatus { exit_status })) => out.exit = Some(exit_status),
            Ok(Some(ChannelMsg::Close)) => break None,
            Ok(Some(_)) => {}
        }
    };
    // A detached future used to drop the channel on every error path, leaving
    // the server holding a command nobody would read. CLOSE is best effort and
    // bounded; the command may keep running on the far end, but the channel
    // does not. Failure to close one exec channel must never take down the
    // other shells and SFTP sessions on this connection.
    let closed = channel.close().await;
    if !closed {
        log::debug!("closing an exec channel failed; its Drop guard will retry");
    }
    if let Some(error) = failure {
        return Err(error);
    }
    if interrupted {
        bail!("the connection closed before the remote command finished");
    }
    if !closed {
        bail!("the remote command channel could not be closed");
    }
    Ok(out)
}

async fn run_exec(opener: &ChannelOpener, command: &str) -> Result<ExecResult> {
    run_exec_with_input(opener, command, None).await
}

/// Run a remote command, optionally feeding a secret to its stdin.
///
/// The mount token must not appear in the server shell's argv: that is
/// world-readable in `/proc/<pid>/cmdline`. The command reads it with `read`
/// from the exec channel instead, which keeps it out of both the shell's and
/// sshfs's argument lists.
async fn run_exec_with_input(
    opener: &ChannelOpener,
    command: &str,
    input: Option<Zeroizing<Vec<u8>>>,
) -> Result<ExecResult> {
    let channel = ExecChannel::new(open_session_bounded(opener, "opening the remote command").await?);
    let mut channel = start_exec(channel, command).await?;
    if let Some(mut input) = input {
        // Move the vector out instead of cloning it: `to_vec` would leave a
        // second, non-zeroizing copy of the mount token behind.
        let bytes = std::mem::take(&mut *input);
        match tokio::time::timeout(
            EXEC_OPEN_TIMEOUT,
            channel.get_mut().data_bytes(bytes),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err.into()),
            Err(_) => bail!(
                "sending the remote command's input timed out after {}s",
                EXEC_OPEN_TIMEOUT.as_secs()
            ),
        }
        // `read` only needs the line, but EOF tells any command that reads
        // again that there is nothing more coming.
        let _ = tokio::time::timeout(EXEC_CLOSE_TIMEOUT, channel.get_mut().eof()).await;
    }
    let (_cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
    read_exec(
        channel,
        tokio::time::Instant::now() + EXEC_TIMEOUT,
        &mut cancel_rx,
        None,
    )
    .await
}

async fn workspace_request(
    port: u16,
    token: &str,
    method: &str,
    route: &str,
    body: Vec<u8>,
) -> Result<Value> {
    // This runs inline in the connection actor's command loop, so an unbounded
    // wait here parks every shell, SFTP operation and tunnel pump queued behind
    // it. A helper that accepts and then stalls - or a half-dead process still
    // holding the port - froze the whole connection.
    let mut socket = tokio::time::timeout(
        WORKSPACE_REQUEST_TIMEOUT,
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .context("connecting to the workspace service timed out")??;
    let request = Zeroizing::new(format!(
        "{method} {route} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    tokio::time::timeout(WORKSPACE_REQUEST_TIMEOUT, async {
        socket.write_all(request.as_bytes()).await?;
        socket.write_all(&body).await
    })
    .await
    .context("sending the workspace request timed out")??;
    // `read_to_end` on an unbounded reader is a second way to wait forever, and
    // a third way to exhaust memory if the helper never closes its end.
    let mut response = Vec::new();
    tokio::time::timeout(
        WORKSPACE_REQUEST_TIMEOUT,
        (&mut socket)
            .take(MAX_WORKSPACE_RESPONSE as u64)
            .read_to_end(&mut response),
    )
    .await
    .context("reading the workspace response timed out")??;
    if response.len() >= MAX_WORKSPACE_RESPONSE {
        bail!(
            "workspace response exceeds the {} byte limit",
            MAX_WORKSPACE_RESPONSE
        );
    }
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .context("invalid workspace response")?;
    let header = String::from_utf8_lossy(&response[..split]);
    let status = header
        .split_whitespace()
        .nth(1)
        .context("workspace response has no status")?;
    let body = &response[split + 4..];
    if status != "200" {
        let error = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned());
        bail!("workspace request failed ({status}): {error}");
    }
    Ok(serde_json::from_slice(body)?)
}

async fn open_sftp(
    opener: &ChannelOpener,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    reply: &mut oneshot::Sender<Result<Arc<SftpSession>>>,
) -> Result<Arc<SftpSession>> {
    let channel = open_session_cancellable(
        opener,
        "opening SFTP",
        wait_cancel(cancel, reply),
    )
    .await?;
    match run_bounded(
        channel.request_subsystem(true, "sftp"),
        EXEC_OPEN_TIMEOUT,
        wait_cancel(cancel, reply),
    )
    .await
    {
        RunOutcome::Done(Ok(())) => {}
        RunOutcome::Done(Err(err)) => {
            close_channel_bounded(channel).await;
            return Err(err.into());
        }
        RunOutcome::TimedOut => {
            close_channel_bounded(channel).await;
            bail!(
                "opening SFTP timed out after {}s",
                EXEC_OPEN_TIMEOUT.as_secs()
            );
        }
        RunOutcome::Cancelled => {
            close_channel_bounded(channel).await;
            bail!("opening SFTP was cancelled");
        }
    }
    let session = match run_bounded(
        SftpSession::new(channel.into_stream()),
        EXEC_OPEN_TIMEOUT,
        wait_cancel(cancel, reply),
    )
    .await
    {
        RunOutcome::Done(result) => result.context("opening the SFTP subsystem")?,
        RunOutcome::TimedOut => bail!(
            "opening SFTP timed out after {}s",
            EXEC_OPEN_TIMEOUT.as_secs()
        ),
        RunOutcome::Cancelled => bail!("opening SFTP was cancelled"),
    };
    if *cancel.borrow() || reply.is_closed() {
        bail!("opening SFTP was cancelled");
    }
    Ok(Arc::new(session))
}

/// Copy bytes between an SSH channel and a local TCP socket until either side
/// ends or the connection shuts down.
async fn pump_socket_until<C: Future<Output = ()>>(
    channel: Channel<Msg>,
    mut socket: TcpStream,
    cancel: C,
) {
    let mut stream = channel.into_stream();
    tokio::select! {
        result = tokio::io::copy_bidirectional(&mut socket, &mut stream) => {
            if let Err(err) = result {
                log::debug!("tunnel pump ended: {err}");
            }
        }
        _ = cancel => {}
    }
}

// ---------------------------------------------------------------------------
// Local / dynamic tunnels
// ---------------------------------------------------------------------------

async fn start_local_listener(
    self_tx: &mpsc::UnboundedSender<Command>,
    tunnel: &Tunnel,
) -> Result<tokio::task::AbortHandle> {
    let listener = TcpListener::bind(("127.0.0.1", tunnel.listen_port))
        .await
        .with_context(|| format!("cannot listen on 127.0.0.1:{}", tunnel.listen_port))?;
    let tx = self_tx.clone();
    let dynamic = tunnel.kind == TunnelKind::Dynamic;
    let (host, port) = (tunnel.remote_host.clone(), tunnel.remote_port);
    let listen_port = tunnel.listen_port;
    let task = tokio::spawn(async move {
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_TUNNEL_CONNECTIONS));
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(err) => {
                    // One failed accept (ECONNABORTED, EMFILE) says nothing about
                    // the listener itself. Breaking here ended the tunnel for the
                    // rest of the session on a transient error.
                    log::warn!("tunnel listener on port {listen_port} failed to accept: {err}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            };
            // Without a bound, any local process could open unlimited sockets
            // at the tunnel port and make the connection actor spawn without end.
            let Ok(permit) = permits.clone().try_acquire_owned() else {
                log::warn!("tunnel on port {listen_port} refused a connection: too many open");
                continue;
            };
            if dynamic {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut socket = socket;
                    // A client that connects and then stops talking must not hold
                    // a permit forever.
                    let handshake = tokio::time::timeout(
                        SOCKS5_HANDSHAKE_TIMEOUT,
                        socks5_handshake(&mut socket),
                    )
                    .await;
                    if let Ok(Ok((host, port))) = handshake {
                        let _ = tx.send(Command::Pump {
                            host,
                            port,
                            socket: Box::new(socket),
                            permit,
                        });
                    }
                });
            } else {
                let _ = tx.send(Command::Pump {
                    host: host.clone(),
                    port,
                    socket: Box::new(socket),
                    permit,
                });
            }
        }
    });
    Ok(task.abort_handle())
}

/// Minimal SOCKS5 handshake (`CONNECT`, no authentication).
async fn socks5_handshake(socket: &mut TcpStream) -> Result<(String, u16)> {
    // The greeting is VER, NMETHODS, METHODS. The first byte is the version,
    // not a length: treating it as one asked a real client for bytes it had
    // already stopped sending, so the handshake blocked until the socket died.
    let mut greeting = [0u8; 2];
    socket.read_exact(&mut greeting).await?;
    if greeting[0] != 0x05 {
        bail!(
            "only SOCKS5 is supported, the client offered version {}",
            greeting[0]
        );
    }
    let mut methods = vec![0u8; usize::from(greeting[1])];
    socket.read_exact(&mut methods).await?;
    if !methods.contains(&0x00) {
        // 0xFF is "no acceptable authentication method".
        let _ = socket.write_all(&[0x05, 0xFF]).await;
        bail!("the SOCKS5 client requires authentication this tunnel does not offer");
    }
    socket.write_all(&[0x05, 0x00]).await?;

    let mut head = [0u8; 4];
    socket.read_exact(&mut head).await?;
    if head[0] != 0x05 || head[1] != 0x01 {
        let _ = socket
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        bail!("only SOCKS5 CONNECT is supported");
    }
    let host = match head[3] {
        0x01 => {
            let mut addr = [0u8; 4];
            socket.read_exact(&mut addr).await?;
            std::net::Ipv4Addr::from(addr).to_string()
        }
        0x03 => {
            let mut l = [0u8; 1];
            socket.read_exact(&mut l).await?;
            let mut name = vec![0u8; l[0] as usize];
            socket.read_exact(&mut name).await?;
            String::from_utf8_lossy(&name).into_owned()
        }
        0x04 => {
            let mut addr = [0u8; 16];
            socket.read_exact(&mut addr).await?;
            std::net::Ipv6Addr::from(addr).to_string()
        }
        other => bail!("unsupported SOCKS address type {other}"),
    };
    let mut port_bytes = [0u8; 2];
    socket.read_exact(&mut port_bytes).await?;
    let port = u16::from_be_bytes(port_bytes);
    socket
        .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
        .await?;
    Ok((host, port))
}
// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

struct AuthContext {
    username: String,
    host: String,
    port: u16,
    password: Option<Zeroizing<String>>,
    private_key: Option<PathBuf>,
    use_agent: bool,
    prompter: Prompter,
}

impl AuthContext {
    async fn run(&self, handle: &mut client::Handle<Handler>) -> Result<()> {
        // `none` is the standard way to learn which methods the server offers.
        let mut remaining = match handle.authenticate_none(&self.username).await? {
            client::AuthResult::Success => return Ok(()),
            client::AuthResult::Failure {
                remaining_methods, ..
            } => remaining_methods,
        };
        log::debug!(
            "{} offers: {}",
            self.host,
            remaining
                .iter()
                .map(<&str>::from)
                .collect::<Vec<_>>()
                .join(", ")
        );

        if remaining.contains(&MethodKind::PublicKey) {
            match &self.private_key {
                Some(path) => {
                    if self.with_key(handle, path).await? {
                        return Ok(());
                    }
                }
                None => {
                    if self.use_agent && self.with_agent(handle).await {
                        return Ok(());
                    }
                }
            }
        }

        if remaining.contains(&MethodKind::Password) {
            let mut supplied = self.password.clone();
            let mut incorrect = false;
            loop {
                let password = match supplied.take() {
                    Some(password) => password,
                    None => match self
                        .prompter
                        .ask(Challenge::Password {
                            host: self.host.clone(),
                            username: self.username.clone(),
                            port: self.port,
                            incorrect,
                        })
                        .await
                    {
                        Reply::Secret(password) => Zeroizing::new(password),
                        _ => break,
                    },
                };
                match handle
                    .authenticate_password(&self.username, password.to_string())
                    .await?
                {
                    client::AuthResult::Success => return Ok(()),
                    client::AuthResult::Failure {
                        remaining_methods, ..
                    } => remaining = remaining_methods,
                }
                incorrect = true;
                if !remaining.contains(&MethodKind::Password) {
                    break;
                }
            }
        }

        if remaining.contains(&MethodKind::KeyboardInteractive) {
            return self.keyboard_interactive(handle).await;
        }

        bail!("authentication failed: no accepted method")
    }

    async fn with_key(&self, handle: &mut client::Handle<Handler>, path: &Path) -> Result<bool> {
        let exists_path = path.to_path_buf();
        match bounded_blocking(move || exists_path.exists()).await {
            Ok(true) => {}
            Ok(false) => bail!("private key {} does not exist", path.display()),
            Err(err) => bail!("cannot check {}: {err}", path.display()),
        }
        let unencrypted_path = path.to_path_buf();
        // A timeout here means we cannot tell; treat it as encrypted and let
        // the passphrase prompt / bounded key load decide.
        let unencrypted = bounded_blocking(move || looks_unencrypted(&unencrypted_path))
            .await
            .unwrap_or(false);
        let mut prompted = false;
        let key = loop {
            let passphrase = if unencrypted && !prompted {
                None
            } else {
                match self
                    .prompter
                    .ask(Challenge::Passphrase {
                        key: path.to_path_buf(),
                        incorrect: prompted,
                    })
                    .await
                {
                    Reply::Secret(pass) => Some(pass),
                    _ => return Ok(false),
                }
            };
            let load_path = path.to_path_buf();
            match bounded_blocking(move || load_secret_key(&load_path, passphrase.as_deref())).await
            {
                Ok(Ok(key)) => break key,
                Ok(Err(err)) if !prompted => {
                    prompted = true;
                    log::debug!("loading {}: {err}", path.display());
                }
                Ok(Err(err)) => bail!("cannot load {}: {err}", path.display()),
                Err(err) => bail!("cannot load {}: {err}", path.display()),
            }
        };

        let hash = handle.best_supported_rsa_hash().await?.flatten();
        let result = handle
            .authenticate_publickey(
                self.username.clone(),
                PrivateKeyWithHashAlg::new(Arc::new(key), hash),
            )
            .await?;
        Ok(result.success())
    }

    async fn with_agent(&self, handle: &mut client::Handle<Handler>) -> bool {
        let Some(mut agent) = connect_agent().await else {
            log::debug!("no ssh agent available");
            return false;
        };
        let Ok(identities) = agent.request_identities().await else {
            return false;
        };
        let hash = handle
            .best_supported_rsa_hash()
            .await
            .ok()
            .flatten()
            .flatten();
        for identity in identities {
            let public = identity.public_key().into_owned();
            match handle
                .authenticate_publickey_with(self.username.clone(), public, hash, &mut agent)
                .await
            {
                Ok(result) if result.success() => return true,
                Ok(_) => {}
                Err(err) => log::debug!("agent signature rejected: {err:?}"),
            }
        }
        false
    }

    async fn keyboard_interactive(&self, handle: &mut client::Handle<Handler>) -> Result<()> {
        let mut response = handle
            .authenticate_keyboard_interactive_start(self.username.clone(), None::<String>)
            .await?;
        // A stored password answers a plain password challenge silently. Servers
        // that only offer keyboard-interactive (Ubuntu/PAM does this by default)
        // would otherwise pop the dialog on every connect even when the password
        // is already in the session.
        let mut auto = self.password.clone().filter(|p| !p.is_empty());
        // A server that keeps sending InfoRequest would otherwise open a new
        // dialog for every round, with no way for the user to stop it short of
        // closing the tab.
        let mut rounds = 0usize;
        loop {
            response = match response {
                client::KeyboardInteractiveAuthResponse::Success => return Ok(()),
                client::KeyboardInteractiveAuthResponse::Failure { .. } => {
                    bail!("keyboard-interactive authentication failed")
                }
                client::KeyboardInteractiveAuthResponse::InfoRequest {
                    name,
                    instructions,
                    prompts,
                } => {
                    rounds += 1;
                    if rounds > MAX_KEYBOARD_INTERACTIVE_ROUNDS {
                        bail!(
                            "the server asked more than {MAX_KEYBOARD_INTERACTIVE_ROUNDS} \
                             keyboard-interactive questions"
                        );
                    }
                    let prompts: Vec<SecretPrompt> = prompts
                        .into_iter()
                        .map(|p| SecretPrompt {
                            text: p.prompt,
                            echo: p.echo,
                        })
                        .collect();
                    let plain = is_plain_password_prompt(&prompts);
                    let answers = match (plain, auto.take()) {
                        (true, Some(password)) => vec![password.to_string(); prompts.len()],
                        _ => match self
                            .prompter
                            .ask(Challenge::KeyboardInteractive {
                                host: self.host.clone(),
                                username: self.username.clone(),
                                port: self.port,
                                name,
                                instructions,
                                prompts,
                            })
                            .await
                        {
                            Reply::Responses(answers) => answers,
                            _ => bail!("authentication cancelled"),
                        },
                    };
                    handle
                        .authenticate_keyboard_interactive_respond(answers)
                        .await?
                }
            };
        }
    }
}

/// True when the server is only asking for the login password (no 2FA).
/// Whether these prompts are the server asking for the account password.
///
/// "No echo" alone is not enough: servers also ask that way for a one-time
/// code, a PIN, or "type YES to confirm". Answering one of those with the saved
/// password would be wrong, and *storing* one as the password is worse - it
/// would be replayed at the next connection in place of the real one. The text
/// is checked as well, so only something that says it is a password is treated
/// as one.
pub fn is_plain_password_prompt(prompts: &[SecretPrompt]) -> bool {
    prompts.len() == 1 && !prompts[0].echo && asks_for_password(&prompts[0].text)
}

/// Whether a prompt's wording is asking for the account password.
///
/// A prompt has to name a password *and* not name something else that is also
/// asked for without echo. The negation matters because the common phrasing for
/// the second factor is "One-time password:", which contains "password" and
/// would otherwise be taken for the real one - storing it would replace a good
/// saved password with a code that expires in thirty seconds.
fn asks_for_password(text: &str) -> bool {
    let lower = text.to_lowercase();
    let names_password =
        lower.contains("password") || lower.contains("passphrase") || lower.contains("密码");
    let names_something_else = [
        "one-time",
        "one time",
        "onetime",
        "otp",
        "verification code",
        "verify code",
        "security code",
        "token",
        "pin:",
        "passcode",
        "challenge",
    ]
    .iter()
    .any(|word| lower.contains(word));
    names_password && !names_something_else
}

/// OpenSSH marks encrypted keys with a header, so plain keys never prompt.
fn looks_unencrypted(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .map(|text| !text.contains("ENCRYPTED"))
        .unwrap_or(false)
}

/// Try Pageant first on Windows, then the `SSH_AUTH_SOCK` agent.
async fn connect_agent() -> Option<AgentClient<Box<dyn AgentStream + Send + Unpin + 'static>>> {
    #[cfg(windows)]
    {
        if let Ok(client) = AgentClient::connect_pageant().await {
            return Some(client.dynamic());
        }
        if let Ok(pipe) = std::env::var("SSH_AUTH_SOCK") {
            if let Ok(client) = AgentClient::connect_named_pipe(pipe.as_str()).await {
                return Some(client.dynamic());
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        AgentClient::connect_env()
            .await
            .ok()
            .map(|client| client.dynamic())
    }
}

/// The POSIX shell probe used when a shell does not send OSC 7.
///
/// Kept as a free function so a test can syntax-check it: a typo here makes
/// follow mode silently stop, because the exec's stderr is never shown.
fn cwd_probe_script(user: &str) -> String {
    format!(
        r#"u={user}; me=$$
# Read /proc with the shell itself. Spawning awk for every process made this
# probe take ten seconds on a busy host, which looked like follow doing
# nothing at all, and a minimal server may not have awk.
IFS= read -r _myterm_line < /proc/$me/stat 2>/dev/null || exit 0
_myterm_rest=${{_myterm_line##*) }}
_myterm_pp=${{_myterm_rest#* }}
parent=${{_myterm_pp%% *}}
walk() {{
  _myterm_pid=$1; _myterm_depth=$2
  [ "$_myterm_depth" -gt 6 ] && return
  for _myterm_s in /proc/[0-9]*; do
    _myterm_sp=${{_myterm_s#/proc/}}
    [ "$_myterm_sp" = "$me" ] && continue
    IFS= read -r _myterm_line < "$_myterm_s/stat" 2>/dev/null || continue
    _myterm_rest=${{_myterm_line##*) }}
    _myterm_pp=${{_myterm_rest#* }}
    _myterm_pp=${{_myterm_pp%% *}}
    [ "$_myterm_pp" = "$_myterm_pid" ] || continue
    _myterm_comm=${{_myterm_line#*(}}
    _myterm_comm=${{_myterm_comm%%)*}}
    _myterm_comm=${{_myterm_comm#-}}
    case "$_myterm_comm" in
      bash|zsh|fish|sh|dash|ash|ksh|mksh|tcsh|csh|nu|elvish|xonsh|pwsh|powershell)
        _myterm_cmd=$(tr '\000' ' ' < "$_myterm_s/cmdline" 2>/dev/null) || _myterm_cmd=
        case "$_myterm_cmd" in
          # An exec helper (`sh -c ...`) is not an interactive shell.
          *" -c "*) ;;
          *)
            _myterm_cwd=$(readlink "$_myterm_s/cwd" 2>/dev/null) || continue
            case "$_myterm_cwd" in /*) printf '%s\n' "$_myterm_cwd";; esac
            ;;
        esac
        ;;
      *)
        # A subshell gives each recursive frame its own shell variables; the
        # parent loop's pid and depth must survive two sibling branches.
        ( walk "$_myterm_sp" $((_myterm_depth + 1)) )
        ;;
    esac
  done
}}
# Some servers run the exec channel and the pty in the same sshd process.
_myterm_parent_cmd=$(tr '\000' ' ' < /proc/$parent/cmdline 2>/dev/null) || exit 0
case "$_myterm_parent_cmd" in
  *"$u@pts/"*) walk "$parent" 0; exit 0;;
esac
# Normally the exec channel is a sibling under the connection's [priv]
# process. OpenSSH 9.8 calls the session process sshd-session, so match the
# user@pts part rather than the old sshd: prefix.
IFS= read -r _myterm_line < /proc/$parent/stat 2>/dev/null || exit 0
_myterm_rest=${{_myterm_line##*) }}
_myterm_pp=${{_myterm_rest#* }}
grand=${{_myterm_pp%% *}}
for _myterm_d in /proc/[0-9]*; do
  _myterm_pid=${{_myterm_d#/proc/}}
  IFS= read -r _myterm_line < "$_myterm_d/stat" 2>/dev/null || continue
  _myterm_rest=${{_myterm_line##*) }}
  _myterm_pp=${{_myterm_rest#* }}
  _myterm_pp=${{_myterm_pp%% *}}
  [ "$_myterm_pp" = "$grand" ] || continue
  _myterm_cmd=$(tr '\000' ' ' < "$_myterm_d/cmdline" 2>/dev/null) || continue
  case "$_myterm_cmd" in *"$u@pts/"*) ;; *) continue;; esac
  walk "$_myterm_pid" 0
done
true"#,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::ChannelId;

    #[test]
    fn the_transport_config_keeps_the_probe_interval_and_limit() {
        let config = client_config(Some(crate::config::KEEPALIVE_INTERVAL), 3);
        assert_eq!(
            config.keepalive_interval,
            Some(crate::config::KEEPALIVE_INTERVAL)
        );
        assert_eq!(config.keepalive_max, 3);
    }

    #[test]
    fn cipher_override_restricts_preferences_without_changing_the_default() {
        for name in [
            "chacha20-poly1305@openssh.com",
            "aes256-gcm@openssh.com",
            "aes256-ctr",
            "aes192-ctr",
            "aes128-ctr",
        ] {
            let cipher = parse_ssh_cipher(name).unwrap_or_else(|| panic!("{name} is allowed"));
            let restricted = client_config_with_cipher(None, 0, Some(cipher));
            assert_eq!(restricted.preferred.cipher.as_ref(), &[cipher]);
        }
        let padded = parse_ssh_cipher(" aes256-gcm@openssh.com ").expect("trimmed cipher");
        assert_eq!(
            client_config_with_cipher(None, 0, Some(padded))
                .preferred
                .cipher
                .as_ref(),
            &[padded]
        );
        assert_eq!(parse_ssh_cipher("not-a-cipher"), None);
        assert_eq!(parse_ssh_cipher("   "), None);
        assert_eq!(
            parse_ssh_cipher("none"),
            None,
            "an override must never disable transport encryption"
        );
        assert_eq!(parse_ssh_cipher("clear"), None);
        assert_eq!(
            parse_ssh_cipher("aes128-cbc"),
            None,
            "only the default secure cipher list may be selected"
        );
        assert_eq!(
            parse_ssh_cipher("aes128-gcm@openssh.com"),
            None,
            "supported non-default ciphers must still be rejected"
        );

        let default = client_config_with_cipher(None, 0, None);
        assert!(
            default.preferred.cipher.len() > 1,
            "the normal preference list must stay unrestrained"
        );
        assert!(
            default
                .preferred
                .cipher
                .iter()
                .any(|name| name.as_ref() == "chacha20-poly1305@openssh.com")
        );
    }

    #[test]
    fn a_session_always_gets_the_fixed_keepalive_interval() {
        let mut session = crate::config::Session::new(crate::config::Protocol::Ssh);
        session.keepalive_max = 3;
        let (prompter, _requests) = Prompter::channel();
        let opts = ConnectOptions::from_session(&session, prompter);
        assert_eq!(
            opts.keepalive,
            Some(crate::config::KEEPALIVE_INTERVAL),
            "the probe interval is fixed, not a session setting"
        );
        assert_eq!(opts.keepalive_max, 3);
    }

    #[test]
    fn exec_output_is_limited_across_stdout_and_stderr_together() {
        let mut out = ExecResult::default();
        let mut total = 0;
        append_exec_output(&mut out, b"abc", false, &mut total, 4).unwrap();
        append_exec_output(&mut out, b"d", true, &mut total, 4).unwrap();
        assert_eq!(total, 4);
        assert!(append_exec_output(&mut out, b"e", true, &mut total, 4).is_err());
        assert_eq!(out.stdout, b"abc");
        assert_eq!(out.stderr, b"d");
    }

    #[test]
    fn the_cwd_probe_script_is_valid_posix_shell() {
        #[cfg(unix)]
        {
            let script = cwd_probe_script("root");
            let Ok(output) = std::process::Command::new("sh")
                .args(["-n", "-c", &script])
                .output()
            else {
                return; // a container without /bin/sh; the release hosts have one
            };
            assert!(
                output.status.success(),
                "sh rejected the cwd probe: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn prompt(text: &str, echo: bool) -> SecretPrompt {
        SecretPrompt {
            text: text.into(),
            echo,
        }
    }

    /// Only a prompt that says it wants a password is answered with the saved
    /// one.
    ///
    /// "No echo" alone was the old test, and it also matched a one-time code,
    /// a PIN and a "type YES to confirm". Answering those from the bookmark was
    /// wrong, and saving the answer as the password would replay it at the next
    /// connection in place of the real one.
    #[test]
    fn only_a_password_prompt_counts_as_one() {
        for text in [
            "Password:",
            "password for deploy:",
            "Enter passphrase for key:",
            "请输入密码：",
        ] {
            assert!(
                is_plain_password_prompt(&[prompt(text, false)]),
                "{text:?} asks for a password"
            );
        }

        for text in [
            "Verification code:",
            "Type YES to destroy the volume:",
            "MFA token:",
        ] {
            assert!(
                !is_plain_password_prompt(&[prompt(text, false)]),
                "{text:?} must not be answered from the bookmark"
            );
        }

        // The second factor is often worded with "password" in it. Treating
        // this as the account password stored an expiring code in place of the
        // real secret, which is worse than storing nothing: the next connection
        // replays the dead code and the working password is gone.
        assert!(!is_plain_password_prompt(&[prompt(
            "One-time password:",
            false
        )]));
        for text in [
            "Password (one-time):",
            "One time passcode:",
            "OTP:",
            "Password or verification code:",
            "PIN for your RSA token:",
        ] {
            assert!(
                !is_plain_password_prompt(&[prompt(text, false)]),
                "{text:?} is a second factor, not the account password"
            );
        }

        // The plain forms still are one.
        for text in ["Password:", "password for root:", "密码：", "Passphrase:"] {
            assert!(
                is_plain_password_prompt(&[prompt(text, false)]),
                "{text:?} is the account password"
            );
        }

        // A prompt that echoes is not a secret at all.
        assert!(!is_plain_password_prompt(&[prompt("Password:", true)]));

        // Several prompts are a conversation, not one password.
        assert!(!is_plain_password_prompt(&[
            prompt("Password:", false),
            prompt("Password again:", false),
        ]));

        // Nothing to answer.
        assert!(!is_plain_password_prompt(&[]));
    }

    #[tokio::test]
    async fn a_bounded_sink_waits_instead_of_growing() {
        let (sink, mut rx) = TermSink::bounded(1);
        assert!(sink.send(TermEvent::Data(b"one".to_vec())).await);
        let waiting = sink.clone();
        let blocked =
            tokio::spawn(async move { waiting.send(TermEvent::Data(b"two".to_vec())).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!blocked.is_finished(), "the second send did not wait");
        rx.recv().await.expect("first chunk");
        assert!(blocked.await.unwrap());
        assert!(matches!(rx.recv().await, Some(TermEvent::Data(bytes)) if bytes == b"two"));
    }

    /// Input past the budget is dropped, not queued.
    ///
    /// The channel is unbounded, so a shell that stops reading stdin (Ctrl+S,
    /// a full-screen app, a stuck `read`) used to turn every paste into
    /// unbounded growth. `test_channel` hands back a receiver nobody drains,
    /// which is exactly the wedged-consumer shape.
    #[test]
    fn input_past_the_budget_is_dropped_not_queued() {
        let (handle, mut rx) = TerminalHandle::test_channel();
        let chunk = vec![b'x'; MAX_PENDING_INPUT / 2];
        handle.send(chunk.clone()).unwrap();
        handle.send(chunk.clone()).unwrap();
        assert!(
            rx.try_recv().is_ok(),
            "input inside the budget must reach the shell"
        );
        // One more chunk now exceeds the ceiling and must be refused.
        handle.send(vec![b'y'; MAX_PENDING_INPUT / 2 + 1]).unwrap();
        let mut queued = 0usize;
        while let Ok(TermInput::Data(bytes)) = rx.try_recv() {
            queued += bytes.len();
        }
        assert!(
            queued <= MAX_PENDING_INPUT,
            "the queue held {queued} bytes, past the {MAX_PENDING_INPUT} budget"
        );
    }

    /// The budget has to be released when a chunk is consumed, or one large
    /// paste would permanently consume the whole ceiling.
    #[test]
    fn the_budget_is_released_when_a_chunk_is_consumed() {
        let (handle, mut rx) = TerminalHandle::test_channel();
        let chunk = vec![b'x'; MAX_PENDING_INPUT];
        // Fill to the ceiling, drain it the way the channel task does, then
        // send again: the second send must be accepted.
        handle.send(chunk.clone()).unwrap();
        while let Ok(TermInput::Data(bytes)) = rx.try_recv() {
            handle.pending.fetch_sub(bytes.len(), Ordering::SeqCst);
        }
        handle.send(b"after".to_vec()).unwrap();
        assert!(
            rx.try_recv().is_ok(),
            "the budget was not released after the queue drained"
        );
    }

    /// A blocking filesystem read must not defeat the surrounding connect
    /// deadline just because the async runtime cannot cancel a blocked poll.
    #[tokio::test]
    async fn a_blocked_filesystem_helper_times_out() {
        let started = std::time::Instant::now();
        let result = bounded_blocking_with(Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_secs(1));
            7u8
        })
        .await;
        assert!(result.is_err(), "a blocked helper returned success");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the timeout did not return promptly"
        );
    }

    #[derive(Clone)]
    struct LateOpenShared {
        delays: Arc<Mutex<std::collections::VecDeque<Duration>>>,
        delayed: Arc<Mutex<std::collections::HashSet<ChannelId>>>,
        opened: Arc<Mutex<usize>>,
        opened_notify: Arc<tokio::sync::Notify>,
        closed: Arc<Mutex<Vec<ChannelId>>>,
        commands: Arc<Mutex<Vec<String>>>,
        forward_cancels: Arc<Mutex<Vec<u32>>>,
        closed_notify: Arc<tokio::sync::Notify>,
    }

    struct LateOpenGateway {
        shared: LateOpenShared,
        channels: HashMap<ChannelId, Channel<russh::server::Msg>>,
    }

    impl russh::server::Handler for LateOpenGateway {
        type Error = russh::Error;

        async fn auth_none(&mut self, _: &str) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            channel: Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            let id = channel.id();
            *self.shared.opened.lock().unwrap() += 1;
            self.shared.opened_notify.notify_one();
            let delay = self.shared.delays.lock().unwrap().pop_front();
            if let Some(delay) = delay.filter(|delay| !delay.is_zero()) {
                self.shared.delayed.lock().unwrap().insert(id);
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    reply.accept().await;
                    drop(channel);
                });
            } else {
                reply.accept().await;
                self.channels.insert(id, channel);
            }
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            command: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if command == b"disconnect" {
                session.disconnect(Disconnect::ByApplication, "maintenance window", "en")?;
                return Ok(());
            }
            self.shared
                .commands
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(command).into_owned());
            session.channel_success(channel)?;
            session.data(channel, b"ok\n".to_vec())?;
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            session.close(channel)?;
            Ok(())
        }

        async fn tcpip_forward(
            &mut self,
            _: &str,
            port: &mut u32,
            _: &mut russh::server::Session,
        ) -> Result<bool, Self::Error> {
            // Longer than the test's forward-request deadline; the connection
            // must survive this slow global request.
            tokio::time::sleep(EXEC_OPEN_TIMEOUT + Duration::from_millis(200)).await;
            *port = 43210;
            Ok(true)
        }

        async fn cancel_tcpip_forward(
            &mut self,
            _: &str,
            port: u32,
            _: &mut russh::server::Session,
        ) -> Result<bool, Self::Error> {
            self.shared.forward_cancels.lock().unwrap().push(port);
            self.shared.closed_notify.notify_one();
            Ok(true)
        }

        async fn channel_close(
            &mut self,
            channel: ChannelId,
            _: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            self.channels.remove(&channel);
            if self.shared.delayed.lock().unwrap().remove(&channel) {
                self.shared.closed.lock().unwrap().push(channel);
                self.shared.closed_notify.notify_one();
            }
            Ok(())
        }
    }

    async fn wait_late_channel_closed(shared: &LateOpenShared, count: usize) {
        tokio::time::timeout(Duration::from_secs(4), async {
            while shared.closed.lock().unwrap().len() < count {
                shared.closed_notify.notified().await;
            }
        })
        .await
        .expect("the late channel was not closed by the client");
    }

    async fn wait_opened(shared: &LateOpenShared, count: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while *shared.opened.lock().unwrap() < count {
                shared.opened_notify.notified().await;
            }
        })
        .await
        .expect("the connection did not send all expected channel opens");
    }

    async fn late_open_connection(
        delays: Vec<Duration>,
    ) -> (Connection, LateOpenShared, tokio::task::JoinHandle<()>) {
        use russh::keys::PrivateKey;
        use russh::server;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = LateOpenShared {
            delays: Arc::new(Mutex::new(delays.into())),
            delayed: Arc::new(Mutex::new(std::collections::HashSet::new())),
            opened: Arc::new(Mutex::new(0)),
            opened_notify: Arc::new(tokio::sync::Notify::new()),
            closed: Arc::new(Mutex::new(Vec::new())),
            commands: Arc::new(Mutex::new(Vec::new())),
            forward_cancels: Arc::new(Mutex::new(Vec::new())),
            closed_notify: Arc::new(tokio::sync::Notify::new()),
        };
        let server_shared = shared.clone();
        let server_config = Arc::new(server::Config {
            keys: vec![PrivateKey::random(
                &mut russh::keys::key::safe_rng(),
                russh::keys::Algorithm::Ed25519,
            )
            .unwrap()],
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            inactivity_timeout: None,
            keepalive_interval: None,
            ..Default::default()
        });
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            server::run_stream(
                server_config,
                socket,
                LateOpenGateway {
                    shared: server_shared,
                    channels: HashMap::new(),
                },
            )
            .await
            .unwrap()
            .await
            .unwrap();
        });

        let (prompter, mut prompts) = Prompter::channel();
        tokio::spawn(async move {
            while let Some(request) = prompts.recv().await {
                let reply = match request.challenge {
                    Challenge::HostKey(_) => Reply::TrustKey(Trust::Once),
                    _ => Reply::Cancel,
                };
                let _ = request.reply.send(reply);
            }
        });
        let session = crate::config::Session {
            host: "127.0.0.1".into(),
            username: "timeout-test".into(),
            port,
            ..Default::default()
        };
        let conn = Connection::connect(ConnectOptions::from_session(&session, prompter))
            .await
            .unwrap();
        (conn, shared, server)
    }

    /// A slow CHANNEL_OPEN must fail that exec only: other commands keep
    /// working, and late confirmations are closed without disconnecting the
    /// transport, including after the caller has timed out or gone away.
    #[tokio::test]
    async fn late_channel_confirmations_do_not_disconnect_the_connection() {
        let (conn, shared, server) = late_open_connection(vec![
            // After the open deadline, so the late confirmation is closed by
            // the cancelled-pending cleanup path.
            EXEC_OPEN_TIMEOUT + Duration::from_millis(300),
        ])
        .await;

        // Phase 1: open times out at EXEC_OPEN_TIMEOUT, then the server
        // confirms late; the client must close that channel.
        let err = conn
            .exec("late-one")
            .await
            .expect_err("slow open must fail this exec");
        assert!(err.to_string().contains("timed out"), "unexpected: {err:#}");
        assert!(conn.is_alive(), "a slow channel open killed the connection");

        // Another command still works on the same connection.
        let ok = conn.exec("echo ok").await.unwrap();
        assert!(ok.ok());
        assert_eq!(ok.stdout_text(), "ok\n");
        wait_late_channel_closed(&shared, 1).await;
        assert!(conn.is_alive());

        // Phase 2: a much later confirmation must still close the channel and
        // leave the connection usable.
        shared
            .delays
            .lock()
            .unwrap()
            .push_back(EXEC_OPEN_TIMEOUT + Duration::from_millis(500));
        let err = conn
            .exec("late-two")
            .await
            .expect_err("slow open must fail this exec");
        assert!(err.to_string().contains("timed out"), "unexpected: {err:#}");
        wait_late_channel_closed(&shared, 2).await;
        assert!(conn.is_alive(), "late confirmation killed the connection");

        let ok = conn.exec("echo again").await.unwrap();
        assert_eq!(ok.stdout_text(), "ok\n");
        assert_eq!(
            *shared.commands.lock().unwrap(),
            vec!["echo ok".to_string(), "echo again".to_string()]
        );

        conn.close().await;
        drop(conn);
        server.abort();
    }

    #[tokio::test]
    async fn slow_remote_forward_does_not_disconnect_and_is_cancelled_late() {
        let (conn, shared, server) = late_open_connection(Vec::new()).await;
        let tunnel = crate::config::Tunnel {
            kind: crate::config::TunnelKind::Remote,
            listen_port: 43210,
            remote_host: "localhost".into(),
            remote_port: 80,
        };
        let err = conn.start_tunnel(&tunnel).await.unwrap_err();
        assert!(
            err.to_string().contains("remote-forward"),
            "unexpected tunnel error: {err:#}"
        );
        assert!(
            conn.is_alive(),
            "a slow forward request killed the connection"
        );
        let ok = conn.exec("after-forward").await.unwrap();
        assert_eq!(ok.stdout_text(), "ok\n");
        assert!(conn.active_tunnels().is_empty());
        tokio::time::timeout(Duration::from_secs(2), async {
            while shared.forward_cancels.lock().unwrap().is_empty() {
                shared.closed_notify.notified().await;
            }
        })
        .await
        .expect("the late forward was not cancelled");
        assert_eq!(*shared.forward_cancels.lock().unwrap(), vec![43210]);

        conn.close().await;
        drop(conn);
        server.abort();
    }

    #[tokio::test]
    async fn server_disconnect_reason_reaches_connection_error() {
        let (conn, _shared, server) = late_open_connection(Vec::new()).await;
        let _ = conn.exec("disconnect").await;
        let reason = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !conn.is_alive() {
                    break conn.error();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the connection did not notice the server disconnect");
        let reason = reason.expect("the server's disconnect reason was dropped");
        assert!(reason.contains("maintenance window"), "{reason}");
        drop(conn);
        server.abort();
    }

    /// Dropping exec callers while their channels are still opening cancels
    /// the opens and releases the four exec slots, instead of leaving probes
    /// holding every slot until the channel-open deadline.
    #[tokio::test]
    async fn dropping_execs_cancels_their_slow_opens_and_frees_slots() {
        let slow = EXEC_OPEN_TIMEOUT * 3;
        let (conn, shared, server) = late_open_connection(vec![
            slow, slow, slow, slow,
        ])
        .await;

        let tasks: Vec<_> = (0..4)
            .map(|i| {
                let waiting = conn.clone();
                tokio::spawn(async move { waiting.exec(&format!("abandoned-{i}")).await })
            })
            .collect();
        wait_opened(&shared, 4).await;
        let started = std::time::Instant::now();
        for task in tasks {
            task.abort();
            let _ = task.await;
        }

        // A fifth command needs a slot. Without cancellation the four
        // abandoned opens would hold all permits until EXEC_OPEN_TIMEOUT.
        let mut fifth = None;
        while started.elapsed() < EXEC_OPEN_TIMEOUT {
            match conn.exec("fifth").await {
                Ok(ok) => {
                    fifth = Some(ok);
                    break;
                }
                Err(err) if err.to_string().contains("too many remote commands") => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(err) => panic!("fifth exec failed unexpectedly: {err:#}"),
            }
        }
        let fifth = fifth.expect("cancellation did not release an exec slot before the deadline");
        assert!(
            started.elapsed() < EXEC_OPEN_TIMEOUT * 2 / 3,
            "the cancelled opens held their slots for nearly the full deadline"
        );
        assert_eq!(fifth.stdout_text(), "ok\n");
        assert_eq!(*shared.commands.lock().unwrap(), vec!["fifth"]);

        // The late confirmations for all four abandoned opens are closed.
        wait_late_channel_closed(&shared, 4).await;
        assert!(conn.is_alive());

        conn.close().await;
        drop(conn);
        server.abort();
    }
}
