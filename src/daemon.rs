//! A small session daemon for local terminals.
//!
//! The UI process used to own every local pseudo-terminal. When the window
//! froze and the watchdog replaced the process, the shell and its scrollback
//! went with it. The daemon owns the pty instead: the UI attaches over a Unix
//! socket, and a restarted UI attaches to the same shell.
//!
//! The daemon is deliberately narrow. It owns local ptys only; SSH, SFTP and
//! the monitor keep their existing connection actor in the UI process. The
//! protocol is a length-prefixed binary frame, not JSON: terminal output is
//! the hot path and base64 would add a third more bytes for no benefit.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::ssh::client::{TermEvent, TermSink};
use crate::ssh::local::{spawn_raw, RawPty};

const SOCKET_NAME: &str = "mytermd.sock";
const MAX_FRAME: usize = 9 * 1024 * 1024;
/// Client-side input waiting to be written. Mirrors the daemon budget so a
/// stopped daemon cannot grow the UI process without bound.
const MAX_CLIENT_INPUT: usize = 16 * 1024 * 1024;
const MAX_HISTORY: usize = 4 * 1024 * 1024;
/// Input waiting for a shell that is not reading. A single paste can be
/// several megabytes, so this is a byte budget, not just a message count.
const MAX_INPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_SESSIONS: usize = 32;
/// More than one connection per pane would already be a bug; this only stops
/// a same-user client from parking an unbounded number of handler threads.
const MAX_CLIENTS: usize = 64;
const OUTPUT_QUEUE: usize = 64;
const DETACH_GRACE: Duration = Duration::from_secs(60);
const DEAD_GRACE: Duration = Duration::from_secs(5);
const DAEMON_IDLE_EXIT: Duration = Duration::from_secs(60);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

const CLIENT_ATTACH: u8 = 1;
const CLIENT_INPUT: u8 = 2;
const CLIENT_RESIZE: u8 = 3;
const CLIENT_DETACH: u8 = 4;
const CLIENT_CLOSE: u8 = 5;
/// Close a freshly created session only if no other view attached in the
/// meantime. A stale attach worker uses this instead of `CLIENT_CLOSE`, so it
/// cannot kill a shell a newer view has already taken over.
const CLIENT_CLOSE_UNUSED: u8 = 6;

const SERVER_REPLAY: u8 = 1;
const SERVER_OUTPUT: u8 = 2;
const SERVER_EXIT: u8 = 3;
const SERVER_ERROR: u8 = 4;

const REPLAY_TRUNCATED: u8 = 1;
const REPLAY_CREATED: u8 = 2;

// ---------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------

fn write_frame(writer: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(io::Error::other("daemon frame is too large"));
    }
    let mut head = [0u8; 5];
    head[..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    head[4] = kind;
    writer.write_all(&head)?;
    writer.write_all(payload)?;
    writer.flush()
}

fn read_frame(reader: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 5];
    reader.read_exact(&mut head)?;
    let len = u32::from_le_bytes(head[..4].try_into().expect("four bytes")) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::other("daemon frame is too large"));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok((head[4], payload))
}

