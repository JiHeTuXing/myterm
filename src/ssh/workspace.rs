//! Opt-in reverse workspace API, reachable through an authenticated SSH forward.
//! File operations are rooted; executed programs run with the client's OS rights.

use std::collections::{BTreeMap, HashMap, VecDeque};
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, File as LocalFile, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;

use crate::config::WorkspaceConfig;

use russh::server::{self, ChannelOpenHandle, Msg as ServerMsg};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Data, File as SftpFile, FileAttributes, Handle, Name, Status, StatusCode,
};

const MAX_BODY: usize = 16 * 1024 * 1024;
const MAX_LOG: usize = 1024 * 1024;

/// The mode bits a remote peer may set on a file in the shared workspace.
///
/// A workspace is reachable from the server side, so every attribute in an
/// SFTP request is attacker-controlled input that lands on this machine. The
/// setuid (04000), setgid (02000) and sticky (01000) bits are therefore
/// stripped: without this a server could `chmod 4755` a file it just wrote and
/// every local user who runs it would execute with myterm's owner rights.
/// 0o777 keeps the whole rwx contract an sshfs client legitimately needs. The
/// SFTP client side uses the same mask in `sftp.rs`; only the mode bits shown
/// in a listing keep their privileged bits.
const REMOTE_SETTABLE_MODE: u32 = 0o777;

/// Mask a peer-supplied mode down to the bits a workspace may set.
fn remote_mode(mode: u32) -> u32 {
    mode & REMOTE_SETTABLE_MODE
}
/// A directory listing is collected before the first READDIR reply. Keep one
/// authenticated client from turning a huge directory into unbounded server
/// memory; the client's browser caps at 10,000 visible entries anyway.
const MAX_DIR_ENTRIES: usize = 25_000;

/// Runtime credentials. Intentionally not Debug/Serialize or persisted.
#[derive(Clone)]
pub struct WorkspaceInfo {
    pub url: String,
    pub token: String,
    pub root: String,
    pub writable: bool,
    pub allow_exec: bool,
    pub mounts: Vec<WorkspaceMount>,
}

#[derive(Clone)]
pub struct WorkspaceMount {
    pub id: String,
    pub local_path: String,
    pub remote_path: String,
    /// Whether the client directory is currently mounted on the server.
    /// HTTP workspaces (when `mount` is disabled) are considered mounted.
    pub mounted: bool,
    /// A per-directory setup error.  A failed sshfs mount does not tear down
    /// the SSH connection; callers can surface this to the user instead.
    pub error: Option<String>,
}

/// A temporary SSH/SFTP endpoint bound to loopback on the client. The server
/// reaches it through one SSH remote-forward channel per configured mapping.
pub(crate) struct SftpService {
    pub port: u16,
    /// One-shot password for the loopback mount. The port alone used to be
    /// the whole authorisation, so any local process could read the shared
    /// tree.
    pub token: String,
    stop: watch::Sender<bool>,
}

impl Drop for SftpService {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

pub(crate) async fn start_sftp_service(root: PathBuf, writable: bool) -> Result<SftpService> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let key = russh::keys::PrivateKey::random(
        &mut russh::keys::key::safe_rng(),
        russh::keys::Algorithm::Ed25519,
    )
    .map_err(|err| anyhow!("generating temporary SFTP host key: {err}"))?;
    let config = Arc::new(server::Config {
        keys: vec![key],
        auth_rejection_time: Duration::ZERO,
        auth_rejection_time_initial: Some(Duration::ZERO),
        ..Default::default()
    });
    let token = uuid::Uuid::new_v4().to_string();
    // Pin the authorized directory once. Each SFTP subsystem must use this
    // descriptor, not reopen the path after a rename.
    #[cfg(target_os = "linux")]
    let root_fd: Option<OwnedFd> = LocalFile::open(&root).ok().map(Into::into);
    let limit = Arc::new(tokio::sync::Semaphore::new(16));
    let (stop, mut stopped) = watch::channel(false);
    let session_token = token.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stopped.changed() => break,
                accepted = listener.accept() => {
                    let Ok((socket, _)) = accepted else { break };
                    let Ok(permit) = limit.clone().try_acquire_owned() else {
                        // A local process that opens sockets in a loop must
                        // not turn into unbounded tasks and file handles.
                        continue;
                    };
                    let config = config.clone();
                    let root = root.clone();
                    let token = session_token.clone();
                    #[cfg(target_os = "linux")]
                    let root_fd = match &root_fd {
                        Some(fd) => match fd.try_clone() {
                            Ok(fd) => Some(fd),
                            Err(err) => {
                                log::warn!("cannot pin the workspace root: {err}");
                                continue;
                            }
                        },
                        None => None,
                    };
                    tokio::spawn(async move {
                        let _permit = permit;
                        #[cfg(target_os = "linux")]
                        let session = SftpSession::new_with_root(root, writable, token, root_fd);
                        #[cfg(not(target_os = "linux"))]
                        let session = SftpSession::new(root, writable, token);
                        if let Ok(session) = server::run_stream(config, socket, session).await {
                            let _ = session.await;
                        }
                    });
                }
            }
        }
    });
    Ok(SftpService { port, token, stop })
}

/// Start one sshfs mount on the Linux server. The SSH connection on the
/// server goes to a loopback port that is forwarded back to this client.
///
/// The mount token arrives on the exec channel's stdin and is read into a
/// shell variable before sshfs sees it. It is therefore absent from both the
/// server shell's argv and sshfs's argv.
pub(crate) fn mount_command(remote_port: u32, remote_path: &str) -> String {
    let path = crate::util::shell_quote(remote_path);
    let log = format!("/tmp/myterm-sshfs-{remote_port}.log");
    let log = crate::util::shell_quote(&log);
    format!(
        "command -v sshfs >/dev/null 2>&1 || {{ echo 'myterm: sshfs is not installed on the server' >&2; exit 127; }}; command -v mountpoint >/dev/null 2>&1 || {{ echo 'myterm: mountpoint is not installed on the server' >&2; exit 127; }}; mkdir -p {path} || exit 1; IFS= read -r myterm_token || exit 1; printf '%s\\n' \"$myterm_token\" | nohup sshfs -f -o password_stdin -o PreferredAuthentications=password -o PubkeyAuthentication=no -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -p {remote_port} workspace-mount@127.0.0.1:/ {path} >{log} 2>&1 & pid=$!; for i in $(seq 1 100); do mountpoint -q {path} && {{ echo MYTERM_MOUNT_OK; exit 0; }}; kill -0 $pid 2>/dev/null || {{ cat {log}; exit 1; }}; sleep 0.1; done; cat {log}; kill $pid 2>/dev/null; exit 1",
        path = path,
        log = log,
        remote_port = remote_port,
    )
}

pub(crate) fn unmount_command(remote_path: &str) -> String {
    let path = crate::util::shell_quote(remote_path);
    format!(
        "if command -v fusermount3 >/dev/null 2>&1; then fusermount3 -u {path}; elif command -v fusermount >/dev/null 2>&1; then fusermount -u {path}; else umount {path}; fi",
        path = path
    )
}

struct SftpSession {
    root: PathBuf,
    writable: bool,
    token: String,
    channels: Arc<tokio::sync::Mutex<HashMap<ChannelId, Channel<ServerMsg>>>>,
    #[cfg(target_os = "linux")]
    root_fd: Option<OwnedFd>,
}

impl SftpSession {
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    fn new(root: PathBuf, writable: bool, token: String) -> Self {
        Self::new_with_root(root, writable, token, None)
    }

