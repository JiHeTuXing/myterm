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
        use std::os::unix::io::AsRawFd;

        let dir = crate::config::store_dir();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("myterm.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        // SAFETY: `flock` takes a file descriptor and a flag; the descriptor is
        // owned by `file` and outlives this call.
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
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
        std::fs::read_to_string(crate::config::store_dir().join("myterm.lock"))
            .ok()
            .and_then(|text| text.trim().parse().ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second lock in the same process still fails, and releasing the first
    /// lets it through. This is the property the launcher relies on.
    #[test]
    fn the_second_lock_is_refused_until_the_first_is_dropped() {
        // `flock` is per open file description, so two opens in one process
        // behave like two processes for this purpose.
        let first = SingleInstance::acquire().expect("the first lock must not error");
        assert!(first.is_some(), "the first lock was refused");
        let second = SingleInstance::acquire().expect("the second lock must not error");
        assert!(
            second.is_none(),
            "a second window was allowed into the same settings directory"
        );
        drop(first);
        let third = SingleInstance::acquire().expect("a released lock must be retakeable");
        assert!(
            third.is_some(),
            "the lock stayed held after its owner went away"
        );
    }
}