fn put_u16(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn get_u16(buf: &[u8], at: &mut usize) -> io::Result<u16> {
    let end = at
        .checked_add(2)
        .ok_or_else(|| io::Error::other("short attach frame"))?;
    let bytes = buf
        .get(*at..end)
        .ok_or_else(|| io::Error::other("short attach frame"))?;
    *at = end;
    Ok(u16::from_le_bytes(bytes.try_into().expect("two bytes")))
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

struct Subscriber {
    token: u64,
    last_seq: u64,
    tx: mpsc::SyncSender<OutputMsg>,
    /// Used only when the shell exits with a full output queue: shutting the
    /// socket down unblocks a writer that can never deliver the queued data.
    shutdown: Arc<UnixStream>,
}

enum OutputMsg {
    Data(Arc<Vec<u8>>),
    Exit(Option<u32>),
}

enum SessionInput {
    Data(Vec<u8>),
}

struct SessionState {
    history: VecDeque<Arc<Vec<u8>>>,
    history_len: usize,
    truncated: bool,
    seq: u64,
    subscribers: Vec<Subscriber>,
    next_token: u64,
    dead: bool,
    exit: Option<u32>,
    detached_at: Option<Instant>,
}

struct Session {
    /// Input and resize requests. A separate thread owns the pty's write side:
    /// a shell that stops reading must not also block the control connection,
    /// or the UI could never close it.
    input: Mutex<Option<mpsc::SyncSender<SessionInput>>>,
    /// Resize has its own thread: a paste being written must not delay a
    /// SIGWINCH, and a full input queue must not drop the new size.
    resize: Mutex<Option<mpsc::Sender<(u16, u16)>>>,
    input_bytes: Arc<AtomicUsize>,
    pid: AtomicI32,
    stop: AtomicBool,
    state: Mutex<SessionState>,
}

impl Session {
    fn spawn(id: &str, shell: &str, cols: u16, rows: u16) -> io::Result<Arc<Self>> {
        let RawPty {
            master,
            writer,
            pid,
        } = spawn_raw(shell, cols, rows).map_err(io::Error::other)?;
        let resize_writer = match writer.try_clone() {
            Ok(file) => file,
            Err(error) => {
                unsafe {
                    libc::kill(pid, libc::SIGHUP);
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, std::ptr::null_mut(), 0);
                }
                return Err(error);
            }
        };
        let (input, input_rx) = mpsc::sync_channel(64);
        let (resize, resize_rx) = mpsc::channel();
        let input_bytes = Arc::new(AtomicUsize::new(0));
        let thread_bytes = input_bytes.clone();
        let short_id = &id[..id.len().min(7)];
        let input_thread = std::thread::Builder::new()
            .name(format!("d-in-{short_id}"))
            .spawn(move || input_loop(writer, input_rx, thread_bytes));
        let resize_thread = std::thread::Builder::new()
            .name(format!("d-win-{short_id}"))
            .spawn(move || resize_loop(resize_writer, resize_rx));
        if let Err(error) = input_thread.and(resize_thread) {
            // The child exists but nobody owns its pty; kill and reap it
            // before reporting the thread failure. Positive pid: the child may
            // not have reached `setsid` yet.
            unsafe {
                libc::kill(pid, libc::SIGHUP);
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            return Err(error);
        }
        let session = Arc::new(Self {
            input: Mutex::new(Some(input)),
            resize: Mutex::new(Some(resize)),
            input_bytes,
            pid: AtomicI32::new(pid),
            stop: AtomicBool::new(false),
            state: Mutex::new(SessionState {
                history: VecDeque::new(),
                history_len: 0,
                truncated: false,
                seq: 0,
                subscribers: Vec::new(),
                next_token: 1,
                dead: false,
                exit: None,
                // A session that is created but never attached (a failed
                // socket clone between creation and subscribe) must still be
                // reapable.
                detached_at: Some(Instant::now()),
            }),
        });
        let thread_session = session.clone();
        let reader = std::thread::Builder::new()
            .name(format!("mytermd-{short_id}"))
            .spawn(move || read_loop(master, thread_session));
        if let Err(error) = reader {
            let pid = session.pid.swap(0, Ordering::SeqCst);
            if pid > 0 {
                unsafe {
                    libc::kill(pid, libc::SIGHUP);
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, std::ptr::null_mut(), 0);
                }
            }
            return Err(error);
        }
        Ok(session)
    }

    fn is_dead(&self) -> bool {
        self.state.lock().unwrap().dead
    }

    /// Give a reattaching client the normal detach grace again. It is called
    /// as soon as the id is known, before the subscriber is registered.
    fn touch_detached(&self) {
        let mut state = self.state.lock().unwrap();
        if !state.dead {
            state.detached_at = Some(Instant::now());
        }
    }

    fn subscribe(
        &self,
        shutdown: Arc<UnixStream>,
    ) -> (u64, Vec<u8>, bool, mpsc::Receiver<OutputMsg>) {
        let mut state = self.state.lock().unwrap();
        let (tx, rx) = mpsc::sync_channel(OUTPUT_QUEUE);
        let token = state.next_token;
        state.next_token = state.next_token.wrapping_add(1);
        let replay = state
            .history
            .iter()
            .flat_map(|chunk| chunk.iter().copied())
            .collect::<Vec<u8>>();
        let truncated = state.truncated;
        if state.dead {
            // The shell ended before this client arrived. Send the exit after
            // the replay so the new view can say what happened. Keep the
            // existing detached timestamp: this is not a live session and the
            // reaper must still be able to remove it.
            let _ = tx.try_send(OutputMsg::Exit(state.exit));
        } else {
            let last_seq = state.seq;
            state.detached_at = None;
            state.subscribers.push(Subscriber {
                token,
                last_seq,
                tx,
                shutdown,
            });
        }
        (token, replay, truncated, rx)
    }

    fn unsubscribe(&self, token: u64) {
        let mut state = self.state.lock().unwrap();
        state.subscribers.retain(|sub| sub.token != token);
        if state.subscribers.is_empty() {
            state.detached_at = Some(Instant::now());
        }
    }

    /// Drop one subscriber and report whether nobody else is attached.
    fn detach_and_is_unused(&self, token: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        state.subscribers.retain(|sub| sub.token != token);
        if state.subscribers.is_empty() {
            state.detached_at = Some(Instant::now());
            true
        } else {
            false
        }
    }

    fn resize(&self, rows: u16, cols: u16) {
        if self.pid.load(Ordering::SeqCst) == 0 {
            return;
        }
        let Some(resize) = self.resize.lock().unwrap().clone() else {
            return;
        };
        if resize.send((rows, cols)).is_err() {
            log::debug!("session resize channel is closed");
        }
    }

    fn write_input(&self, bytes: &[u8]) {
        if bytes.is_empty() || self.pid.load(Ordering::SeqCst) == 0 {
            return;
        }
        let pending = self.input_bytes.fetch_add(bytes.len(), Ordering::SeqCst);
        if pending.saturating_add(bytes.len()) > MAX_INPUT_BYTES {
            self.input_bytes.fetch_sub(bytes.len(), Ordering::SeqCst);
            log::warn!("session input budget is full; dropping input");
            return;
        }
        let Some(input) = self.input.lock().unwrap().clone() else {
            self.input_bytes.fetch_sub(bytes.len(), Ordering::SeqCst);
            return;
        };
        if input.try_send(SessionInput::Data(bytes.to_vec())).is_err() {
            self.input_bytes.fetch_sub(bytes.len(), Ordering::SeqCst);
            log::warn!("session input queue is full; dropping input");
        }
    }

    fn broadcast(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let chunk = Arc::new(bytes.to_vec());
        let mut state = self.state.lock().unwrap();
        state.seq = state.seq.wrapping_add(1);
        let seq = state.seq;
        state.history.push_back(chunk.clone());
        state.history_len += chunk.len();
        while state.history_len > MAX_HISTORY {
            if let Some(old) = state.history.pop_front() {
                state.history_len -= old.len();
                state.truncated = true;
            }
        }
        // Mark the sequence as delivered under the state lock, then send
        // outside it. A full subscriber queue blocks this reader thread and
        // therefore the pty: that is backpressure, not a reason to detach a
        // live view. The client handler can still process CLOSE because it is
        // a different thread.
        let mut targets = Vec::with_capacity(state.subscribers.len());
        for sub in &mut state.subscribers {
            if seq > sub.last_seq {
                sub.last_seq = seq;
                targets.push((sub.token, sub.tx.clone()));
            }
        }
        drop(state);
        for (token, tx) in targets {
            if tx.send(OutputMsg::Data(chunk.clone())).is_err() {
                let mut state = self.state.lock().unwrap();
                state.subscribers.retain(|sub| sub.token != token);
                if state.subscribers.is_empty() {
                    state.detached_at = Some(Instant::now());
                }
            }
        }
    }

    fn mark_exited(&self, exit: Option<u32>) {
        // Dropping the senders ends the input and resize threads after the
        // shell is gone, instead of retaining them while the view stays open.
        self.input.lock().unwrap().take();
        self.resize.lock().unwrap().take();
        let mut state = self.state.lock().unwrap();
        if state.dead {
            return;
        }
        state.dead = true;
        state.exit = exit;
        state.detached_at = Some(Instant::now());
        for sub in state.subscribers.drain(..) {
            if sub.tx.try_send(OutputMsg::Exit(exit)).is_err() {
                // The queue is full; the writer would never reach the Exit
                // frame, so unblock it and let the client see EOF.
                let _ = sub.shutdown.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    fn idle_for(&self) -> Option<(bool, Duration)> {
        let state = self.state.lock().unwrap();
        if !state.subscribers.is_empty() {
            return None;
        }
        state.detached_at.map(|at| (state.dead, at.elapsed()))
    }

    fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let pid = self.pid.swap(0, Ordering::SeqCst);
        if pid > 0 {
            // SAFETY: the pid came from our own fork, and the child called
            // `setsid`, so `-pid` is its process group.
            unsafe {
                // Before the child reaches `setsid`, `-pid` is not a process
                // group yet. Fall back to the child itself.
                if libc::kill(-pid, libc::SIGHUP) != 0 {
                    libc::kill(pid, libc::SIGHUP);
                }
                if libc::kill(-pid, libc::SIGKILL) != 0 {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
            // The reader thread may already have read `pid` as zero and
            // skipped its reap. Wait here so a killed child is never left as a
            // zombie; whichever thread reaches waitpid first owns the reap.
            // Do not panic in `Drop` if the thread cannot be created.
            let _ = std::thread::Builder::new()
                .name("mytermd-reap".into())
                .spawn(move || {
                    let mut status = 0;
                    // SAFETY: `pid` is our child until this waitpid succeeds.
                    unsafe {
                        libc::waitpid(pid, &mut status, 0);
                    }
                });
        }
        self.mark_exited(None);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

fn read_loop(mut reader: std::fs::File, session: Arc<Session>) {
    let fd = reader.as_raw_fd();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if session.stop.load(Ordering::SeqCst) {
            break;
        }
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd; the timeout keeps a stop request responsive.
        let ready = unsafe { libc::poll(&mut descriptor, 1, 200) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            continue;
        }
        if descriptor.revents & libc::POLLNVAL != 0 {
            break;
        }
        if descriptor.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
            continue;
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => session.broadcast(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                log::debug!("session pty read ended: {err}");
                break;
            }
        }
    }

    let pid = session.pid.load(Ordering::SeqCst);
    let reaped = if pid > 0 {
        reap(pid, Duration::from_millis(200))
    } else {
        None
    };
    if let Some(exit) = reaped {
        session.pid.store(0, Ordering::SeqCst);
        session.mark_exited(exit);
    } else {
        session.mark_exited(None);
        if pid > 0 {
            // The pty ended but the child has not been reaped yet. Wait
            // without holding the session state, so a close or a restart
            // cannot block.
            let session = session.clone();
            std::thread::spawn(move || {
                let mut status = 0;
                // SAFETY: `pid` is our child until this waitpid succeeds.
                if unsafe { libc::waitpid(pid, &mut status, 0) } == pid {
                    session.pid.store(0, Ordering::SeqCst);
                }
            });
        }
    }
}

/// `Some(code)` once the child is reaped; the inner `None` means it was killed
/// by a signal rather than exiting normally. The outer `None` means it is still
/// running.
fn input_loop(
    mut writer: std::fs::File,
    rx: mpsc::Receiver<SessionInput>,
    pending: Arc<AtomicUsize>,
) {
    for SessionInput::Data(bytes) in rx {
        let result = writer.write_all(&bytes).and_then(|()| writer.flush());
        pending.fetch_sub(bytes.len(), Ordering::SeqCst);
        if result.is_err() {
            break;
        }
    }
}

fn resize_loop(writer: std::fs::File, rx: mpsc::Receiver<(u16, u16)>) {
    for (rows, cols) in rx {
        let size = libc::winsize {
            ws_row: rows.max(2),
            ws_col: cols.max(2),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the descriptor is owned by `writer` and the kernel only
        // reads the struct.
        unsafe {
            libc::ioctl(writer.as_raw_fd(), libc::TIOCSWINSZ, &size);
        }
    }
}

fn reap(pid: libc::pid_t, wait: Duration) -> Option<Option<u32>> {
    let until = Instant::now() + wait;
    loop {
        let mut status = 0;
        // SAFETY: a plain out-parameter; the child is ours.
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if rc == pid {
            return Some(if libc::WIFEXITED(status) {
                Some(libc::WEXITSTATUS(status) as u32)
            } else {
                None
            });
        }
        if rc < 0 || Instant::now() >= until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------------------------------------------------------------------------
// Daemon
// ---------------------------------------------------------------------------

struct Shared {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    clients: Arc<AtomicUsize>,
    /// Clients that have connected and are reading their Attach frame. The
    /// reaper must not remove a detached session while one is about to use it.
    pending: Arc<AtomicUsize>,
    /// The same attaches, keyed by session id. A close request for one id
    /// must not be vetoed by an attach to a different session.
    pending_ids: Arc<Mutex<HashMap<String, usize>>>,
}

pub fn serve_at(path: &Path, stop: Arc<AtomicBool>, idle_exit: Option<Duration>) -> io::Result<()> {
    let listener = bind(path)?;
    listener.set_nonblocking(true)?;
    let shared = Arc::new(Shared {
        sessions: Mutex::new(HashMap::new()),
        clients: Arc::new(AtomicUsize::new(0)),
        pending: Arc::new(AtomicUsize::new(0)),
        pending_ids: Arc::new(Mutex::new(HashMap::new())),
    });
    let mut idle_since = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                idle_since = Instant::now();
                if shared.clients.fetch_add(1, Ordering::SeqCst) >= MAX_CLIENTS {
                    shared.clients.fetch_sub(1, Ordering::SeqCst);
                    log::warn!("daemon refused a connection: too many clients");
                    continue;
                }
                let shared = shared.clone();
                std::thread::Builder::new()
                    .name("mytermd-client".into())
                    .spawn(move || handle_client(stream, shared))?;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                reap_sessions(&shared.sessions, &shared.pending);
                let empty = shared.sessions.lock().unwrap().is_empty();
                if empty && shared.clients.load(Ordering::SeqCst) == 0 {
                    if idle_exit.is_some_and(|limit| idle_since.elapsed() >= limit) {
                        break;
                    }
                } else {
                    idle_since = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                log::warn!("daemon accept failed: {err}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    for (_, session) in shared.sessions.lock().unwrap().drain() {
        session.close();
    }
    let _ = std::fs::remove_file(path);
    Ok(())
}

fn bind_once(path: &Path) -> io::Result<UnixListener> {
    // `bind` creates the socket with `0777 & ~umask`; a permissive window
    // before the explicit chmod would let another user connect. Use a private
    // umask for the creation itself.
    // SAFETY: umask has no preconditions; the previous value is restored
    // immediately after bind returns.
    let old = unsafe { libc::umask(0o177) };
    let result = UnixListener::bind(path);
    unsafe {
        libc::umask(old);
    }
    result
}

fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        // Do not change the config directory's mode; the socket itself is
        // 0600 and peer credentials are checked on accept.
        std::fs::create_dir_all(parent)?;
    }
    for attempt in 0..3 {
        match bind_once(path) {
            Ok(listener) => {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
                return Ok(listener);
            }
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                // A live daemon owns this name. A stale socket file after a
                // crash does not answer, so it is safe to remove and retry.
                if let Ok(stream) = UnixStream::connect(path) {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        if same_user(&stream) {
                            "another session daemon is already running"
                        } else {
                            "the session daemon socket is owned by another user"
                        },
                    ));
                }
                // A stale socket is ours to remove. A regular file with that
                // name, or another user's socket, is not.
                if let Ok(metadata) = std::fs::symlink_metadata(path) {
                    // SAFETY: geteuid has no preconditions.
                    if !metadata.file_type().is_socket()
                        || metadata.uid() != unsafe { libc::geteuid() }
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            "refusing to replace another user's socket or a non-socket path",
                        ));
                    }
                }
                let _ = std::fs::remove_file(path);
            }
            Err(err) if attempt == 2 => return Err(err),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    Err(io::Error::other("could not bind the session daemon socket"))
}

fn reap_sessions(sessions: &Mutex<HashMap<String, Arc<Session>>>, pending: &AtomicUsize) {
    let mut map = sessions.lock().unwrap();
    if pending.load(Ordering::SeqCst) != 0 {
        return;
    }
    let mut remove = Vec::new();
    for (id, session) in map.iter() {
        if let Some((dead, idle)) = session.idle_for() {
            if idle >= if dead { DEAD_GRACE } else { DETACH_GRACE } {
                remove.push(id.clone());
            }
        }
    }
    if pending.load(Ordering::SeqCst) != 0 {
        return;
    }
    for id in remove {
        if let Some(session) = map.remove(&id) {
            session.close();
        }
    }
}

/// Close a session that a stale attach worker created for a pane that no
/// longer exists, unless another view has taken it over.
///
/// `pending` covers a client between `get_or_create` and `subscribe`; the
/// subscriber list covers one that already attached. A client that arrives
/// after the map removal creates a fresh session instead of inheriting this
/// one, so closing the shell here cannot strand it.
fn discard_session(shared: &Shared, id: &str, session: &Arc<Session>, token: u64) {
    if pending_for(shared, id) != 0 {
        session.unsubscribe(token);
        return;
    }
    let mut map = shared.sessions.lock().unwrap();
    if pending_for(shared, id) != 0 {
        drop(map);
        session.unsubscribe(token);
        return;
    }
    if !session.detach_and_is_unused(token) {
        return;
    }
    if map
        .get(id)
        .is_some_and(|current| Arc::ptr_eq(current, session))
    {
        map.remove(id);
        drop(map);
        session.close();
    }
}

fn handle_client(stream: UnixStream, shared: Arc<Shared>) {
    let _client = ClientGuard(shared.clients.clone());
    if !same_user(&stream) {
        log::warn!("daemon refused a client from another user");
        return;
    }
    if let Err(err) = handle_client_inner(stream, &shared) {
        log::debug!("daemon client ended: {err}");
    }
}

struct ClientGuard(Arc<AtomicUsize>);

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Covers the gap between accepting a client and registering its subscriber.
/// The total pauses the reaper; the per-id count also stops a `CLOSE_UNUSED`
/// for that id from racing a client that is about to attach to it.
struct PendingGuard {
    total: Arc<AtomicUsize>,
    ids: Arc<Mutex<HashMap<String, usize>>>,
    id: Option<String>,
}

impl PendingGuard {
    fn new(shared: &Shared) -> Self {
        shared.pending.fetch_add(1, Ordering::SeqCst);
        Self {
            total: shared.pending.clone(),
            ids: shared.pending_ids.clone(),
            id: None,
        }
    }

    fn set_id(&mut self, id: &str) {
        *self.ids.lock().unwrap().entry(id.to_string()).or_default() += 1;
        self.id = Some(id.to_string());
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.total.fetch_sub(1, Ordering::SeqCst);
        if let Some(id) = &self.id {
            let mut ids = self.ids.lock().unwrap();
            if let Some(count) = ids.get_mut(id) {
                *count -= 1;
                if *count == 0 {
                    ids.remove(id);
                }
            }
        }
    }
}

fn pending_for(shared: &Shared, id: &str) -> usize {
    shared
        .pending_ids
        .lock()
        .unwrap()
        .get(id)
        .copied()
        .unwrap_or(0)
}

/// Removes a subscriber on every return path, including a failed replay write.
/// Without it an early error left a dead sender in the session and the reaper
/// could never treat the session as detached.
struct Subscription<'a> {
    session: &'a Session,
    token: u64,
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        self.session.unsubscribe(self.token);
    }
}

fn handle_client_inner(stream: UnixStream, shared: &Shared) -> io::Result<()> {
    let mut pending = PendingGuard::new(shared);
    stream.set_read_timeout(Some(ATTACH_TIMEOUT))?;
    let mut reader = stream.try_clone()?;
    let (kind, payload) = read_frame(&mut reader)?;
    if kind != CLIENT_ATTACH {
        return Err(io::Error::other("expected an attach frame"));
    }
    let attach = decode_attach(&payload)?;
    pending.set_id(&attach.id);
    stream.set_read_timeout(None)?;

    let (session, created) = match get_or_create(
        &shared.sessions,
        &attach.id,
        &attach.shell,
        attach.cols,
        attach.rows,
    ) {
        Ok(value) => value,
        Err(err) => {
            let mut writer = stream.try_clone()?;
            let message = format!("{err}");
            let _ = write_frame(&mut writer, SERVER_ERROR, message.as_bytes());
            return Ok(());
        }
    };
    session.resize(attach.rows, attach.cols);

    let shutdown = Arc::new(stream.try_clone()?);
    let (token, replay, truncated, rx) = session.subscribe(shutdown);
    drop(pending);
    let _subscription = Subscription {
        session: &session,
        token,
    };
    let mut writer = stream.try_clone()?;
    let mut flags = 0u8;
    if truncated {
        flags |= REPLAY_TRUNCATED;
    }
    if created {
        flags |= REPLAY_CREATED;
    }
    let mut frame = Vec::with_capacity(replay.len() + 1);
    frame.push(flags);
    frame.extend_from_slice(&replay);
    write_frame(&mut writer, SERVER_REPLAY, &frame)?;

    let writer_stream = stream.try_clone()?;
    let writer = std::thread::Builder::new()
        .name("mytermd-output".into())
        .spawn(move || write_output(writer_stream, rx))?;

    let mut reader = stream.try_clone()?;
    loop {
        match read_frame(&mut reader) {
            Ok((CLIENT_INPUT, payload)) => session.write_input(&payload),
            Ok((CLIENT_RESIZE, payload)) if payload.len() == 4 => {
                let rows = u16::from_le_bytes(payload[..2].try_into().expect("two bytes"));
                let cols = u16::from_le_bytes(payload[2..].try_into().expect("two bytes"));
                session.resize(rows, cols);
            }
            Ok((CLIENT_CLOSE, _)) => {
                session.close();
                break;
            }
            Ok((CLIENT_CLOSE_UNUSED, _)) => {
                discard_session(shared, &attach.id, &session, token);
                break;
            }
            Ok((CLIENT_DETACH, _)) | Ok((CLIENT_ATTACH, _)) => break,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                log::debug!("daemon client read ended: {err}");
                break;
            }
        }
    }
    // Drop the subscriber before joining: the writer thread exits when its
    // channel disconnects, and the guard would otherwise keep it alive.
    drop(_subscription);
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = writer.join();
    Ok(())
}