    #[cfg(target_os = "linux")]
    fn new_with_root(
        root: PathBuf,
        writable: bool,
        token: String,
        root_fd: Option<OwnedFd>,
    ) -> Self {
        Self {
            root,
            writable,
            token,
            channels: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            root_fd,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn new_with_root(root: PathBuf, writable: bool, token: String, _root_fd: Option<()>) -> Self {
        Self::new(root, writable, token)
    }
}

impl server::Handler for SftpSession {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<server::Auth, Self::Error> {
        Ok(server::Auth::Reject {
            proceed_with_methods: Some(russh::MethodSet::from(&[russh::MethodKind::Password][..])),
            partial_success: false,
        })
    }

    async fn auth_password(
        &mut self,
        _user: &str,
        password: &str,
    ) -> Result<server::Auth, Self::Error> {
        use subtle::ConstantTimeEq;
        if bool::from(self.token.as_bytes().ct_eq(password.as_bytes())) {
            Ok(server::Auth::Accept)
        } else {
            Ok(server::Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<ServerMsg>,
        reply: ChannelOpenHandle,
        _session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.channels.lock().await.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel)?;
            return Ok(());
        }
        let Some(channel) = self.channels.lock().await.remove(&channel) else {
            return Ok(());
        };
        session.channel_success(channel.id())?;
        #[cfg(target_os = "linux")]
        let local = LocalSftp::new_with_root(
            self.root.clone(),
            self.writable,
            self.root_fd.as_ref().and_then(|fd| fd.try_clone().ok()),
        );
        #[cfg(not(target_os = "linux"))]
        let local = LocalSftp::new(self.root.clone(), self.writable);
        russh_sftp::server::run(channel.into_stream(), local).await;
        Ok(())
    }
}

struct LocalSftp {
    root: PathBuf,
    /// `root` after following symlinks once. Every request is resolved and
    /// checked against this, so a link inside the shared tree cannot point the
    /// server at `~/.ssh`.
    root_canonical: PathBuf,
    writable: bool,
    next: u64,
    files: HashMap<String, LocalFile>,
    dirs: HashMap<String, VecDeque<SftpFile>>,
    /// A handle to the shared root. Linux operations resolve every component
    /// through `openat2(RESOLVE_BENEATH)` and then use `*at` calls, so a
    /// directory swapped after a check cannot move the operation outside it.
    #[cfg(target_os = "linux")]
    root_fd: Option<OwnedFd>,
    /// Whether this kernel accepts `openat2`. Probed once: a container that
    /// blocks the syscall falls back to the older path checks instead of
    /// failing every workspace operation.
    #[cfg(target_os = "linux")]
    use_beneath: bool,
    /// Set when the capability probe failed for a reason other than ENOSYS.
    /// The old resolver must not silently turn a resource or permission
    /// failure into a weaker path check.
    #[cfg(target_os = "linux")]
    beneath_failure: Option<StatusCode>,
}

impl LocalSftp {
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    fn new(root: PathBuf, writable: bool) -> Self {
        #[cfg(target_os = "linux")]
        return Self::new_with_root(root, writable, None);
        #[cfg(not(target_os = "linux"))]
        {
            let root_canonical = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
            Self {
                root,
                root_canonical,
                writable,
                next: 1,
                files: HashMap::new(),
                dirs: HashMap::new(),
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn new_with_root(root: PathBuf, writable: bool, provided_fd: Option<OwnedFd>) -> Self {
        let root_canonical = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let (root_fd, root_error): (Option<OwnedFd>, Option<StatusCode>) = match provided_fd {
            Some(fd) => (Some(fd), None),
            None => match LocalFile::open(&root) {
                Ok(file) => (Some(file.into()), None),
                Err(err) => (None, Some(io_status(&err))),
            },
        };
        #[cfg(target_os = "linux")]
        let (use_beneath, beneath_failure) = match root_fd.as_ref() {
            Some(fd) => {
                let mut how: libc::open_how = unsafe { std::mem::zeroed() };
                how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
                how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS;
                // SAFETY: the descriptor and `open_how` live for the call.
                let raw = unsafe {
                    libc::syscall(
                        libc::SYS_openat2,
                        fd.as_raw_fd(),
                        c".".as_ptr(),
                        &how,
                        std::mem::size_of::<libc::open_how>(),
                    )
                };
                if raw >= 0 {
                    // The probe only needs to know whether the call works;
                    // close the descriptor it returned.
                    drop(unsafe { OwnedFd::from_raw_fd(raw as i32) });
                    (true, None)
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::ENOSYS) {
                        (false, None)
                    } else {
                        (false, Some(io_status(&err)))
                    }
                }
            }
            None => (false, root_error),
        };
        Self {
            root,
            root_canonical,
            writable,
            next: 1,
            files: HashMap::new(),
            dirs: HashMap::new(),
            #[cfg(target_os = "linux")]
            root_fd,
            #[cfg(target_os = "linux")]
            use_beneath,
            #[cfg(target_os = "linux")]
            beneath_failure,
        }
    }
    fn handle(&mut self) -> String {
        let value = format!("h{}", self.next);
        self.next += 1;
        value
    }

    /// Map an OS failure onto the SFTP status the client can act on.
    /// Collapsing everything to NoSuchFile made an unreadable path look like
    /// a missing one, and a recursive upload could overwrite the wrong thing.
    fn status(err: &std::io::Error) -> StatusCode {
        io_status(err)
    }

    /// Collect one directory into a handle, with the same ceiling on every
    /// platform. The SendPage machinery releases 64 at a time, but the whole
    /// listing is held before the first reply.
    fn collect_dir(path: PathBuf) -> Result<VecDeque<SftpFile>, StatusCode> {
        let mut entries = VecDeque::new();
        for entry in fs::read_dir(path).map_err(|err| Self::status(&err))? {
            let entry = entry.map_err(|err| Self::status(&err))?;
            if entries.len() >= MAX_DIR_ENTRIES {
                return Err(StatusCode::Failure);
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.push_back(SftpFile::new(name, Self::attrs(&entry.path())?));
        }
        Ok(entries)
    }

    /// Root-relative path with `..`, backslashes and drive prefixes rejected.
    #[cfg(target_os = "linux")]
    fn relative(value: &str) -> Result<PathBuf, StatusCode> {
        if value.contains(['\\', ':', '\0']) {
            return Err(StatusCode::NoSuchFile);
        }
        let mut out = PathBuf::new();
        for part in Path::new(value).components() {
            match part {
                Component::Normal(name) => out.push(name),
                Component::RootDir | Component::CurDir => {}
                _ => return Err(StatusCode::PermissionDenied),
            }
        }
        Ok(out)
    }

    #[cfg(target_os = "linux")]
    fn relative_with_trailing(value: &str) -> Result<PathBuf, StatusCode> {
        let mut out = Self::relative(value)?;
        if value != "/" && (value.ends_with('/') || value.ends_with("/.")) {
            out.push(".");
        }
        Ok(out)
    }

    #[cfg(target_os = "linux")]
    fn relative_leaf(value: &str) -> Result<PathBuf, StatusCode> {
        if value == "/" || value.ends_with('/') || value.ends_with("/.") || value == "." {
            return Err(StatusCode::PermissionDenied);
        }
        let path = Self::relative(value)?;
        if path.as_os_str().is_empty() {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(path)
    }

    /// Open a path below the root with `openat2`, which resolves the whole
    /// path relative to the root descriptor and refuses `..` or an absolute
    /// symlink that would leave it. Older kernels return ENOSYS; the caller
    /// falls back to the canonicalize-based path.
    #[cfg(target_os = "linux")]
    fn open_beneath(&self, path: &Path, flags: i32, mode: u32) -> std::io::Result<OwnedFd> {
        let root = self
            .root_fd
            .as_ref()
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOSYS))?;
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        let name = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        // `open_how` is non-exhaustive, so zero it and fill the three fields
        // this API defines.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = (flags | libc::O_CLOEXEC) as u64;
        how.mode = u64::from(mode);
        how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS;
        // SAFETY: the root descriptor, path pointer and `open_how` all live
        // for the duration of the syscall, and the returned descriptor is
        // owned by `OwnedFd` immediately.
        let raw = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                root.as_raw_fd(),
                name.as_ptr(),
                &how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if raw < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(raw as i32) })
        }
    }

    /// The parent directory descriptor and final name for an operation that
    /// must not follow the last component.
    #[cfg(target_os = "linux")]
    fn parent_beneath(&self, path: &Path) -> Result<(OwnedFd, CString), StatusCode> {
        let name = path.file_name().ok_or(StatusCode::PermissionDenied)?;
        if path == Path::new("") || path == Path::new(".") {
            return Err(StatusCode::PermissionDenied);
        }
        let parent = path.parent().unwrap_or_else(|| Path::new(""));
        let fd = self
            .open_beneath(parent, libc::O_PATH | libc::O_DIRECTORY, 0)
            .map_err(|err| Self::status(&err))?;
        let name = CString::new(name.as_bytes()).map_err(|_| StatusCode::NoSuchFile)?;
        Ok((fd, name))
    }

    #[cfg(target_os = "linux")]
    fn proc_path(fd: &OwnedFd, name: Option<&std::ffi::OsStr>) -> PathBuf {
        let mut path = PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
        if let Some(name) = name {
            path.push(name);
        }
        path
    }

    #[cfg(target_os = "linux")]
    fn open_safe(
        &self,
        value: &str,
        flags: russh_sftp::protocol::OpenFlags,
        mode: u32,
    ) -> Result<LocalFile, StatusCode> {
        use russh_sftp::protocol::OpenFlags;
        if !self.use_beneath {
            if let Some(status) = self.beneath_failure {
                return Err(status);
            }
            let path = self.path_follow(value)?;
            let mut options = OpenOptions::from(flags);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(mode);
            }
            return options.open(path).map_err(|err| Self::status(&err));
        }
        let path = Self::relative_with_trailing(value)?;
        let mut raw = 0;
        if flags.contains(OpenFlags::READ) {
            raw |= libc::O_RDONLY;
        }
        if flags.contains(OpenFlags::WRITE) {
            raw |= if flags.contains(OpenFlags::READ) {
                libc::O_RDWR
            } else {
                libc::O_WRONLY
            };
        }
        if flags.contains(OpenFlags::APPEND) {
            if !flags.contains(OpenFlags::WRITE) {
                raw |= if flags.contains(OpenFlags::READ) {
                    libc::O_RDWR
                } else {
                    libc::O_WRONLY
                };
            }
            raw |= libc::O_APPEND;
        }
        if flags.contains(OpenFlags::CREATE) {
            raw |= libc::O_CREAT;
            if flags.contains(OpenFlags::EXCLUDE) {
                raw |= libc::O_EXCL;
            }
        }
        if flags.contains(OpenFlags::TRUNCATE) {
            raw |= libc::O_TRUNC;
        }
        // Linux requires mode == 0 unless the call can create a file. Passing
        // 0666 on an ordinary OPEN made every read or existing-file write fail
        // with EINVAL.
        let mode = if raw & libc::O_CREAT != 0 { mode } else { 0 };
        match self.open_beneath(&path, raw, mode) {
            Ok(fd) => Ok(LocalFile::from(fd)),
            // Kernels before 5.6, or a container that blocks the syscall,
            // keep the older canonicalize-and-check path. It is weaker under
            // concurrent renames, but it is the same behaviour those systems
            // had before; refusing every operation would be a regression.
            Err(err) if err.raw_os_error() == Some(libc::ENOSYS) => {
                let path = self.path_follow(value)?;
                let mut options = OpenOptions::from(flags);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(mode);
                }
                options.open(path).map_err(|err| Self::status(&err))
            }
            Err(err) => Err(Self::status(&err)),
        }
    }

    #[cfg(target_os = "linux")]
    fn stat_safe(&self, value: &str, follow: bool) -> Result<std::fs::Metadata, StatusCode> {
        if !self.use_beneath {
            if let Some(status) = self.beneath_failure {
                return Err(status);
            }
            // Follow must use the fully checked canonical path, not just the
            // parent: `metadata(leaf)` would follow a final symlink outside
            // the shared root.
            let path = if follow {
                self.path_follow(value)?
            } else {
                self.path_leaf_query(value)?
            };
            let metadata = if follow {
                fs::metadata(path)
            } else {
                fs::symlink_metadata(path)
            };
            return metadata.map_err(|err| Self::status(&err));
        }
        let path = Self::relative_with_trailing(value)?;
        if follow || path.as_os_str().is_empty() {
            match self.open_beneath(&path, libc::O_PATH, 0) {
                Ok(fd) => {
                    return LocalFile::from(fd)
                        .metadata()
                        .map_err(|err| Self::status(&err));
                }
                Err(err) if err.raw_os_error() == Some(libc::ENOSYS) => {
                    return fs::metadata(self.path_follow(value)?)
                        .map_err(|err| Self::status(&err));
                }
                Err(err) => return Err(Self::status(&err)),
            }
        }
        match self.parent_beneath(&path) {
            Ok((parent, name)) => {
                let name_os = std::ffi::OsStr::from_bytes(name.as_bytes());
                fs::symlink_metadata(Self::proc_path(&parent, Some(name_os)))
                    .map_err(|err| Self::status(&err))
            }
            Err(_) if path.as_os_str().is_empty() => {
                fs::metadata(&self.root).map_err(|err| Self::status(&err))
            }
            Err(status) => Err(status),
        }
    }

    #[cfg(target_os = "linux")]
    fn set_attrs_safe(&self, value: &str, attrs: &FileAttributes) -> Result<(), StatusCode> {
        if attrs.size.is_none() && attrs.permissions.is_none() {
            return Ok(());
        }
        if !self.use_beneath {
            if let Some(status) = self.beneath_failure {
                return Err(status);
            }
            return apply_attrs(&self.path_follow(value)?, attrs);
        }
        let path = Self::relative_with_trailing(value)?;
        let flags = if attrs.size.is_some() {
            libc::O_WRONLY
        } else {
            libc::O_RDONLY
        };
        let file = match self.open_beneath(&path, flags, 0) {
            Ok(fd) => LocalFile::from(fd),
            Err(err) if err.raw_os_error() == Some(libc::ENOSYS) => {
                return apply_attrs(&self.path_follow(value)?, attrs);
            }
            Err(err) => return Err(Self::status(&err)),
        };
        if let Some(size) = attrs.size {
            file.set_len(size).map_err(|err| Self::status(&err))?;
        }
        #[cfg(unix)]
        if let Some(mode) = attrs.permissions {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(remote_mode(mode)))
                .map_err(|err| Self::status(&err))?;
        }
        Ok(())
    }
    /// Build an unresolved path below the shared root.
    ///
    /// Absolute components and `..` are rejected; `.` and `/` are harmless.
    fn join_unresolved(&self, value: &str) -> Result<PathBuf, StatusCode> {
        if value.contains(['\\', ':', '\0']) {
            return Err(StatusCode::NoSuchFile);
        }
        let mut out = self.root.clone();
        for part in std::path::Path::new(value).components() {
            match part {
                std::path::Component::Normal(name) => out.push(name),
                std::path::Component::RootDir | std::path::Component::CurDir => {}
                _ => return Err(StatusCode::PermissionDenied),
            }
        }
        Ok(out)
    }

    /// Resolve the parent directory and keep the final name unresolved.
    ///
    /// `path()` follows the last component, which is right for opening a file
    /// but wrong for lstat/unlink/rename: removing a symlink must remove the
    /// link, not the file it points at. The parent is still canonicalized and
    /// checked against the shared root, so a link chain cannot escape.
    fn leaf_from_out(&self, out: PathBuf) -> Result<PathBuf, StatusCode> {
        if out == self.root {
            return Err(StatusCode::PermissionDenied);
        }
        let parent = out.parent().unwrap_or(&self.root);
        let name = out.file_name().ok_or(StatusCode::NoSuchFile)?;
        let parent = fs::canonicalize(parent).map_err(|_| StatusCode::NoSuchFile)?;
        if !parent.starts_with(&self.root_canonical) {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(parent.join(name))
    }

    /// The same leaf path, but the shared root itself is a valid query target.
    ///
    /// A trailing slash or `/.` is a directory requirement, so it follows the
    /// final link: `lstat("dir-link/.")` describes the target directory, while
    /// `lstat("dir-link")` still describes the link.
    fn path_leaf_query(&self, value: &str) -> Result<PathBuf, StatusCode> {
        let out = self.join_unresolved(value)?;
        if out == self.root {
            return Ok(self.root.clone());
        }
        if value.ends_with('/') || value.ends_with("/.") {
            let resolved = fs::canonicalize(&out).map_err(|err| Self::status(&err))?;
            if !resolved.starts_with(&self.root_canonical) {
                return Err(StatusCode::PermissionDenied);
            }
            return Ok(resolved);
        }
        self.leaf_from_out(out)
    }

    fn path_leaf(&self, value: &str) -> Result<PathBuf, StatusCode> {
        // A trailing slash or a trailing `.` asks for a directory, not the
        // same-named file. `components()` would erase that distinction and a
        // rename/unlink could act on the wrong entry.
        if value != "/" && (value.ends_with('/') || value.ends_with("/.") || value == ".") {
            return Err(StatusCode::PermissionDenied);
        }
        let out = self.join_unresolved(value)?;
        self.leaf_from_out(out)
    }

    fn path(&self, value: &str) -> Result<PathBuf, StatusCode> {
        let out = self.join_unresolved(value)?;
        // Follow links only to check where they land, then require the result
        // to stay inside the shared root. A missing final component (create)
        // resolves its parent, so the parent chain is checked too.
        let resolved = match fs::canonicalize(&out) {
            Ok(path) => path,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // A dangling symlink also reports NotFound. Canonicalizing its
                // parent would then create the link's target on `open`, which
                // can be outside the root. Reject the link itself.
                if fs::symlink_metadata(&out)
                    .map(|meta| meta.file_type().is_symlink())
                    .unwrap_or(false)
                {
                    return Err(StatusCode::PermissionDenied);
                }
                let parent = out.parent().unwrap_or(&self.root);
                let name = out.file_name().ok_or(StatusCode::NoSuchFile)?;
                fs::canonicalize(parent)
                    .map_err(|_| StatusCode::NoSuchFile)?
                    .join(name)
            }
            Err(_) => return Err(StatusCode::NoSuchFile),
        };
        if !resolved.starts_with(&self.root_canonical) {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(resolved)
    }
    /// Follow a path with the old resolver, preserving a trailing directory
    /// requirement. `canonicalize` drops `/` and `/.`, which made SETSTAT and
    /// OPEN on `file/.` act on the file instead of failing with ENOTDIR.
    fn path_follow(&self, value: &str) -> Result<PathBuf, StatusCode> {
        let path = self.path(value)?;
        if value != "/" && (value.ends_with('/') || value.ends_with("/.")) {
            let is_dir = fs::metadata(&path)
                .map(|meta| meta.is_dir())
                .unwrap_or(false);
            if !is_dir {
                return Err(StatusCode::NoSuchFile);
            }
        }
        Ok(path)
    }

    fn attrs(path: &Path) -> Result<FileAttributes, StatusCode> {
        fs::symlink_metadata(path)
            .map(|meta| FileAttributes::from(&meta))
            .map_err(|err| io_status(&err))
    }
    fn writable(&self) -> Result<(), StatusCode> {
        if self.writable {
            Ok(())
        } else {
            Err(StatusCode::PermissionDenied)
        }
    }
}

