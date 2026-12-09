//! Local terminal tabs: a shell on this machine, attached to the same terminal
//! widget as an SSH shell.
//!
//! The widget does not care where its bytes come from, so a local tab reuses
//! the SSH shapes exactly: a [`TermSink`] for output, the same input channel
//! type for keystrokes. What differs is only who sits at the other end.
//!
//! This used to exist and was dropped when the project was trimmed to
//! "SSH/SFTP only". It is back because a terminal client that cannot open a
//! terminal on the machine it runs on is missing its cheapest feature: the one
//! that needs no server, no credentials and no network.
//!
//! Unix only. Windows would need ConPTY; there `spawn` reports that plainly
//! instead of failing inside a fork that does not exist.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::mpsc;

use crate::ssh::client::{reserve_input, TermInput, TermSink};

/// A handle to a running local shell.
///
/// Cloneable and cheap, because a split view shares one shell: another view of
/// the same tab has to type into the same pty, not start a second one.
#[derive(Clone)]
pub struct PtyHandle {
    tx: mpsc::UnboundedSender<TermInput>,
    /// Bytes queued and not yet written to the pty.
    ///
    /// The queue is unbounded, so without a budget a shell that stops reading
    /// its stdin turned every paste into unbounded growth. Same ceiling as the
    /// daemon and the SSH path.
    pending: Arc<AtomicUsize>,
    /// The child's pid, kept so `close` can hang up on it.
    pid: Arc<AtomicI32>,
    /// Whether a hang-up has already been sent. `close` takes `&self` and the
    /// handle is cloneable, so without this a second call - or a call after the
    /// shell already exited and its pid was recycled - would signal a process
    /// group that is no longer ours.
    signalled: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
}

/// The shell to run when the session does not name one.
///
/// `$SHELL` is what the user's own terminal uses, and it is the only answer
/// that is right on a desktop whose login shell is not `/bin/bash`. The
/// fallbacks are checked for existence rather than assumed: an image without
/// `bash` should still get a terminal.
pub fn default_shell() -> String {
    if let Some(shell) = std::env::var("SHELL").ok().filter(|s| !s.trim().is_empty()) {
        if std::path::Path::new(&shell).exists() {
            return shell;
        }
    }
    for candidate in ["/bin/bash", "/usr/bin/bash", "/bin/sh"] {
        if std::path::Path::new(candidate).exists() {
            return candidate.to_string();
        }
    }
    "/bin/sh".to_string()
}

/// Split a `shell` line into program and arguments.
///
/// A session's shell field is free text, so `bash -l` has to work. The split
/// is on whitespace and nothing is expanded: quoting rules would imply a shell
/// is parsing this, which would turn the field into a place to inject a command.
fn parse_shell(shell: &str) -> (String, Vec<String>) {
    match Some(shell.trim()).filter(|s| !s.is_empty()) {
        Some(line) => {
            let mut parts = line.split_whitespace();
            let program = parts.next().unwrap_or("/bin/sh").to_string();
            (program, parts.map(str::to_string).collect())
        }
        None => (default_shell(), Vec::new()),
    }
}

