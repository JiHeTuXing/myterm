//! Local launch handoff on Unix.
//!
//! A second `myterm --host ...` used to be refused because two windows sharing
//! one settings directory overwrite each other. The single-instance lock is
//! still the authority; this socket lets the second launch ask the owner to
//! open the requested session as a new tab instead.

use std::io::{Read, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use zeroize::Zeroizing;

use crate::config::store_dir;
use crate::startup::Args;

const MAX_REQUEST: usize = 64 * 1024;
const ACK: u8 = 1;
const PROTOCOL: u8 = 1;

/// The owner's listening socket.
pub struct Server {
    rx: mpsc::Receiver<Args>,
    path: PathBuf,
    /// Set once the first frame exists, so a launch arriving while the window
    /// is idle wakes it instead of waiting for the next mouse move.
    ctx: Arc<Mutex<Option<egui::Context>>>,
}

impl Server {
    pub fn try_recv(&self) -> Option<Args> {
        self.rx.try_recv().ok()
    }

    /// Let the listener wake this window when a launch arrives.
    pub fn attach(&self, ctx: &egui::Context) {
        let mut slot = self.ctx.lock().unwrap_or_else(|err| err.into_inner());
        if slot.is_none() {
            *slot = Some(ctx.clone());
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn socket_path() -> PathBuf {
    store_dir().join("myterm-launch.sock")
}

/// Take ownership of the launch socket. The caller must already hold the
/// process-wide lock; no second server is allowed for one settings directory.
pub fn start() -> Result<Server> {
    start_at(&socket_path())
}

fn start_at(path: &Path) -> Result<Server> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            // A crashed owner leaves the inode behind. Only remove it when
            // nobody is listening; otherwise the caller still needs the
            // handoff path.
            if UnixStream::connect(path).is_ok() {
                bail!("a launch socket is already active");
            }
            std::fs::remove_file(path)
                .with_context(|| format!("removing stale socket {}", path.display()))?;
        }
        // Never delete a regular file or a symlink an older build or a user
        // left at this path; only a socket is ours to replace.
        Ok(_) => bail!("{} exists and is not a socket", path.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("checking {}", path.display()));
        }
    }
    // Bind under a temporary name, tighten the mode, then rename: a socket
    // bound directly at `path` is briefly readable by the process umask.
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let listener = UnixListener::bind(&temp)
        .with_context(|| format!("binding launch socket {}", temp.display()))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("protecting {}", temp.display()))?;
    if let Err(err) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(err).with_context(|| format!("installing launch socket {}", path.display()));
    }
    let (tx, rx) = mpsc::sync_channel(64);
    let ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
    let thread_ctx = ctx.clone();
    std::thread::Builder::new()
        .name("myterm-launch".into())
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut stream) = incoming else { break };
                if !peer_is_current_user(&stream) {
                    continue;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let Some(args) = read_request(&mut stream) else {
                    continue;
                };
                // A full queue means the owner is not draining. Do not ACK a
                // request that will never be processed.
                if tx.try_send(args).is_err() {
                    continue;
                }
                if let Some(ctx) = thread_ctx
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .as_ref()
                {
                    ctx.request_repaint();
                }
                let _ = stream.write_all(&[ACK]);
            }
        })
        .context("starting the launch socket thread")?;
    Ok(Server {
        rx,
        path: path.to_path_buf(),
        ctx,
    })
}

/// Send `args` to the owner and wait for its acknowledgement.
pub fn forward(args: &Args) -> Result<()> {
    forward_at(&socket_path(), args)
}

fn forward_at(path: &Path, args: &Args) -> Result<()> {
    // The owner takes the lock just before it binds the socket. A launch that
    // arrives in that small window must wait for the socket instead of
    // reporting a spurious refusal.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut stream = loop {
        match UnixStream::connect(path) {
            Ok(stream) => break stream,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                return Err(err).with_context(|| format!("connecting to {}", path.display()));
            }
        }
    };
    if !peer_is_current_user(&stream) {
        bail!("the launch socket belongs to another user");
    }
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    // The payload can contain a password. Keep the bytes zeroized once sent.
    let payload = Zeroizing::new(
        serde_json::to_vec(args).context("encoding the launch request")?,
    );
    if payload.len() > MAX_REQUEST {
        bail!("launch request is too large");
    }
    stream.write_all(&[PROTOCOL])?;
    stream.write_all(&(payload.len() as u32).to_be_bytes())?;
    stream.write_all(&payload)?;
    let mut ack = [0u8; 1];
    stream.read_exact(&mut ack)?;
    if ack[0] != ACK {
        bail!("the running window rejected the launch request");
    }
    Ok(())
}

fn read_request(stream: &mut UnixStream) -> Option<Args> {
    let mut version = [0u8; 1];
    stream.read_exact(&mut version).ok()?;
    if version[0] != PROTOCOL {
        return None;
    }
    let mut length = [0u8; 4];
    stream.read_exact(&mut length).ok()?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_REQUEST {
        return None;
    }
    // The request carries credentials; do not leave them in freed memory.
    let mut payload = Zeroizing::new(vec![0u8; length]);
    stream.read_exact(&mut payload).ok()?;
    serde_json::from_slice(&payload).ok()
}

#[cfg(target_os = "linux")]
fn peer_is_current_user(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &mut len,
        ) == 0
    };
    if !ok {
        return false;
    }
    let cred = unsafe { cred.assume_init() };
    cred.uid == unsafe { libc::getuid() }
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn peer_is_current_user(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: the descriptor is valid and both pointers refer to initialized
    // integers for the duration of the call.
    let ok = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) == 0 };
    ok && uid == unsafe { libc::geteuid() }
}

/// No portable kernel credential check on this Unix. Refusing is the safe
/// choice: the request can carry a password, and a socket path alone is not
/// proof of the peer's identity.
#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
fn peer_is_current_user(_stream: &UnixStream) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_socket_is_replaced_but_a_regular_file_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("launch.sock");
        {
            let _server = start_at(&path).unwrap();
        }
        // Dropping the owner unlinks the socket. Put a plain file in its
        // place: that is somebody else's data, not a stale socket.
        std::fs::write(&path, b"keep me").unwrap();
        assert!(start_at(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"keep me");

        std::fs::remove_file(&path).unwrap();
        let _server = start_at(&path).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn a_second_launch_is_delivered_to_the_owner() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("launch.sock");
        let server = start_at(&path).unwrap();
        let args = Args::try_parse_from(["myterm", "--host", "example.test"]).unwrap();
        forward_at(&path, &args).unwrap();
        let got = server
            .rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the owner did not receive the launch");
        let startup = got.into_startup(&crate::config::Config::default());
        assert_eq!(
            startup.connection.as_ref().map(|session| session.host.as_str()),
            Some("example.test")
        );
    }
}