fn io_status(err: &std::io::Error) -> StatusCode {
    match err.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => {
            #[cfg(unix)]
            {
                match err.raw_os_error() {
                    Some(libc::ENOTDIR | libc::ELOOP) => StatusCode::NoSuchFile,
                    Some(libc::EXDEV) => StatusCode::PermissionDenied,
                    _ => StatusCode::Failure,
                }
            }
            #[cfg(not(unix))]
            {
                StatusCode::Failure
            }
        }
    }
}

fn apply_attrs(path: &Path, attrs: &FileAttributes) -> Result<(), StatusCode> {
    if let Some(size) = attrs.size {
        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|err| io_status(&err))?;
        file.set_len(size).map_err(|err| io_status(&err))?;
    }
    #[cfg(unix)]
    if let Some(mode) = attrs.permissions {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(remote_mode(mode)))
            .map_err(|err| io_status(&err))?;
    }
    Ok(())
}

impl russh_sftp::server::Handler for LocalSftp {
    type Error = StatusCode;
    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        flags: russh_sftp::protocol::OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        if !self.writable {
            // A read-only mount accepts exactly a plain read. APPEND and
            // TRUNCATE are write side effects even when WRITE is absent.
            if flags.bits() != russh_sftp::protocol::OpenFlags::READ.bits() {
                return Err(StatusCode::PermissionDenied);
            }
        } else if flags.intersects(
            russh_sftp::protocol::OpenFlags::WRITE
                | russh_sftp::protocol::OpenFlags::CREATE
                | russh_sftp::protocol::OpenFlags::TRUNCATE
                | russh_sftp::protocol::OpenFlags::APPEND,
        ) {
            // The workspace is writable, so these are allowed.
        }
        if !flags.intersects(
            russh_sftp::protocol::OpenFlags::READ
                | russh_sftp::protocol::OpenFlags::WRITE
                | russh_sftp::protocol::OpenFlags::APPEND,
        ) {
            return Err(StatusCode::PermissionDenied);
        }
        if flags.intersects(
            russh_sftp::protocol::OpenFlags::CREATE | russh_sftp::protocol::OpenFlags::TRUNCATE,
        ) && !flags.intersects(
            russh_sftp::protocol::OpenFlags::WRITE | russh_sftp::protocol::OpenFlags::APPEND,
        ) {
            return Err(StatusCode::PermissionDenied);
        }
        #[cfg(target_os = "linux")]
        let file: LocalFile = {
            let mode = attrs.permissions.map(remote_mode).unwrap_or(0o666);
            self.open_safe(&filename, flags, mode)?
        };
        #[cfg(not(target_os = "linux"))]
        let file: LocalFile = {
            let path = self.path_follow(&filename)?;
            let mut options = OpenOptions::from(flags);
            #[cfg(unix)]
            if let Some(mode) = attrs.permissions {
                use std::os::unix::fs::OpenOptionsExt;
                // Apply the creation mode in the same open(2), not a later chmod
                // that leaves a wider default-umask window.
                options.mode(remote_mode(mode));
            }
            options.open(path).map_err(|err| Self::status(&err))?
        };
        let handle = self.handle();
        self.files.insert(handle.clone(), file);
        Ok(Handle { id, handle })
    }
    async fn close(&mut self, id: u32, handle: String) -> Result<Status, StatusCode> {
        self.files.remove(&handle);
        self.dirs.remove(&handle);
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, StatusCode> {
        let file = self.files.get_mut(&handle).ok_or(StatusCode::NoSuchFile)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        // The length is supplied by the remote side. A single request for
        // 0xFFFFFFFF must not allocate 4 GiB.
        let len = len.min(64 * 1024) as usize;
        let mut data = vec![0; len];
        let n = file.read(&mut data).map_err(|_| StatusCode::Failure)?;
        data.truncate(n);
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        Ok(Data { id, data })
    }
    async fn fstat(
        &mut self,
        id: u32,
        handle: String,
    ) -> Result<russh_sftp::protocol::Attrs, StatusCode> {
        let file = self.files.get(&handle).ok_or(StatusCode::NoSuchFile)?;
        let meta = file.metadata().map_err(|_| StatusCode::Failure)?;
        Ok(russh_sftp::protocol::Attrs {
            id,
            attrs: FileAttributes::from(&meta),
        })
    }
    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        self.writable()?;
        let file = self.files.get_mut(&handle).ok_or(StatusCode::NoSuchFile)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        file.write_all(&data).map_err(|_| StatusCode::Failure)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, StatusCode> {
        self.writable()?;
        #[cfg(target_os = "linux")]
        self.set_attrs_safe(&path, &attrs)?;
        #[cfg(not(target_os = "linux"))]
        apply_attrs(&self.path_follow(&path)?, &attrs)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: FileAttributes,
    ) -> Result<Status, StatusCode> {
        self.writable()?;
        let file = self.files.get_mut(&handle).ok_or(StatusCode::NoSuchFile)?;
        if let Some(size) = attrs.size {
            file.set_len(size).map_err(|_| StatusCode::Failure)?;
        }
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, StatusCode> {
        #[cfg(target_os = "linux")]
        let entries = if self.use_beneath {
            // The directory descriptor pins the inode. `/proc/self/fd/N`
            // resolves to that same inode, so a rename of the original path
            // cannot redirect the listing after the check.
            let relative = Self::relative(&path)?;
            let fd = self
                .open_beneath(&relative, libc::O_RDONLY | libc::O_DIRECTORY, 0)
                .map_err(|err| Self::status(&err))?;
            Self::collect_dir(Self::proc_path(&fd, None))?
        } else {
            if let Some(status) = self.beneath_failure {
                return Err(status);
            }
            Self::collect_dir(self.path_follow(&path)?)?
        };
        #[cfg(not(target_os = "linux"))]
        let entries = Self::collect_dir(self.path_follow(&path)?)?;
        let handle = self.handle();
        self.dirs.insert(handle.clone(), entries);
        Ok(Handle { id, handle })
    }
    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, StatusCode> {
        let entries = self.dirs.get_mut(&handle).ok_or(StatusCode::NoSuchFile)?;
        if entries.is_empty() {
            return Err(StatusCode::Eof);
        }
        let mut files = Vec::new();
        for _ in 0..64 {
            if let Some(file) = entries.pop_front() {
                files.push(file);
            } else {
                break;
            }
        }
        Ok(Name { id, files })
    }
    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, StatusCode> {
        #[cfg(target_os = "linux")]
        if let Some(status) = self.beneath_failure {
            return Err(status);
        }
        let _ = self.path(&path)?;
        Ok(Name {
            id,
            files: vec![SftpFile::dummy("/")],
        })
    }
    async fn stat(
        &mut self,
        id: u32,
        path: String,
    ) -> Result<russh_sftp::protocol::Attrs, StatusCode> {
        #[cfg(target_os = "linux")]
        let attrs = FileAttributes::from(&self.stat_safe(&path, true)?);
        #[cfg(not(target_os = "linux"))]
        let attrs = Self::attrs(&self.path_follow(&path)?)?;
        Ok(russh_sftp::protocol::Attrs { id, attrs })
    }
    async fn lstat(
        &mut self,
        id: u32,
        path: String,
    ) -> Result<russh_sftp::protocol::Attrs, StatusCode> {
        let trailing = path.ends_with('/') || path.ends_with("/.");
        #[cfg(target_os = "linux")]
        let attrs = {
            // A trailing slash or `/.` requires a directory and follows the
            // final link, as POSIX lstat does. Without it the final component
            // itself is described, so deleting a symlink still names the link.
            let metadata = self.stat_safe(&path, trailing)?;
            if trailing && !metadata.is_dir() {
                return Err(StatusCode::NoSuchFile);
            }
            FileAttributes::from(&metadata)
        };
        #[cfg(not(target_os = "linux"))]
        let attrs = {
            let leaf = self.path_leaf_query(&path)?;
            let attrs = Self::attrs(&leaf)?;
            if trailing && leaf != self.root && !attrs.is_dir() {
                // POSIX lstat("file/") is ENOTDIR, not the attributes of `file`.
                return Err(StatusCode::NoSuchFile);
            }
            attrs
        };
        Ok(russh_sftp::protocol::Attrs { id, attrs })
    }
    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _attrs: FileAttributes,
    ) -> Result<Status, StatusCode> {
        self.writable()?;
        #[cfg(target_os = "linux")]
        if self.use_beneath {
            let relative = Self::relative(&path)?;
            if relative.as_os_str().is_empty() || path.ends_with("/.") || path == "." {
                return Err(StatusCode::PermissionDenied);
            }
            let (parent, name) = self.parent_beneath(&relative)?;
            // SAFETY: both descriptors and the name live for the call.
            if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o777) } < 0 {
                return Err(Self::status(&std::io::Error::last_os_error()));
            }
        } else {
            if let Some(status) = self.beneath_failure {
                return Err(status);
            }
            if path == "." || path.ends_with("/.") {
                return Err(StatusCode::PermissionDenied);
            }
            fs::create_dir(self.path(&path)?).map_err(|err| Self::status(&err))?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            if path == "." || path.ends_with("/.") {
                return Err(StatusCode::PermissionDenied);
            }
            fs::create_dir(self.path(&path)?).map_err(|err| Self::status(&err))?;
        }
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
    async fn remove(&mut self, id: u32, path: String) -> Result<Status, StatusCode> {
        self.writable()?;
        #[cfg(target_os = "linux")]
        if self.use_beneath {
            let relative = Self::relative_leaf(&path)?;
            let (parent, name) = self.parent_beneath(&relative)?;
            // SAFETY: the descriptor and name live for the call.
            if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } < 0 {
                return Err(Self::status(&std::io::Error::last_os_error()));
            }
        } else {
            if let Some(status) = self.beneath_failure {
                return Err(status);
            }
            fs::remove_file(self.path_leaf(&path)?).map_err(|err| Self::status(&err))?;
        }
        #[cfg(not(target_os = "linux"))]
        fs::remove_file(self.path_leaf(&path)?).map_err(|err| Self::status(&err))?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, StatusCode> {
        self.writable()?;
        #[cfg(target_os = "linux")]
        if self.use_beneath {
            let relative = Self::relative_leaf(&path)?;
            let (parent, name) = self.parent_beneath(&relative)?;
            // SAFETY: the descriptor and name live for the call.
            if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } < 0
            {
                return Err(Self::status(&std::io::Error::last_os_error()));
            }
        } else {
            if let Some(status) = self.beneath_failure {
                return Err(status);
            }
            fs::remove_dir(self.path_leaf(&path)?).map_err(|err| Self::status(&err))?;
        }
        #[cfg(not(target_os = "linux"))]
        fs::remove_dir(self.path_leaf(&path)?).map_err(|err| Self::status(&err))?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
    async fn rename(&mut self, id: u32, old: String, new: String) -> Result<Status, StatusCode> {
        self.writable()?;
        #[cfg(target_os = "linux")]
        if self.use_beneath {
            let old = Self::relative_leaf(&old)?;
            let new = Self::relative_leaf(&new)?;
            let (old_parent, old_name) = self.parent_beneath(&old)?;
            let (new_parent, new_name) = self.parent_beneath(&new)?;
            // SAFETY: every descriptor and name lives for the call.
            if unsafe {
                libc::renameat(
                    old_parent.as_raw_fd(),
                    old_name.as_ptr(),
                    new_parent.as_raw_fd(),
                    new_name.as_ptr(),
                )
            } < 0
            {
                return Err(Self::status(&std::io::Error::last_os_error()));
            }
        } else {
            if let Some(status) = self.beneath_failure {
                return Err(status);
            }
            fs::rename(self.path_leaf(&old)?, self.path_leaf(&new)?)
                .map_err(|err| Self::status(&err))?;
        }
        #[cfg(not(target_os = "linux"))]
        fs::rename(self.path_leaf(&old)?, self.path_leaf(&new)?)
            .map_err(|err| Self::status(&err))?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
}

