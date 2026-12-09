//! SSH engine.
//!
//! * [`client`] - connection actor: authentication, shell/exec channels.
//! * [`hostkeys`] - the `known_hosts` database.
//! * [`local`] - a local shell on this machine, for terminal tabs that need no
//!   server at all.
//! * [`sftp`] - remote directory listing helpers.
//! * [`transfer`] - SFTP-style upload/download queue with progress.

pub mod client;
pub mod hostkeys;
pub mod local;
pub mod monitor;
pub mod sftp;
pub mod transfer;
pub mod workspace;

use client::TerminalHandle;
use local::PtyHandle;

/// What a terminal tab is attached to.
pub enum Backend {
    /// A remote shell over an SSH channel.
    Ssh(TerminalHandle),
    /// A shell on this machine owned by this process.
    Local(PtyHandle),
    /// A local shell owned by the session daemon, so a UI restart can
    /// reattach instead of losing it.
    #[cfg(unix)]
    Daemon(crate::daemon::DaemonHandle),
}

impl Backend {
    /// Write raw bytes to the shell.
    pub fn send(&self, bytes: Vec<u8>) {
        match self {
            Backend::Ssh(handle) => {
                if let Err(err) = handle.send(bytes) {
                    log::debug!("terminal input dropped: {err}");
                }
            }
            Backend::Local(handle) => handle.send(bytes),
            #[cfg(unix)]
            Backend::Daemon(handle) => handle.send(bytes),
        }
    }

    /// Tell the shell that the window changed size.
    pub fn resize(&self, rows: u16, cols: u16) {
        match self {
            Backend::Ssh(handle) => handle.resize(rows, cols),
            Backend::Local(handle) => handle.resize(rows, cols),
            #[cfg(unix)]
            Backend::Daemon(handle) => handle.resize(rows, cols),
        }
    }

    /// Hang up the channel / kill the child process.
    pub fn close(&self) {
        match self {
            Backend::Ssh(handle) => handle.close(),
            Backend::Local(handle) => handle.close(),
            #[cfg(unix)]
            Backend::Daemon(handle) => handle.close(),
        }
    }

    /// Close, waiting briefly for a daemon CLOSE frame to reach the socket.
    /// Other backends have no frame that a process exit could lose.
    pub fn close_and_wait(&self, timeout: std::time::Duration) {
        #[cfg(unix)]
        if let Backend::Daemon(handle) = self {
            handle.close_and_wait(timeout);
            return;
        }
        #[cfg(not(unix))]
        let _ = timeout;
        self.close();
    }
}