/// Resolve a program name to a path `execve` can run.
///
/// `execve` does not search `$PATH`, so a session whose shell field is the bare
/// name `bash` - which `parse_shell` accepts, and which its own test covers -
/// would fail with `ENOENT` and leave a tab on a pty that closed immediately.
/// Resolving here keeps the explicit `envp` the child is given.
#[cfg(unix)]
fn resolve_program(program: &str) -> String {
    if program.contains('/') {
        return program.to_string();
    }
    for dir in std::env::var("PATH").unwrap_or_default().split(':') {
        // An empty entry means the current directory to a shell; not honouring
        // it here keeps the cwd out of what a saved session can execute.
        if dir.is_empty() {
            continue;
        }
        let candidate = std::path::Path::new(dir).join(program);
        if is_executable(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    program.to_string()
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// A pseudo-terminal and its child, before any reader/writer threads are
/// attached.
///
/// The daemon and a direct local tab share this: both need the same `openpty`
/// / `fork` / controlling-terminal sequence, and a second copy would drift.
#[cfg(unix)]
pub(crate) struct RawPty {
    pub(crate) master: std::fs::File,
    pub(crate) writer: std::fs::File,
    pub(crate) pid: libc::pid_t,
}

/// Start `shell` in a new pseudo-terminal without starting any threads.
#[cfg(unix)]
pub(crate) fn spawn_raw(shell: &str, cols: u16, rows: u16) -> Result<RawPty> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    let (program, args) = parse_shell(shell);
    let mut winsize = libc::winsize {
        ws_row: rows.max(2),
        ws_col: cols.max(2),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };

    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    // SAFETY: both fds are written by openpty on success and are ordinary
    // descriptors owned by this process afterwards.
    //
    // `openpty` takes `*mut termios` / `*mut winsize` on macOS and BSD but
    // `*const` on Linux. Mutable pointers coerce to const on Linux, so this
    // form compiles on both.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut winsize,
        )
    };
    if rc != 0 {
        anyhow::bail!(
            "opening a pseudo-terminal: {}",
            std::io::Error::last_os_error()
        );
    }

    // The recovery layer restarts the process with `execv`, and a shell
    // holding a pty fd without `CLOEXEC` would outlive it: one leaked
    // process per local tab, per restart, none of them visible on screen.
    // The slave fd is closed in the parent below; the master is the one
    // that survives.
    //
    // `dup`/`try_clone` do **not** copy `FD_CLOEXEC` (it is per-descriptor
    // flag state, not part of the file description), so the flag has to be
    // set on the clone as well - marking only `master` left the `try_clone`
    // below inheritable and undid the whole point.
    // SAFETY: `master` is a valid descriptor from `openpty`.
    unsafe {
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
    }

    // The program and its arguments are copied into C strings before the
    // fork, so the child allocates nothing.
    let c_program = match std::ffi::CString::new(resolve_program(&program)) {
        Ok(s) => s,
        Err(_) => {
            // A NUL in the path cannot be exec'd; clean up and report.
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            anyhow::bail!("the shell path contains a NUL byte: {program:?}");
        }
    };
    let mut argv: Vec<std::ffi::CString> = Vec::with_capacity(args.len() + 1);
    argv.push(c_program.clone());
    for arg in &args {
        match std::ffi::CString::new(arg.clone()) {
            Ok(s) => argv.push(s),
            Err(_) => {
                unsafe {
                    libc::close(master);
                    libc::close(slave);
                }
                anyhow::bail!("a shell argument contains a NUL byte: {arg:?}");
            }
        }
    }
    let mut argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    // The environment is built here, in the parent, for the same reason the
    // arguments are: after `fork` only the calling thread exists, and
    // allocating - which `CString::new` and `putenv` both do - can block on
    // a heap lock another thread held at the moment of the fork. The child
    // then hangs before `execve` with no way to see why.
    //
    // The GUI's own environment is inherited ($PATH, $HOME, $DISPLAY), with
    // these two replaced or added.
    let mut envp: Vec<std::ffi::CString> = Vec::new();
    {
        let mut replaced = (false, false);
        // `vars()` panics on a non-UTF-8 entry, which is legal on Unix and
        // used by some shells for binary-ish values. Work on the raw bytes.
        for (key, value) in std::env::vars_os() {
            let key = key.as_os_str().as_bytes();
            let value = value.as_os_str().as_bytes();
            if key == b"TERM" {
                envp.push(std::ffi::CString::new("TERM=xterm-256color").unwrap());
                replaced.0 = true;
            } else if key == b"COLORTERM" {
                envp.push(std::ffi::CString::new("COLORTERM=truecolor").unwrap());
                replaced.1 = true;
            } else {
                // An entry with an interior NUL cannot be passed on; the
                // environment is user state, so skipping is better than
                // refusing to open a terminal.
                let mut entry = Vec::with_capacity(key.len() + 1 + value.len());
                entry.extend_from_slice(key);
                entry.push(b'=');
                entry.extend_from_slice(value);
                if let Ok(entry) = std::ffi::CString::new(entry) {
                    envp.push(entry);
                }
            }
        }
        if !replaced.0 {
            envp.push(std::ffi::CString::new("TERM=xterm-256color").unwrap());
        }
        if !replaced.1 {
            envp.push(std::ffi::CString::new("COLORTERM=truecolor").unwrap());
        }
    }
    let mut envp_ptrs: Vec<*const libc::c_char> = envp.iter().map(|s| s.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());

    // SAFETY: fork returns once per process. The child branch below only
    // calls async-signal-safe functions and `execve`.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
        anyhow::bail!("forking a shell: {err}");
    }

    if pid == 0 {
        // --- child ---
        // SAFETY: this branch ends in `execve` or `_exit`, never returns.
        unsafe {
            libc::close(master);
            libc::setsid();
            libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
            libc::dup2(slave, 0);
            libc::dup2(slave, 1);
            libc::dup2(slave, 2);
            if slave > 2 {
                libc::close(slave);
            }
            // Nothing allocates here: the arguments and the whole
            // environment were built before the fork.
            libc::execve(c_program.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
            libc::_exit(127);
        }
    }

    // --- parent ---
    // SAFETY: the slave belongs to the child now; closing our copy is what
    // lets the pty report end-of-file once the child goes.
    unsafe {
        libc::close(slave);
    }
    // SAFETY: `master` is an owned fd from openpty and the child holds its
    // own copy, so owning it here - and closing it on drop - is correct.
    let reader = unsafe { std::fs::File::from_raw_fd(master) };
    let writer = match reader.try_clone() {
        Ok(writer) => writer,
        Err(err) => {
            // The child has already been exec'd and is waiting on a pty
            // nobody will ever read. Killing it here is the only chance:
            // the reader thread that normally reaps it has not started.
            // Positive pid, not `-pid`: the fork may return before the child
            // reaches `setsid`, and `-pid` would then name this process's
            // group instead of the child's.
            // SAFETY: the pid came from the fork above.
            unsafe {
                libc::kill(pid, libc::SIGHUP);
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            anyhow::bail!("duplicating the terminal descriptor: {err}");
        }
    };

    // The clone is a new descriptor: `FD_CLOEXEC` is not inherited by
    // `dup`, so it has to be set again or the restart leaks this one.
    // SAFETY: both files are open; the raw fd is only borrowed.
    unsafe {
        use std::os::fd::AsRawFd;
        libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }

    Ok(RawPty {
        master: reader,
        writer,
        pid,
    })
}

impl PtyHandle {
    /// Start `shell` (or `$SHELL`) inside a new pseudo-terminal.
    ///
    /// The child is given its own session with the pty as its controlling
    /// terminal. That is what makes job control, `Ctrl+C` and full-screen
    /// programs behave: without `setsid` and the `TIOCSCTTY` ioctl the shell
    /// has no terminal to signal, and `vim` would refuse to start.
    #[cfg(unix)]
    pub fn spawn(shell: &str, cols: u16, rows: u16, sink: TermSink) -> Result<Self> {
        use std::io::{Read, Write};
        use std::os::unix::io::AsRawFd;

        let raw = spawn_raw(shell, cols, rows)?;
        let pid = raw.pid;
        let mut reader = raw.master;
        let mut writer = raw.writer;

        let alive = Arc::new(AtomicBool::new(true));
        let pid_slot = Arc::new(AtomicI32::new(pid));
        let (tx, mut rx) = mpsc::unbounded_channel::<TermInput>();
        let pending = Arc::new(AtomicUsize::new(0));

        // Output: the reader blocks, so it gets its own thread and pushes into
        // the sink the UI polls - the same shape SSH uses.
        let alive_out = alive.clone();
        let pid_out = pid_slot.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if !sink
                            .blocking_send(crate::ssh::client::TermEvent::Data(buf[..n].to_vec()))
                        {
                            break;
                        }
                    }
                }
            }
            alive_out.store(false, Ordering::SeqCst);
            // Do not clear the pid before the child is reaped: a shell that
            // closed stdout but is still running must remain signallable by
            // `close`, or the tab can never be hung up.
            let pid = pid_out.load(Ordering::SeqCst);
            let reaped = if pid > 0 {
                reap(pid, std::time::Duration::from_millis(200))
            } else {
                None
            };
            let exit = match reaped {
                Some(exit) => {
                    pid_out.store(0, Ordering::SeqCst);
                    exit
                }
                None => {
                    if pid > 0 {
                        // The child outlived its pty. A separate waiter owns
                        // the reap; `close` can still signal the live pid.
                        let slot = pid_out.clone();
                        let _ = std::thread::Builder::new()
                            .name("myterm-reap".into())
                            .spawn(move || {
                                let mut status = 0;
                                // SAFETY: the pid is our child until this
                                // waitpid succeeds.
                                if unsafe { libc::waitpid(pid, &mut status, 0) } == pid {
                                    slot.store(0, Ordering::SeqCst);
                                }
                            });
                    }
                    None
                }
            };
            let _ = sink.blocking_send(crate::ssh::client::TermEvent::Closed { exit });
        });

        // Input and resize. One thread so the writes and the window size stay
        // in order with each other.
        let alive_in = alive.clone();
        let thread_pending = pending.clone();
        std::thread::spawn(move || {
            while let Some(input) = rx.blocking_recv() {
                match input {
                    TermInput::Data(bytes) => {
                        // Release the budget once the chunk has left the
                        // queue, whether or not the pty accepted it.
                        thread_pending.fetch_sub(bytes.len(), Ordering::SeqCst);
                        if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                            break;
                        }
                    }
                    TermInput::Resize { rows, cols } => {
                        let size = libc::winsize {
                            ws_row: rows.max(2),
                            ws_col: cols.max(2),
                            ws_xpixel: 0,
                            ws_ypixel: 0,
                        };
                        // SAFETY: `writer` still owns the fd, and the kernel
                        // only reads the struct.
                        unsafe {
                            libc::ioctl(writer.as_raw_fd(), libc::TIOCSWINSZ, &size);
                        }
                    }
                    TermInput::Eof => break,
                }
            }
            alive_in.store(false, Ordering::SeqCst);
        });

        Ok(Self {
            tx,
            pending,
            pid: pid_slot,
            signalled: Arc::new(AtomicBool::new(false)),
            alive,
        })
    }

    /// A Windows build has no local pty here; say so instead of pretending.
    #[cfg(not(unix))]
    pub fn spawn(_shell: &str, _cols: u16, _rows: u16, _sink: TermSink) -> Result<Self> {
        anyhow::bail!("a local terminal is not available in this build")
    }

    /// Type into the shell.
    ///
    /// Input past the shared input budget is dropped rather than queued: the UI
    /// thread calls this, so it must never wait for a shell that is not reading
    /// (`Ctrl+S`, a full-screen app, a stuck `read`), and dropping a whole
    /// chunk keeps a command from being cut in half.
    pub fn send(&self, bytes: Vec<u8>) {
        let len = bytes.len();
        if let Err(queued) = reserve_input(&self.pending, len) {
            log::warn!(
                "terminal input backlog is full ({queued} bytes queued); dropping {len} bytes"
            );
            return;
        }
        if self.tx.send(TermInput::Data(bytes)).is_err() {
            self.pending.fetch_sub(len, Ordering::SeqCst);
        }
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        let _ = self.tx.send(TermInput::Resize { rows, cols });
    }

    /// Hang up. Closing the pty is what tells the shell it is over; `SIGHUP`
    /// is what a closed terminal sends and reaches a shell that has left the
    /// pty's foreground group.
    #[cfg(unix)]
    pub fn close(&self) {
        let _ = self.tx.send(TermInput::Eof);
        // Signalling twice is not idempotent here: the reader thread reaps the
        // child and clears the slot, but a clone of this handle - or a close
        // after the shell exited on its own - would otherwise signal a pid the
        // kernel has since handed to an unrelated process group.
        if self.signalled.swap(true, Ordering::SeqCst) {
            return;
        }
        // Do not swap the slot to zero here: the reader thread may still be
        // about to reap, and clearing it first made a running child
        // unsignallable. The reader (or its waiter) is the one that clears it.
        let pid = self.pid.load(Ordering::SeqCst);
        if pid > 0 {
            // SAFETY: the pid came from our own fork. The child called `setsid`,
            // so it leads its own process group, and `-pid` is that group -
            // which is what reaches a foreground `vim` or a `tail -f` the shell
            // started. Signalling `pid` alone reached only the shell itself.
            //
            // SIGKILL follows: a shell that traps or ignores SIGHUP would
            // otherwise keep the pty open, and the reader thread blocked on it
            // would never return. Killing the group is what ends the session
            // the user asked to close.
            unsafe {
                // Before the child reaches `setsid`, `-pid` is not a process
                // group yet. Fall back to the child itself so close still
                // works in that window.
                if libc::kill(-pid, libc::SIGHUP) != 0 {
                    libc::kill(pid, libc::SIGHUP);
                }
                if libc::kill(-pid, libc::SIGKILL) != 0 {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    #[cfg(not(unix))]
    pub fn close(&self) {
        let _ = self.tx.send(TermInput::Eof);
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
}

/// Collect a child's exit code if it has already finished. `Some(None)` means
/// it was reaped after a signal; the outer `None` means it is still running.
#[cfg(unix)]
fn reap(pid: libc::pid_t, wait: std::time::Duration) -> Option<Option<u32>> {
    if pid <= 0 {
        return None;
    }
    let until = std::time::Instant::now() + wait;
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: a plain out-parameter the kernel fills in; the pid is our
        // own child.
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if rc == pid {
            return Some(if libc::WIFEXITED(status) {
                Some(libc::WEXITSTATUS(status) as u32)
            } else {
                None
            });
        }
        if rc < 0 || std::time::Instant::now() >= until {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(not(unix))]
fn reap(_pid: i32, _wait: std::time::Duration) -> Option<Option<u32>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shell field accepts arguments, and a bare name is passed through.
    #[test]
    fn a_shell_line_is_split_into_program_and_arguments() {
        let (program, args) = parse_shell("  bash -l -i ");
        assert_eq!(program, "bash");
        assert_eq!(args, vec!["-l".to_string(), "-i".to_string()]);

        // Nothing after the program: no arguments, not one empty string.
        let (program, args) = parse_shell("/bin/zsh");
        assert_eq!(program, "/bin/zsh");
        assert!(args.is_empty());
    }

    /// An empty or missing shell falls back to the environment, and never to
    /// something that does not exist.
    ///
    /// Unix-only: `default_shell` looks for `/bin/bash` and `/bin/sh`, and the
    /// Windows test job correctly reported that neither exists there. The
    /// local shell is only ever spawned on Unix anyway.
    #[cfg(unix)]
    #[test]
    fn an_empty_shell_field_falls_back_to_a_real_program() {
        for empty in ["", "   "] {
            let (program, args) = parse_shell(empty);
            assert!(!program.trim().is_empty());
            assert!(
                std::path::Path::new(&program).exists(),
                "{program} must exist"
            );
            assert!(args.is_empty());
        }
    }

    /// A local shell really starts, echoes what it is told, and reports its
    /// exit. This is the whole contract the terminal widget relies on.
    #[cfg(unix)]
    #[test]
    fn a_local_shell_starts_reads_input_and_reports_its_exit() {
        use std::sync::mpsc as std_mpsc;
        use std::time::Duration;

        let (tx, rx) = std_mpsc::channel();
        let sink = TermSink::new(move |event| {
            let _ = tx.send(event);
        });
        // `sh` rather than the login shell: the test must not depend on what
        // the machine's user happens to run, and `sh` is always there.
        let handle = PtyHandle::spawn("/bin/sh", 80, 24, sink).expect("spawn a shell");
        assert!(handle.is_alive());

        handle.send(b"echo myterm-local-$((6*7))\n".to_vec());

        let mut seen = String::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(crate::ssh::client::TermEvent::Data(bytes)) => {
                    seen.push_str(&String::from_utf8_lossy(&bytes));
                    if seen.contains("myterm-local-42") {
                        break;
                    }
                }
                Ok(crate::ssh::client::TermEvent::Replay { .. })
                | Ok(crate::ssh::client::TermEvent::ReplayData(_)) => {}
                Ok(crate::ssh::client::TermEvent::Closed { .. }) => break,
                Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            }
        }
        assert!(
            seen.contains("myterm-local-42"),
            "the shell must run what it is sent; saw {seen:?}"
        );

        handle.close();
        // The pty closing ends the reader thread, which reports the exit.
        let mut closed = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !closed {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(crate::ssh::client::TermEvent::Closed { .. }) => closed = true,
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(closed, "closing the shell must end the tab");
    }
}