impl WorkspaceInfo {
    /// Paste into a POSIX shell on the server to define the shell helper.
    ///
    /// The token is written to a 0600 file and handed to curl through
    /// `--config`, never exported and never passed as an argument. Both of
    /// those published it: `export` put it in the environment of every child
    /// process, and `--header` put it in curl's argv, which `/proc/<pid>/cmdline`
    /// exposes to every other user on the server. `shell_quote` stops a quote
    /// from becoming shell syntax; it does nothing about either of those.
    ///
    /// It still lands in the server's shell history, because the user pastes
    /// this string there - that part is inherent to a copy-and-paste setup.
    pub fn setup_command(&self) -> String {
        let url = crate::util::shell_quote(&self.url);
        let token = crate::util::shell_quote(&self.token);
        format!(
            "export MYTERM_WORKSPACE_URL={url}; export MYTERM_WORKSPACE_TOKEN_FILE; MYTERM_WORKSPACE_TOKEN_FILE=$(mktemp \"${{TMPDIR:-/tmp}}/myterm-workspace-token.XXXXXXXX\") && printf 'header = \"Authorization: Bearer %s\"\\n' {token} > \"$MYTERM_WORKSPACE_TOKEN_FILE\" && export MYTERM_WORKSPACE_HELPER; MYTERM_WORKSPACE_HELPER=$(mktemp \"${{TMPDIR:-/tmp}}/myterm-workspace.XXXXXXXX\") && curl --noproxy '*' --connect-timeout 10 --max-time 35 --fail --silent --show-error --config \"$MYTERM_WORKSPACE_TOKEN_FILE\" \"$MYTERM_WORKSPACE_URL/client.sh\" -o \"$MYTERM_WORKSPACE_HELPER\" && myterm_workspace() {{ sh \"$MYTERM_WORKSPACE_HELPER\" \"$@\"; }}",
            url = url,
            token = token
        )
    }
}