fn write_output(mut stream: UnixStream, rx: mpsc::Receiver<OutputMsg>) -> io::Result<()> {
    for message in rx {
        match message {
            OutputMsg::Data(bytes) => {
                if let Err(err) = write_frame(&mut stream, SERVER_OUTPUT, &bytes) {
                    log::debug!("daemon output write failed: {err}");
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return Err(err);
                }
            }
            OutputMsg::Exit(exit) => {
                let code = exit.map_or(-1, |code| code as i32);
                let result = write_frame(&mut stream, SERVER_EXIT, &code.to_le_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Write);
                return result;
            }
        }
    }
    Ok(())
}

fn get_or_create(
    sessions: &Mutex<HashMap<String, Arc<Session>>>,
    id: &str,
    shell: &str,
    cols: u16,
    rows: u16,
) -> io::Result<(Arc<Session>, bool)> {
    let mut map = sessions.lock().unwrap();
    if let Some(session) = map.get(id) {
        if !session.is_dead() {
            session.touch_detached();
            return Ok((session.clone(), false));
        }
        map.remove(id);
    }
    if map.len() >= MAX_SESSIONS {
        return Err(io::Error::other("too many local sessions"));
    }
    let session = Session::spawn(id, shell, cols, rows)?;
    session.touch_detached();
    map.insert(id.to_string(), session.clone());
    Ok((session, true))
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    // `UnixStream::peer_cred` is still unstable; the socket option it wraps is
    // not. `SO_PEERCRED` is filled in by the kernel, never by the peer.
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the descriptor is valid, and the kernel writes at most `len`
    // bytes into `credentials`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut credentials as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    (rc == 0).then_some(credentials.uid)
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: the descriptor is valid and both out-pointers are writable.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    (rc == 0).then_some(uid)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
fn peer_uid(_stream: &UnixStream) -> Option<u32> {
    // No portable peer-credential API. Refusing the daemon is safer than
    // trusting every local user that can reach the socket.
    None
}

fn same_user(stream: &UnixStream) -> bool {
    peer_uid(stream) == Some(unsafe { libc::geteuid() })
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Tell the daemon to end a session this attach created but could not hand to
/// a view. `CLOSE_UNUSED` is safe even if a newer view attached in the
/// meantime: the server leaves that view's shell alone.
fn abandon_created_session(stream: &mut UnixStream, created: bool) {
    if !created {
        return;
    }
    if write_frame(stream, CLIENT_CLOSE_UNUSED, &[]).is_ok() {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
}

/// One view's connection to a daemon-owned session.
pub struct DaemonHandle {
    tx: mpsc::Sender<(u8, Vec<u8>)>,
    /// Bytes accepted by `send` but not yet written to the socket.
    pending: Arc<AtomicUsize>,
    created: bool,
    closed: AtomicBool,
    /// Set once the input writer has flushed its last frame and exited, so a
    /// normal window close can wait briefly for CLOSE instead of racing exit.
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl DaemonHandle {
    /// Attach to `id`, creating it with `shell` if it does not exist.
    ///
    /// `cols`/`rows` are the new view's size; an existing session is resized
    /// before its history is replayed.
    pub fn attach(id: &str, shell: &str, cols: u16, rows: u16, sink: TermSink) -> io::Result<Self> {
        ensure_running()?;
        Self::attach_at(&socket_path(), id, shell, cols, rows, sink)
    }

    /// Attach to a daemon already listening on `path`.
    pub fn attach_at(
        path: &Path,
        id: &str,
        shell: &str,
        cols: u16,
        rows: u16,
        sink: TermSink,
    ) -> io::Result<Self> {
        let mut stream = UnixStream::connect(path)?;
        if !same_user(&stream) {
            return Err(io::Error::other(
                "the session daemon socket is owned by another user",
            ));
        }
        stream.set_read_timeout(Some(ATTACH_TIMEOUT))?;
        let payload = encode_attach(id, shell, cols, rows)?;
        write_frame(&mut stream, CLIENT_ATTACH, &payload)?;
        let (kind, payload) = read_frame(&mut stream)?;
        match kind {
            SERVER_REPLAY => {}
            SERVER_ERROR => {
                return Err(io::Error::other(
                    String::from_utf8_lossy(&payload).into_owned(),
                ));
            }
            other => {
                return Err(io::Error::other(format!("unexpected daemon reply {other}")));
            }
        }
        let Some(&flags) = payload.first() else {
            return Err(io::Error::other("empty daemon replay"));
        };
        let truncated = flags & REPLAY_TRUNCATED != 0;
        let created = flags & REPLAY_CREATED != 0;
        // A 4 MiB replay is not one frame's work. The first chunk resets the
        // screen; the rest follow as ordinary output until the UI has caught
        // up, so a reattach cannot stall one frame behind the whole history.
        const REPLAY_CHUNK: usize = 32 * 1024;
        let mut replay = payload[1..].to_vec();
        let first = replay.len().min(REPLAY_CHUNK);
        let rest = replay.split_off(first);
        stream.set_read_timeout(None)?;
        // A daemon that stops reading input must not let the view queue
        // keystrokes without end. The connection is dropped and the pane says
        // the shell closed; reconnecting attaches a fresh view.
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        if !sink.blocking_send(TermEvent::Replay {
            data: replay,
            truncated,
        }) {
            // The pane was restarted or closed before the replay landed.
            // A session this attach created has no owner; CLOSE_UNUSED ends
            // it without touching one a newer view already attached to.
            abandon_created_session(&mut stream, created);
            return Err(io::Error::other("the view is gone"));
        }
        for chunk in rest.chunks(REPLAY_CHUNK) {
            if !sink.blocking_send(TermEvent::ReplayData(chunk.to_vec())) {
                abandon_created_session(&mut stream, created);
                return Err(io::Error::other("the view is gone"));
            }
        }

        let (tx, rx) = mpsc::channel::<(u8, Vec<u8>)>();
        let pending = Arc::new(AtomicUsize::new(0));
        let thread_pending = pending.clone();
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let thread_done = done.clone();
        let mut write_stream = stream.try_clone()?;
        std::thread::Builder::new()
            .name("mytermd-input".into())
            .spawn(move || {
                for (kind, payload) in rx {
                    let closing = kind == CLIENT_CLOSE
                        || kind == CLIENT_CLOSE_UNUSED
                        || kind == CLIENT_DETACH;
                    let charged = if kind == CLIENT_INPUT {
                        payload.len()
                    } else {
                        0
                    };
                    let result = write_frame(&mut write_stream, kind, &payload);
                    thread_pending.fetch_sub(charged, Ordering::SeqCst);
                    if let Err(err) = result {
                        log::debug!("daemon input write failed: {err}");
                        // Wake the reader blocked on the same socket.
                        let _ = write_stream.shutdown(std::net::Shutdown::Both);
                        break;
                    }
                    if closing {
                        // The frame is flushed; the server has what it needs.
                        // Shutting down here also wakes this view's reader.
                        let _ = write_stream.shutdown(std::net::Shutdown::Both);
                        break;
                    }
                }
                *thread_done.0.lock().unwrap() = true;
                thread_done.1.notify_all();
            })?;

        let mut read_stream = stream.try_clone()?;
        let read_sink = sink;
        std::thread::Builder::new()
            .name("mytermd-output".into())
            .spawn(move || {
                let mut closed = false;
                loop {
                    match read_frame(&mut read_stream) {
                        Ok((SERVER_OUTPUT, payload)) => {
                            if !read_sink.blocking_send(TermEvent::Data(payload)) {
                                break;
                            }
                        }
                        Ok((SERVER_EXIT, payload)) if payload.len() == 4 => {
                            let code = i32::from_le_bytes(
                                payload.as_slice().try_into().expect("four bytes"),
                            );
                            let exit = (code >= 0).then_some(code as u32);
                            let _ = read_sink.blocking_send(TermEvent::Closed { exit });
                            closed = true;
                            break;
                        }
                        Ok((SERVER_ERROR, payload)) => {
                            log::warn!("session daemon: {}", String::from_utf8_lossy(&payload));
                            break;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            log::debug!("daemon output read ended: {err}");
                            break;
                        }
                    }
                }
                if !closed {
                    let _ = read_sink.blocking_send(TermEvent::Closed { exit: None });
                }
            })?;
        Ok(Self {
            tx,
            pending,
            created,
            closed: AtomicBool::new(false),
            done,
        })
    }

    /// Whether attach created a new shell, so a startup script should run.
    pub fn created(&self) -> bool {
        self.created
    }

    pub fn send(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let len = bytes.len();
        if len > MAX_FRAME {
            log::warn!("terminal input is too large for the daemon; dropping it");
            return;
        }
        let pending = self.pending.fetch_add(len, Ordering::SeqCst);
        if pending.saturating_add(len) > MAX_CLIENT_INPUT {
            self.pending.fetch_sub(len, Ordering::SeqCst);
            log::warn!("terminal input backlog is full; dropping input");
            return;
        }
        if self.tx.send((CLIENT_INPUT, bytes)).is_err() {
            self.pending.fetch_sub(len, Ordering::SeqCst);
        }
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        let mut payload = Vec::with_capacity(4);
        put_u16(&mut payload, rows);
        put_u16(&mut payload, cols);
        let _ = self.tx.send((CLIENT_RESIZE, payload));
    }

    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send((CLIENT_CLOSE, Vec::new()));
        }
    }

    /// Close and wait briefly for the frame to be written. Used on the normal
    /// window-close path, where exiting before the writer thread runs would
    /// make the daemon treat the session as detached and keep the shell.
    pub fn close_and_wait(&self, timeout: Duration) {
        self.close();
        let (lock, ready) = &*self.done;
        let finished = lock.lock().unwrap();
        if !*finished {
            let _ = ready.wait_timeout(finished, timeout);
        }
    }

    /// Close the session this handle created unless another view attached to
    /// it while the pane was going away. An attach that already reused the
    /// session is left running.
    pub fn discard(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send((CLIENT_CLOSE_UNUSED, Vec::new()));
        }
    }

    /// Leave the shell running for the next view. Used by reattach tests and by
    /// a future "keep this tab after closing the window" action.
    pub fn detach(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send((CLIENT_DETACH, Vec::new()));
        }
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        self.close();
    }
}

