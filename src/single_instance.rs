//! One window per settings directory, on Unix.
//!
//! Windows forwards a second launch into the running window over a named pipe.
//! Unix has no equivalent that also forwards arguments, so this does the part
//! that matters there: it stops a second window from starting at all.
//!
//! This is not a nicety. When the input method wedges, myterm's window never
//! appears and the process sits inside Xlib; a user reasonably clicks the
//! launcher again, and again. Nothing on Linux stopped that, and one field
//! report shows seven processes, six of them stuck in the same Xlib call. A
//! second window cannot help in that state - it multiplies whatever is wrong -
//! so the launch is refused and the user is told why.

/// A single-instance lock, held for the life of the window.
///
/// Advisory and tied to the file descriptor: a crashed process releases it
/// automatically, so there is never a stale lock to clean up by hand.
pub struct SingleInstance {
    _file: std::fs::File,
}

impl SingleInstance {
    /// Take the lock, or report that another window already has it.
    ///
    /// `Ok(None)` means another instance is running. A lock that cannot be
    /// taken because the settings directory is unreadable is *not* fatal:
    /// starting is more useful than refusing for a reason that has nothing to
    /// do with a second window.
    pub fn acquire() -> std::io::Result<Option<Self>> {
        Self::acquire_at(&crate::config::store_dir())
    }

    /// The lock itself, against an explicit directory.
    ///
    /// Split out so a test can drive it without touching the user's real
    /// settings directory, and without setting `MYTERM_HOME` - which is
    /// process-wide and other tests (recovery) already rewrite.
    pub fn acquire_at(dir: &std::path::Path) -> std::io::Result<Option<Self>> {
        use std::os::unix::io::AsRawFd;

        std::fs::create_dir_all(dir)?;
        let path = dir.join("myterm.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        // SAFETY: `flock` takes a file descriptor and a flag; the descriptor is
        // owned by `file` and outlives this call.
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if !locked {
            // Only "held by someone else" means another window. A filesystem
            // that cannot lock at all - NFS without lockd answers `ENOLCK` -
            // used to look like contention, and myterm refused to start for
            // ever with a stale pid for an excuse. Any other errno starts.
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EWOULDBLOCK) => return Ok(None),
                _ => {
                    // The filesystem cannot lock (NFS without lockd, for
                    // example). Starting two windows here would reintroduce
                    // the lost-update bug the lock exists to prevent, so fall
                    // back to the pid the current owner wrote - advisory, but
                    // enough to refuse a live second instance.
                    if let Some(pid) = owner_pid_at(&path) {
                        if pid != std::process::id() && process_is_alive(pid) {
                            log::warn!(
                                "could not lock {} ({err}); pid {pid} still owns it",
                                path.display()
                            );
                            return Ok(None);
                        }
                    }
                    // Do not pretend this file is locked: a second window
                    // could then take the same fallback and both would write.
                    // main() opens a read-only window for this error instead.
                    log::warn!(
                        "could not lock {}: {err}; starting read-only",
                        path.display()
                    );
                    return Err(err);
                }
            }
        }
        if locked {
            // Recorded for the message the *next* launch prints. Best effort:
            // the file is advisory and the pid may be gone.
            use std::io::Write;
            let mut file = file;
            let _ = file.set_len(0);
            let _ = write!(file, "{}", std::process::id());
            let _ = file.flush();
            Ok(Some(Self { _file: file }))
        } else {
            Ok(None)
        }
    }

    /// The pid the holder recorded, for the message shown to the user.
    pub fn owner_pid() -> Option<u32> {
        owner_pid_at(&crate::config::store_dir().join("myterm.lock"))
    }
}

fn owner_pid_at(path: &std::path::Path) -> Option<u32> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
}

fn process_is_alive(pid: u32) -> bool {
    // SAFETY: `kill(pid, 0)` only checks for existence and permission.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second lock in the same directory is refused, and releasing the first
    /// lets it through. This is the property the launcher relies on.
    ///
    /// Uses a temporary directory rather than the real settings directory: the
    /// old version locked `$HOME/.config/myterm`, refused whenever myterm was
    /// already running, created that directory on a machine that had never run
    /// it, and raced the tests that rewrite `MYTERM_HOME`.
    #[test]
    fn the_second_lock_is_refused_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        // `flock` is per open file description, so two opens in one process
        // behave like two processes for this purpose.
        let first = SingleInstance::acquire_at(dir.path()).expect("the first lock must not error");
        assert!(first.is_some(), "the first lock was refused");
        let second = SingleInstance::acquire_at(dir.path()).expect("the second lock must not error");
        assert!(
            second.is_none(),
            "a second window was allowed into the same settings directory"
        );
        drop(first);
        let third =
            SingleInstance::acquire_at(dir.path()).expect("a released lock must be retakeable");
        assert!(
            third.is_some(),
            "the lock stayed held after its owner went away"
        );
    }

    /// Two settings directories both get a window.
    #[test]
    fn different_directories_do_not_contend() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let first = SingleInstance::acquire_at(a.path()).unwrap();
        let other = SingleInstance::acquire_at(b.path()).unwrap();
        assert!(first.is_some());
        assert!(other.is_some(), "a second settings directory was refused");
    }
}