pub(crate) struct WorkspaceService {
    pub port: u16,
    pub info: WorkspaceInfo,
    stop: watch::Sender<bool>,
}

impl Drop for WorkspaceService {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

struct State {
    mounts: Vec<MountState>,
    token: String,
    writable: bool,
    allow_exec: bool,
    jobs: Mutex<BTreeMap<u64, Job>>,
    stop: watch::Receiver<bool>,
}

struct MountState {
    id: String,
    root: PathBuf,
    remote_path: String,
}

struct Job {
    snapshot: Arc<Mutex<JobSnapshot>>,
    cancel: watch::Sender<bool>,
}

#[derive(Default, Serialize)]
struct JobSnapshot {
    id: u64,
    status: String,
    exit_code: Option<i32>,
    #[serde(skip)]
    stdout: VecDeque<u8>,
    #[serde(skip)]
    stderr: VecDeque<u8>,
    #[serde(skip)]
    stdout_bytes: u64,
    #[serde(skip)]
    stderr_bytes: u64,
    stdout_truncated: bool,
    stderr_truncated: bool,
}

impl WorkspaceService {
    pub async fn start(config: &WorkspaceConfig) -> Result<Self> {
        let mappings = config.effective_mappings();
        if mappings.is_empty() {
            bail!("choose at least one local workspace directory");
        }
        let mut mounts = Vec::with_capacity(mappings.len());
        let mut info_mounts = Vec::with_capacity(mappings.len());
        let mut remote_paths = std::collections::HashSet::new();
        for (index, mapping) in mappings.iter().enumerate() {
            let root = tokio::fs::canonicalize(&mapping.local_path)
                .await
                .with_context(|| {
                    format!("opening local workspace directory {}", mapping.local_path)
                })?;
            if !root.is_dir() {
                bail!("workspace path must be a directory: {}", mapping.local_path);
            }
            let remote_path = validate_remote_path(&mapping.remote_path)?;
            if !remote_paths.insert(remote_path.clone()) {
                bail!("duplicate workspace mount path: {remote_path}");
            }
            let id = format!("m{}", index + 1);
            mounts.push(MountState {
                id: id.clone(),
                root: root.clone(),
                remote_path: remote_path.clone(),
            });
            info_mounts.push(WorkspaceMount {
                id,
                local_path: root.to_string_lossy().into_owned(),
                remote_path,
                mounted: !config.mount,
                error: None,
            });
        }
        let mut random = [0u8; 32];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| anyhow!("generating workspace credentials"))?;
        let token = URL_SAFE_NO_PAD.encode(random);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let (stop, stopped) = watch::channel(false);
        let state = Arc::new(State {
            mounts,
            token: token.clone(),
            writable: config.writable,
            allow_exec: config.allow_exec,
            jobs: Mutex::new(BTreeMap::new()),
            stop: stopped.clone(),
        });
        tokio::spawn(async move {
            let mut stopped = stopped;
            let permits = Arc::new(Semaphore::new(16));
            let mut requests = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => break,
                    Some(_) = requests.join_next(), if !requests.is_empty() => {},
                    accepted = listener.accept() => {
                        let Ok((socket, _)) = accepted else { break };
                        let Ok(permit) = permits.clone().try_acquire_owned() else { continue };
                        let state = state.clone();
                        requests.spawn(async move {
                            let _permit = permit;
                            let _ = tokio::time::timeout(Duration::from_secs(30), serve(socket, state)).await;
                        });
                    }
                }
            }
            // Drop closes all requests; every job also observes `stopped`.
        });
        Ok(Self {
            port,
            info: WorkspaceInfo {
                url: String::new(), // filled after sshd allocates its listener
                token,
                root: info_mounts[0].local_path.clone(),
                writable: config.writable,
                allow_exec: config.allow_exec,
                mounts: info_mounts,
            },
            stop,
        })
    }
}

struct Request {
    method: String,
    route: String,
    path: String,
    body: Vec<u8>,
}

// Deliberately one request per connection: bounded HTTP/1.1 without chunked bodies.
async fn request(socket: &mut TcpStream, token: &str) -> Result<Request> {
    let mut bytes = Vec::new();
    let header_end = loop {
        if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            if index > 8192 {
                bail!("headers too large")
            }
            break index + 4;
        }
        if bytes.len() > 8192 {
            bail!("headers too large")
        }
        let mut chunk = [0; 4096];
        let count = socket.read(&mut chunk).await?;
        if count == 0 {
            bail!("incomplete request")
        }
        bytes.extend_from_slice(&chunk[..count]);
    };
    let headers = std::str::from_utf8(&bytes[..header_end])?;
    let mut lines = headers.split("\r\n");
    let first: Vec<_> = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    if first.len() != 3 || !matches!(first[2], "HTTP/1.1" | "HTTP/1.0") {
        bail!("invalid HTTP request");
    }
    let (method, target) = (first[0].to_string(), first[1].to_string());
    let mut authorized = false;
    let mut length = None;
    for line in lines.filter(|l| !l.is_empty()) {
        let (key, value) = line.split_once(':').context("invalid header")?;
        let value = value.trim();
        if key.eq_ignore_ascii_case("authorization") {
            authorized = value == format!("Bearer {token}");
        }
        if key.eq_ignore_ascii_case("transfer-encoding") {
            bail!("chunked requests are unsupported")
        }
        if key.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                bail!("duplicate content length")
            }
            length = Some(value.parse::<usize>()?);
        }
    }
    if !authorized {
        bail!("unauthorized")
    }
    let length = length.unwrap_or(0);
    if length > MAX_BODY {
        bail!("request exceeds 16 MiB")
    }
    let mut body = bytes[header_end..].to_vec();
    body.truncate(length);
    let received = body.len();
    body.resize(length, 0);
    socket.read_exact(&mut body[received..]).await?;
    let (route, query) = target.split_once('?').unwrap_or((&target, ""));
    let path = query
        .split('&')
        .find_map(|p| p.strip_prefix("path="))
        .unwrap_or("");
    let path = path.replace('+', " ");
    let path = percent_encoding::percent_decode_str(&path)
        .decode_utf8()?
        .into_owned();
    Ok(Request {
        method,
        route: route.into(),
        path,
        body,
    })
}

async fn serve(mut socket: TcpStream, state: Arc<State>) -> Result<()> {
    let response = match request(&mut socket, &state.token).await {
        Ok(request) => dispatch(request, &state).await,
        Err(err) => Err(err),
    };
    let (status, content_type, body) = match response {
        Ok(body) => ("200 OK", "application/octet-stream", body),
        Err(err) => {
            let status = if err.to_string() == "unauthorized" {
                "401 Unauthorized"
            } else {
                "400 Bad Request"
            };
            (
                status,
                "application/json",
                serde_json::to_vec(&json!({"error": err.to_string()}))?,
            )
        }
    };
    socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n", body.len()).as_bytes()).await?;
    socket.write_all(&body).await?;
    socket.shutdown().await?;
    Ok(())
}

fn json_bytes(value: Value) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&value)?)
}