fn encode_attach(id: &str, shell: &str, cols: u16, rows: u16) -> io::Result<Vec<u8>> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::other("invalid session id"));
    }
    if shell.len() > 4096 {
        return Err(io::Error::other("shell command is too long"));
    }
    let mut payload = Vec::with_capacity(id.len() + shell.len() + 8);
    put_u16(&mut payload, id.len() as u16);
    payload.extend_from_slice(id.as_bytes());
    put_u16(&mut payload, shell.len() as u16);
    payload.extend_from_slice(shell.as_bytes());
    put_u16(&mut payload, cols);
    put_u16(&mut payload, rows);
    Ok(payload)
}

struct Attach {
    id: String,
    shell: String,
    cols: u16,
    rows: u16,
}

fn decode_attach(payload: &[u8]) -> io::Result<Attach> {
    let mut at = 0usize;
    let id_len = usize::from(get_u16(payload, &mut at)?);
    let id = payload
        .get(at..at + id_len)
        .ok_or_else(|| io::Error::other("short session id"))?;
    at += id_len;
    let id = String::from_utf8(id.to_vec()).map_err(|_| io::Error::other("invalid session id"))?;
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::other("invalid session id"));
    }
    let shell_len = usize::from(get_u16(payload, &mut at)?);
    let shell = payload
        .get(at..at + shell_len)
        .ok_or_else(|| io::Error::other("short shell command"))?;
    at += shell_len;
    let shell =
        String::from_utf8(shell.to_vec()).map_err(|_| io::Error::other("invalid shell command"))?;
    if shell.len() > 4096 {
        return Err(io::Error::other("shell command is too long"));
    }
    let cols = get_u16(payload, &mut at)?;
    let rows = get_u16(payload, &mut at)?;
    Ok(Attach {
        id,
        shell,
        cols,
        rows,
    })
}