async fn dispatch(request: Request, state: &Arc<State>) -> Result<Vec<u8>> {
    let Request {
        method,
        route,
        path,
        body,
    } = request;
    match (method.as_str(), route.as_str()) {
        ("GET", "/client.py") => {
            Ok(include_bytes!("../../integrations/workspace/workspace-client.py").to_vec())
        }
        ("GET", "/client.sh") => {
            // Git may check the file out with CRLF on Windows. POSIX shells
            // must receive LF regardless of the client's platform.
            Ok(
                include_str!("../../integrations/workspace/workspace-client.sh")
                    .replace("\r\n", "\n")
                    .into_bytes(),
            )
        }
        ("GET", "/info") => json_bytes(json!({
            "root": state.mounts.first().map(|mount| &mount.root), "os": std::env::consts::OS,
            "mounts": state.mounts.iter().map(|mount| json!({"id": mount.id, "path": mount.remote_path, "local": mount.root})).collect::<Vec<_>>(),
            "writable": state.writable, "allow_exec": state.allow_exec,
        })),
        ("GET", "/list") => {
            let path = resolve_request_path(state, &path, false).await?;
            let mut dir = tokio::fs::read_dir(path).await?;
            let mut entries = Vec::new();
            while let Some(entry) = dir.next_entry().await? {
                if entries.len() >= 10000 {
                    bail!("directory exceeds 10000 entries")
                }
                let meta = entry.metadata().await?;
                entries.push(json!({"name": entry.file_name().to_string_lossy(),
                    "directory": meta.is_dir(), "symlink": meta.is_symlink(), "size": meta.len()}));
            }
            json_bytes(json!({"entries": entries}))
        }
        ("GET", "/file") => {
            let path = resolve_request_path(state, &path, false).await?;
            let file = tokio::fs::File::open(path).await?;
            let mut bytes = Vec::new();
            file.take(MAX_BODY as u64 + 1)
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() > MAX_BODY {
                bail!("file exceeds 16 MiB")
            }
            Ok(bytes)
        }
        ("PUT", "/file") => {
            if !state.writable {
                bail!("workspace file writes are disabled")
            }
            let path = resolve_request_path(state, &path, true).await?;
            if path == state.mounts[0].root {
                bail!("cannot replace the workspace root")
            }
            // Replace atomically, so an interrupted upload cannot leave half a
            // source file, or overwrite another path through an existing hard link.
            tokio::task::spawn_blocking(move || -> Result<()> {
                use std::io::Write;
                let mut temp =
                    tempfile::NamedTempFile::new_in(path.parent().context("missing parent")?)?;
                temp.write_all(&body)?;
                if let Ok(meta) = std::fs::metadata(&path) {
                    temp.as_file().set_permissions(meta.permissions())?;
                }
                temp.persist(&path)?;
                Ok(())
            })
            .await??;
            json_bytes(json!({"ok": true}))
        }
        ("POST", "/mkdir") => {
            if !state.writable {
                bail!("workspace file writes are disabled")
            }
            let path = resolve_request_path(state, &path, true).await?;
            tokio::fs::create_dir(path).await?;
            json_bytes(json!({"ok": true}))
        }
        ("POST", "/run") => {
            let spec: RunSpec = serde_json::from_slice(&body)?;
            let id = submit_job(state, spec).await?;
            json_bytes(json!({"id": id}))
        }
        ("POST", "/shell/run") => {
            let mut spec = shell_run_spec(&body)?;
            if spec.cwd.is_empty() {
                spec.cwd = state.mounts[0].remote_path.clone();
            }
            let id = submit_job(state, spec).await?;
            Ok(format!("{id}\n").into_bytes())
        }
        ("GET", route) if route.starts_with("/shell/jobs/") => {
            let (id, field) = route[12..].split_once('/').context("missing job field")?;
            let id: u64 = id.parse()?;
            let jobs = state.jobs.lock().unwrap();
            let job = jobs.get(&id).context("job not found")?;
            let snapshot = job.snapshot.lock().unwrap();
            match field {
                "status" => Ok(format!(
                    "{}\n{}\n",
                    snapshot.status,
                    snapshot
                        .exit_code
                        .map(|code| code.to_string())
                        .unwrap_or_default()
                )
                .into_bytes()),
                "stdout" | "stderr" => {
                    let offset = if path.is_empty() {
                        0
                    } else {
                        path.parse::<u64>()?
                    };
                    let (log, total) = if field == "stdout" {
                        (&snapshot.stdout, snapshot.stdout_bytes)
                    } else {
                        (&snapshot.stderr, snapshot.stderr_bytes)
                    };
                    if offset > total {
                        bail!("log offset exceeds output length")
                    }
                    let first = total - log.len() as u64;
                    let skipped = offset < first;
                    // Two metadata lines precede the raw bytes; the shell
                    // helper reads these without parsing JSON or losing final
                    // newlines in command substitution.
                    let mut response = format!("{total}\n{}\n", u8::from(skipped)).into_bytes();
                    response.extend(log.iter().skip(offset.saturating_sub(first) as usize));
                    Ok(response)
                }
                _ => bail!("unknown job field"),
            }
        }
        ("GET" | "DELETE", route) if route.starts_with("/jobs/") => {
            let id: u64 = route[6..].parse()?;
            let jobs = state.jobs.lock().unwrap();
            let job = jobs.get(&id).context("job not found")?;
            if method == "DELETE" {
                let _ = job.cancel.send(true);
            }
            let snapshot = job.snapshot.lock().unwrap();
            let mut value = serde_json::to_value(&*snapshot)?;
            value["stdout"] =
                String::from_utf8_lossy(&snapshot.stdout.iter().copied().collect::<Vec<_>>())
                    .into_owned()
                    .into();
            value["stderr"] =
                String::from_utf8_lossy(&snapshot.stderr.iter().copied().collect::<Vec<_>>())
                    .into_owned()
                    .into();
            json_bytes(value)
        }
        _ => bail!("unknown workspace endpoint"),
    }
}

fn shell_run_spec(body: &[u8]) -> Result<RunSpec> {
    let mut fields = HashMap::new();
    for pair in std::str::from_utf8(body)?
        .split('&')
        .filter(|pair| !pair.is_empty())
    {
        let (key, value) = pair.split_once('=').context("invalid form field")?;
        if !matches!(key, "command" | "cwd" | "timeout_secs") {
            bail!("unknown run field")
        }
        let value = value.replace('+', " ");
        let value = percent_encoding::percent_decode_str(&value)
            .decode_utf8()?
            .into_owned();
        if fields.insert(key, value).is_some() {
            bail!("duplicate run field")
        }
    }
    Ok(RunSpec {
        command: fields.remove("command").context("missing command")?,
        cwd: fields.remove("cwd").unwrap_or_default(),
        timeout_secs: fields
            .remove("timeout_secs")
            .map(|value| value.parse())
            .transpose()?
            .unwrap_or_else(default_timeout),
    })
}

async fn submit_job(state: &Arc<State>, spec: RunSpec) -> Result<u64> {
    if !state.allow_exec {
        bail!("workspace command execution is disabled")
    }
    let cwd = resolve_request_path(state, &spec.cwd, false).await?;
    if !cwd.is_dir() {
        bail!("working directory must be a directory")
    }
    start_job(state.clone(), spec, cwd)
}

/// Canonicalize every existing component, including links/junctions, before use.
/// A selected workspace must not be concurrently modified by untrusted local users.
async fn resolve(root: &Path, path: &str, create: bool) -> Result<PathBuf> {
    // Forbid Windows drive prefixes, ADS and alternate separators on every OS.
    if path.contains(['\\', ':', '\0']) {
        bail!("invalid workspace path")
    }
    let mut candidate = root.to_path_buf();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => {
                let name = part.to_string_lossy();
                if name.ends_with(['.', ' ']) {
                    bail!("invalid workspace path component")
                }
                let base = name.split('.').next().unwrap_or("").to_ascii_uppercase();
                if matches!(
                    base.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                ) || (base.len() == 4
                    && (base.starts_with("COM") || base.starts_with("LPT"))
                    && base.as_bytes()[3].is_ascii_digit())
                {
                    bail!("reserved workspace path component");
                }
                candidate.push(part);
            }
            Component::CurDir => {}
            _ => bail!("workspace paths must be relative and cannot contain '..'"),
        }
    }
    let resolved = match tokio::fs::canonicalize(&candidate).await {
        Ok(path) => path,
        Err(err) if create && err.kind() == std::io::ErrorKind::NotFound => {
            // Reject dangling links rather than following them when creating a file.
            if tokio::fs::symlink_metadata(&candidate).await.is_ok() {
                bail!("dangling links are unsupported")
            }
            let parent = candidate.parent().context("missing parent")?;
            tokio::fs::canonicalize(parent)
                .await?
                .join(candidate.file_name().context("missing filename")?)
        }
        Err(err) => return Err(err.into()),
    };
    if !resolved.starts_with(root) {
        bail!("path is outside the shared workspace")
    }
    Ok(resolved)
}

async fn resolve_request_path(state: &State, path: &str, create: bool) -> Result<PathBuf> {
    let mut normalized = path.replace('\\', "/");
    if normalized.is_empty() {
        normalized = "/".into();
    }
    if !normalized.starts_with('/') {
        normalized.insert(0, '/');
    }
    while normalized.contains("//") {
        normalized = normalized.replace("//", "/");
    }
    let mount = state
        .mounts
        .iter()
        .filter(|mount| {
            let prefix = mount.remote_path.trim_end_matches('/');
            prefix.is_empty()
                || prefix == "/"
                || normalized == prefix
                || normalized.starts_with(&format!("{prefix}/"))
        })
        .max_by_key(|mount| mount.remote_path.len())
        .context("path is not under any configured workspace mount")?;
    let prefix = mount.remote_path.trim_end_matches('/');
    let relative = if prefix.is_empty() || prefix == "/" {
        normalized.trim_start_matches('/')
    } else {
        normalized
            .strip_prefix(prefix)
            .unwrap_or("")
            .trim_start_matches('/')
    };
    resolve(&mount.root, relative, create).await
}

fn validate_remote_path(path: &str) -> Result<String> {
    let value = path.trim().replace('\\', "/");
    if value.is_empty() || !value.starts_with('/') || value.contains("//") {
        bail!("remote mount path must be an absolute normalized path")
    }
    for component in value.split('/').filter(|part| !part.is_empty()) {
        if component == "." || component == ".." || component.contains('\0') {
            bail!("remote mount path cannot contain . or ..")
        }
    }
    Ok(if value.len() > 1 {
        value.trim_end_matches('/').into()
    } else {
        value
    })
}

#[derive(Deserialize)]
struct RunSpec {
    command: String,
    #[serde(default)]
    cwd: String,
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
}

fn default_timeout() -> u64 {
    300
}

fn start_job(state: Arc<State>, spec: RunSpec, cwd: PathBuf) -> Result<u64> {
    if spec.command.trim().is_empty() {
        bail!("command cannot be empty")
    }
    if !(1..=3600).contains(&spec.timeout_secs) {
        bail!("timeout_secs must be between 1 and 3600")
    }
    let mut jobs = state.jobs.lock().unwrap();
    if jobs
        .values()
        .filter(|job| job.snapshot.lock().unwrap().status == "running")
        .count()
        >= 4
    {
        bail!("four workspace jobs are already running");
    }
    let id = jobs.keys().next_back().copied().unwrap_or(0) + 1;
    if jobs.len() >= 64 {
        if let Some(old) = jobs
            .iter()
            .find(|(_, job)| job.snapshot.lock().unwrap().status != "running")
            .map(|(id, _)| *id)
        {
            jobs.remove(&old);
        }
    }
    let snapshot = Arc::new(Mutex::new(JobSnapshot {
        id,
        status: "running".into(),
        ..Default::default()
    }));
    let (cancel, cancelled) = watch::channel(false);
    jobs.insert(
        id,
        Job {
            snapshot: snapshot.clone(),
            cancel,
        },
    );
    drop(jobs);
    tokio::spawn(async move {
        let result = run_process(&spec, cwd, snapshot.clone(), cancelled, state.stop.clone()).await;
        let mut snapshot = snapshot.lock().unwrap();
        match result {
            Ok((status, code)) => {
                snapshot.status = status.into();
                snapshot.exit_code = code;
            }
            Err(err) => {
                append_log(&mut snapshot, true, format!("{err:#}\n").as_bytes());
                snapshot.status = "failed".into();
            }
        }
    });
    Ok(id)
}

async fn run_process(
    spec: &RunSpec,
    cwd: PathBuf,
    snapshot: Arc<Mutex<JobSnapshot>>,
    mut cancel: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
) -> Result<(&'static str, Option<i32>)> {
    #[cfg(windows)]
    let mut command = {
        let mut command = tokio::process::Command::new("powershell.exe");
        let script = format!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [Console]::OutputEncoding;\n{}\n$mytermCommandSucceeded = $?; if ($null -ne $LASTEXITCODE) {{ exit $LASTEXITCODE }}; if (-not $mytermCommandSucceeded) {{ exit 1 }}",
            spec.command
        );
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ]);
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", &spec.command]);
        command.process_group(0);
        command
    };
    let mut child = command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut readers = JoinSet::new();
    for (reader, stderr) in [
        (
            Box::new(child.stdout.take().unwrap()) as Box<dyn AsyncRead + Send + Unpin>,
            false,
        ),
        (
            Box::new(child.stderr.take().unwrap()) as Box<dyn AsyncRead + Send + Unpin>,
            true,
        ),
    ] {
        let snapshot = snapshot.clone();
        readers.spawn(read_log(reader, snapshot, stderr));
    }
    let outcome = if *cancel.borrow() || *stop.borrow() {
        ("cancelled", None)
    } else {
        tokio::select! {
            result = child.wait() => ("finished", result?.code()),
            _ = cancel.changed() => ("cancelled", None),
            _ = stop.changed() => ("cancelled", None),
            _ = tokio::time::sleep(Duration::from_secs(spec.timeout_secs)) => ("timed_out", None),
        }
    };
    if outcome.0 != "finished" {
        // Kill the process tree on Windows; on Unix kill its dedicated group.
        if let Some(pid) = child.id() {
            #[cfg(windows)]
            {
                let mut kill = tokio::process::Command::new("taskkill.exe");
                kill.creation_flags(0x08000000);
                let _ = kill
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
            }
            #[cfg(unix)]
            {
                let _ = tokio::process::Command::new("kill")
                    .args(["-KILL", "--", &format!("-{pid}")])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
            }
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    // A detached descendant may retain the pipes. Never wait indefinitely for it.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while readers.join_next().await.is_some() {}
    })
    .await;
    Ok(outcome)
}

async fn read_log(
    mut reader: Box<dyn AsyncRead + Send + Unpin>,
    snapshot: Arc<Mutex<JobSnapshot>>,
    stderr: bool,
) {
    let mut bytes = [0; 8192];
    while let Ok(count) = reader.read(&mut bytes).await {
        if count == 0 {
            break;
        }
        append_log(&mut snapshot.lock().unwrap(), stderr, &bytes[..count]);
    }
}