// ---------------------------------------------------------------------------
// Startup
// ---------------------------------------------------------------------------

pub fn socket_path() -> PathBuf {
    let dir = crate::config::store_dir();
    let candidate = dir.join(SOCKET_NAME);
    // Unix socket paths are limited to about 108 bytes. A deep home directory
    // falls back to the per-user runtime directory, never a predictable name
    // in /tmp: another user could listen there and impersonate the daemon.
    if candidate.as_os_str().len() < 100 {
        return candidate;
    }
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        let dir = PathBuf::from(runtime).join("myterm");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        // Two long settings paths must not share one daemon just because they
        // both fell back to the runtime directory.
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        crate::config::store_dir().hash(&mut hasher);
        let candidate = dir.join(format!("mytermd-{:016x}.sock", hasher.finish()));
        if candidate.as_os_str().len() < 100 {
            return candidate;
        }
    }
    // Callers see the too-long path and fall back to a direct pty.
    candidate
}

/// Start the daemon process if it is not already listening.
pub fn ensure_running() -> io::Result<()> {
    static ENSURE: Mutex<()> = Mutex::new(());
    let _guard = ENSURE.lock().unwrap_or_else(|err| err.into_inner());
    let path = socket_path();
    if path.as_os_str().len() >= 100 {
        // No short, private socket path is available. A predictable /tmp
        // fallback would let another user impersonate the daemon, so use the
        // direct pty instead.
        return Err(io::Error::other(
            "the session daemon socket path is too long",
        ));
    }
    if let Ok(stream) = UnixStream::connect(&path) {
        if same_user(&stream) {
            return Ok(());
        }
        return Err(io::Error::other(
            "the session daemon socket is owned by another user",
        ));
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        if !metadata.file_type().is_socket() {
            return Err(io::Error::other(
                "the session daemon path exists and is not a socket",
            ));
        }
    }
    let exe = std::env::current_exe()?;
    let mut command = std::process::Command::new(exe);
    command
        .arg("--mytermd")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // The daemon must not be in the UI's process group: a terminal hangup or
    // a group signal aimed at the window must not take the shells with it.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    // The UI outlives this daemon. Wait for it in the background so an idle
    // daemon exit does not leave a zombie in the UI process.
    let _ = std::thread::Builder::new()
        .name("mytermd-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    for _ in 0..100 {
        if UnixStream::connect(&path).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(io::Error::other("the session daemon did not start"))
}

/// Run the daemon until stopped. `--mytermd` calls this.
pub fn run_daemon() -> io::Result<()> {
    let path = socket_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    use std::os::unix::fs::OpenOptionsExt;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        // Do not follow a pre-created symlink to an arbitrary file.
        .custom_flags(libc::O_NOFOLLOW)
        .open(path.with_extension("log"));
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"));
    if let Ok(file) = log {
        let _ = std::fs::set_permissions(
            path.with_extension("log"),
            std::fs::Permissions::from_mode(0o600),
        );
        builder.target(env_logger::Target::Pipe(Box::new(file)));
    }
    let _ = builder.try_init();
    serve_at(
        &path,
        Arc::new(AtomicBool::new(false)),
        Some(DAEMON_IDLE_EXIT),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_round_trips_with_an_empty_and_a_binary_payload() {
        for payload in [Vec::new(), b"\0\xffhello".to_vec()] {
            let mut wire = Vec::new();
            write_frame(&mut wire, SERVER_OUTPUT, &payload).unwrap();
            let (kind, back) = read_frame(&mut wire.as_slice()).unwrap();
            assert_eq!(kind, SERVER_OUTPUT);
            assert_eq!(back, payload);
        }
    }

    #[test]
    fn an_eight_mib_paste_fits_in_one_frame() {
        let data = vec![b'x'; 8 * 1024 * 1024 + 12];
        assert!(data.len() <= MAX_FRAME);
        let mut wire = Vec::new();
        write_frame(&mut wire, CLIENT_INPUT, &data).unwrap();
        let (kind, back) = read_frame(&mut wire.as_slice()).unwrap();
        assert_eq!(kind, CLIENT_INPUT);
        assert_eq!(back.len(), data.len());
    }

    #[test]
    fn a_long_config_path_uses_the_private_runtime_dir() {
        let _guard = crate::TEST_ENV
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let old_home = std::env::var_os("MYTERM_HOME");
        let old_runtime = std::env::var_os("XDG_RUNTIME_DIR");
        let runtime = tempfile::tempdir().unwrap();
        let long_home = format!("/tmp/{}/home", "x".repeat(120));
        unsafe {
            std::env::set_var("MYTERM_HOME", &long_home);
            std::env::set_var("XDG_RUNTIME_DIR", runtime.path());
        }
        let path = socket_path();
        assert!(
            path.starts_with(runtime.path()),
            "a long config path must not fall back to a predictable /tmp name: {}",
            path.display()
        );
        assert!(path.as_os_str().len() < 100);
        unsafe {
            match old_home {
                Some(value) => std::env::set_var("MYTERM_HOME", value),
                None => std::env::remove_var("MYTERM_HOME"),
            }
            match old_runtime {
                Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
        }
    }

    #[test]
    fn attach_payloads_survive_a_round_trip_and_reject_bad_ids() {
        let encoded = encode_attach("abc-123_x", "/bin/sh -l", 132, 43).unwrap();
        let attach = decode_attach(&encoded).unwrap();
        assert_eq!(attach.id, "abc-123_x");
        assert_eq!(attach.shell, "/bin/sh -l");
        assert_eq!((attach.cols, attach.rows), (132, 43));
        assert!(encode_attach("bad id", "/bin/sh", 80, 24).is_err());
        assert!(encode_attach("", "/bin/sh", 80, 24).is_err());
    }
}