fn append_log(snapshot: &mut JobSnapshot, stderr: bool, bytes: &[u8]) {
    if stderr {
        snapshot.stderr_bytes += bytes.len() as u64;
    } else {
        snapshot.stdout_bytes += bytes.len() as u64;
    }
    let (log, truncated) = if stderr {
        (&mut snapshot.stderr, &mut snapshot.stderr_truncated)
    } else {
        (&mut snapshot.stdout, &mut snapshot.stdout_truncated)
    };
    log.extend(bytes);
    if log.len() > MAX_LOG {
        log.drain(..log.len() - MAX_LOG);
        *truncated = true;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use russh_sftp::server::Handler;

    #[tokio::test]
    async fn deleting_a_symlink_does_not_delete_its_target() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("target"), b"keep").unwrap();
        std::fs::write(outside.path().join("outside"), b"outside").unwrap();
        std::os::unix::fs::symlink(root.path().join("target"), root.path().join("inside")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("outside"), root.path().join("escape"))
            .unwrap();
        let mut sftp = LocalSftp::new(root.path().to_path_buf(), true);

        sftp.remove(0, "/inside".into()).await.unwrap();
        assert!(
            root.path().join("target").exists(),
            "the target was deleted"
        );
        assert!(!root.path().join("inside").exists());

        sftp.remove(0, "/escape".into()).await.unwrap();
        assert!(
            outside.path().join("outside").exists(),
            "the outside target was deleted"
        );
        assert!(!root.path().join("escape").exists());
        assert!(
            sftp.remove(0, "/".into()).await.is_err(),
            "the shared root was removable"
        );
    }

    #[tokio::test]
    async fn renaming_a_symlink_moves_the_link_not_the_target() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("target"), b"keep").unwrap();
        std::os::unix::fs::symlink(root.path().join("target"), root.path().join("link")).unwrap();
        let mut sftp = LocalSftp::new(root.path().to_path_buf(), true);
        sftp.rename(0, "/link".into(), "/moved".into())
            .await
            .unwrap();
        assert!(root.path().join("target").exists());
        assert!(std::fs::symlink_metadata(root.path().join("moved"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!root.path().join("link").exists());
    }

    #[tokio::test]
    async fn creating_a_file_honors_the_open_mode() {
        use russh_sftp::protocol::{FileAttributes, OpenFlags};
        let root = tempfile::tempdir().unwrap();
        let mut sftp = LocalSftp::new(root.path().to_path_buf(), true);
        let attrs = FileAttributes {
            permissions: Some(0o600),
            ..Default::default()
        };
        sftp.open(
            0,
            "/new".into(),
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
            attrs,
        )
        .await
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(root.path().join("new"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    /// A peer may not plant a setuid binary through the shared workspace.
    ///
    /// `remote_mode` strips 0o7000, so the three paths that can carry a mode -
    /// OPEN at creation, SETSTAT on a handle, and the `apply_attrs` fallback -
    /// all have to land without it. Reverting any one of them to 0o7777 turns
    /// this red.
    #[tokio::test]
    async fn a_peer_cannot_plant_a_setuid_file() {
        use russh_sftp::protocol::{FileAttributes, OpenFlags};
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let mut sftp = LocalSftp::new(root.path().to_path_buf(), true);
        let setuid = FileAttributes {
            permissions: Some(0o6755),
            ..Default::default()
        };

        // 1. The creation mode in OPEN.
        sftp.open(
            0,
            "/planted".into(),
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
            setuid.clone(),
        )
        .await
        .unwrap();
        let created = std::fs::metadata(root.path().join("planted"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            created & 0o7000,
            0,
            "OPEN planted a setuid/setgid file: {created:o}"
        );
        assert_eq!(created & 0o777, 0o755, "the rwx bits must survive");

        // 2. SETSTAT on an existing file. Which of the two branches runs depends
        //    on whether the kernel has `openat2` (5.6+): `set_attrs_safe` opens
        //    a descriptor and `fchmod`s it, the fallback `chmod`s a path. Both
        //    are asserted so a regression in either one is caught on any kernel.
        std::fs::write(root.path().join("chmod"), b"x").unwrap();
        sftp.setstat(0, "/chmod".into(), setuid.clone())
            .await
            .unwrap();
        let changed = std::fs::metadata(root.path().join("chmod"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            changed & 0o7000,
            0,
            "SETSTAT set a setuid/setgid bit: {changed:o}"
        );

        // 3. The `apply_attrs` fallback used when `openat2` is unavailable.
        let target = root.path().join("fallback");
        std::fs::write(&target, b"x").unwrap();
        apply_attrs(&target, &setuid).unwrap();
        let fallback = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(
            fallback & 0o7000,
            0,
            "apply_attrs set a setuid/setgid bit: {fallback:o}"
        );
    }

    /// `set_attrs_safe` is the branch a 5.6+ kernel takes, and the tests above
    /// only reach it there. Call it directly so a regression in it cannot hide
    /// on an older kernel.
    #[cfg(target_os = "linux")]
    #[test]
    fn set_attrs_safe_strips_the_privileged_bits() {
        use russh_sftp::protocol::FileAttributes;
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"x").unwrap();
        let sftp = LocalSftp::new(root.path().to_path_buf(), true);
        if !sftp.use_beneath {
            // `set_attrs_safe` delegates to `apply_attrs`, asserted above.
            return;
        }
        sftp.set_attrs_safe(
            "/file",
            &FileAttributes {
                permissions: Some(0o6755),
                ..Default::default()
            },
        )
        .unwrap();
        let mode = std::fs::metadata(root.path().join("file"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o7000,
            0,
            "set_attrs_safe set a setuid/setgid bit: {mode:o}"
        );
        assert_eq!(mode & 0o777, 0o755, "the rwx bits must survive");
    }

    /// The mask has to leave the ordinary bits alone, or every mount would lose
    /// the permissions its owner chose.
    #[test]
    fn remote_mode_keeps_rwx_and_drops_the_privileged_bits() {
        assert_eq!(remote_mode(0o7777), 0o777);
        assert_eq!(remote_mode(0o6755), 0o755);
        assert_eq!(remote_mode(0o2755), 0o755);
        assert_eq!(remote_mode(0o1755), 0o755);
        assert_eq!(remote_mode(0o600), 0o600);
        assert_eq!(remote_mode(0), 0);
    }

    /// The mount command must read the token from stdin, not embed it in the
    /// shell command line that `/proc/<pid>/cmdline` exposes.
    #[test]
    fn the_mount_command_reads_the_token_from_stdin() {
        let command = mount_command(2222, "/tmp/workspace");
        assert!(
            command.contains("IFS= read -r myterm_token"),
            "the mount command does not consume the exec channel's stdin"
        );
        assert!(
            command.contains("password_stdin"),
            "sshfs must be told to read its password from stdin"
        );
    }

    /// The setup command must not put the token where other local users can
    /// read it.
    ///
    /// `export` put it in the environment of every child process and
    /// `--header` put it in curl's argv, which `/proc/<pid>/cmdline` exposes to
    /// every user on the server. Both are gone: the token is written to a file
    /// `mktemp` creates 0600 and curl reads it through `--config`.
    #[test]
    fn the_setup_command_does_not_publish_the_token() {
        let info = WorkspaceInfo {
            url: "http://127.0.0.1:9000".into(),
            token: "s3cr3t-token-value".into(),
            root: "/tmp".into(),
            writable: false,
            allow_exec: false,
            mounts: Vec::new(),
        };
        let command = info.setup_command();
        assert!(
            !command.contains("MYTERM_WORKSPACE_TOKEN="),
            "the token is exported into every child environment"
        );
        assert!(
            !command.contains("--header") && !command.contains("-H "),
            "the token is passed as an argument visible in /proc/<pid>/cmdline"
        );
        assert!(
            command.contains("--config"),
            "curl must read the token from the file, not from argv"
        );
        // The token itself still has to reach the file; only its route changed.
        assert!(
            command.contains(&crate::util::shell_quote(&info.token)),
            "the token no longer reaches the file at all"
        );
    }

    /// The `printf` format must expand the token, not emit a literal `%s`.
    ///
    /// `%%s` survives Rust's `format!` as `%%s`, which `printf` then turns into
    /// a literal percent-s: the file ended up holding `Bearer %s` and every
    /// request came back 401.
    #[test]
    fn the_token_file_format_expands_the_token() {
        let info = WorkspaceInfo {
            url: "http://127.0.0.1:9000".into(),
            token: "tok3n".into(),
            root: "/tmp".into(),
            writable: false,
            allow_exec: false,
            mounts: Vec::new(),
        };
        let command = info.setup_command();
        assert!(
            command.contains("Bearer %s"),
            "the format string must be a single %s so printf expands the token"
        );
        assert!(
            !command.contains("Bearer %%s"),
            "a doubled percent makes printf emit a literal %s instead of the token"
        );
    }

    #[tokio::test]
    async fn root_lstat_works_but_trailing_slash_mutations_do_not() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"keep").unwrap();
        let mut sftp = LocalSftp::new(root.path().to_path_buf(), true);
        assert!(sftp.lstat(0, "/".into()).await.is_ok(), "root lstat failed");
        assert!(sftp.lstat(0, ".".into()).await.is_ok(), "dot lstat failed");
        assert!(
            sftp.lstat(0, "/file/".into()).await.is_err(),
            "lstat file/ returned the file's attributes"
        );
        assert!(
            sftp.lstat(0, "/file/.".into()).await.is_err(),
            "lstat file/. returned the file's attributes"
        );
        assert!(sftp.remove(0, "/file/".into()).await.is_err());
        assert!(sftp.remove(0, "/file/.".into()).await.is_err());
        assert!(root.path().join("file").exists());
        assert!(sftp
            .rename(0, "/file/".into(), "/moved".into())
            .await
            .is_err());
        assert!(root.path().join("file").exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn fast_path_open_passes_mode_only_when_creating() {
        use russh_sftp::protocol::{FileAttributes, OpenFlags};
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"data").unwrap();
        let mut sftp = LocalSftp::new(root.path().to_path_buf(), true);
        if !sftp.use_beneath {
            return;
        }
        sftp.open(
            0,
            "/file".into(),
            OpenFlags::READ,
            FileAttributes::default(),
        )
        .await
        .expect("a plain read passed a nonzero mode");
        sftp.open(
            0,
            "/file".into(),
            OpenFlags::WRITE | OpenFlags::APPEND,
            FileAttributes::default(),
        )
        .await
        .expect("append passed a nonzero mode");
        sftp.open(
            0,
            "/new".into(),
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
            FileAttributes {
                permissions: Some(0o600),
                ..Default::default()
            },
        )
        .await
        .expect("create with a requested mode failed");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(root.path().join("new"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn openat2_resolution_refuses_an_escape_when_the_kernel_supports_it() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("inside"), b"inside").unwrap();
        std::fs::write(outside.path().join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("escape"))
            .unwrap();
        let sftp = LocalSftp::new(root.path().to_path_buf(), true);
        if !sftp.use_beneath {
            // This runner's kernel (or seccomp policy) rejects openat2; the
            // canonicalize fallback is exercised by the other tests.
            return;
        }
        assert!(
            sftp.open_beneath(Path::new("escape"), libc::O_RDONLY, 0)
                .is_err(),
            "an absolute symlink escaped the root"
        );
        assert!(
            sftp.open_beneath(Path::new("inside"), libc::O_RDONLY, 0)
                .is_ok(),
            "a normal file was refused"
        );
    }

    #[tokio::test]
    async fn a_directory_link_with_a_trailing_dot_reports_the_target() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("target")).unwrap();
        // Relative so RESOLVE_BENEATH accepts it; an absolute link is
        // intentionally refused by the fast path even when it points inside.
        std::os::unix::fs::symlink("target", root.path().join("link")).unwrap();
        let mut sftp = LocalSftp::new(root.path().to_path_buf(), true);
        let attrs = sftp.lstat(0, "/link/.".into()).await.unwrap().attrs;
        assert!(
            attrs.is_dir(),
            "lstat(link/.) did not follow to the directory"
        );
        let attrs = sftp.lstat(0, "/link".into()).await.unwrap().attrs;
        assert!(!attrs.is_dir(), "lstat(link) followed the link");
    }

    #[tokio::test]
    async fn open_rejects_side_effects_without_write_access() {
        use russh_sftp::protocol::{FileAttributes, OpenFlags};
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"keep").unwrap();
        let mut sftp = LocalSftp::new(root.path().to_path_buf(), true);
        for flags in [
            OpenFlags::empty(),
            OpenFlags::READ | OpenFlags::CREATE,
            OpenFlags::READ | OpenFlags::TRUNCATE,
        ] {
            assert!(
                sftp.open(0, "/file".into(), flags, FileAttributes::default())
                    .await
                    .is_err(),
                "{flags:?} was accepted without write access"
            );
        }
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"keep");
        assert!(!root.path().join("new").exists());
    }

    #[tokio::test]
    async fn setstat_with_a_trailing_dot_does_not_modify_a_file() {
        use russh_sftp::protocol::FileAttributes;
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"keep").unwrap();
        let mut sftp = LocalSftp::new(root.path().to_path_buf(), true);
        assert!(
            sftp.setstat(
                0,
                "/file/.".into(),
                FileAttributes {
                    size: Some(0),
                    ..Default::default()
                },
            )
            .await
            .is_err(),
            "setstat(file/.) truncated the file"
        );
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn a_read_only_workspace_rejects_write_flags() {
        use russh_sftp::protocol::{FileAttributes, OpenFlags};
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"keep").unwrap();
        let mut sftp = LocalSftp::new(root.path().to_path_buf(), false);
        for flags in [
            OpenFlags::WRITE,
            OpenFlags::CREATE,
            OpenFlags::TRUNCATE,
            OpenFlags::APPEND,
            OpenFlags::WRITE | OpenFlags::APPEND,
        ] {
            assert!(
                sftp.open(0, "/file".into(), flags, FileAttributes::default())
                    .await
                    .is_err(),
                "{flags:?} was accepted on a read-only workspace"
            );
        }
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"keep");
        assert!(sftp
            .open(
                0,
                "/file".into(),
                OpenFlags::READ,
                FileAttributes::default()
            )
            .await
            .is_ok());
    }

    #[test]
    fn a_dangling_symlink_cannot_be_created_outside_the_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("new-file"), root.path().join("escape"))
            .unwrap();
        let sftp = LocalSftp::new(root.path().to_path_buf(), true);
        assert!(
            sftp.path("/escape").is_err(),
            "a dangling link was accepted as a create target"
        );
    }
}
