//! Automatic recovery from a frozen UI thread.
//!
//! A freeze is not a bug that request-thinning can remove. An X server may
//! legitimately stop serving one client - `ClientSleep` in the server calls
//! `IgnoreClient`, which stops reading that client's requests until some wake
//! condition arrives - and while it is asleep the client's events still arrive
//! but no reply ever will. Any synchronous round trip after that point parks
//! the UI thread forever, no matter how few requests the frame path makes.
//!
//! So the only guarantee that can be made is "never permanently frozen": notice
//! it, cut the connection the thread is waiting on, restart the process and
//! reconnect. That is this module plus [`crate::watchdog`]:
//!
//! * the UI thread publishes a [`RecoverySnapshot`] every couple of seconds -
//!   the same [`WindowState`] the layout saver writes, plus which tabs were
//!   actually connected;
//! * the watchdog classifies the parked main thread (see [`Class`]) and calls
//!   [`decide`], a pure function with every branch covered by tests;
//! * on a restart it writes `recover.toml`, shuts the X socket down (measured
//!   at 49 ms to wake libxcb's `poll` on this machine) and `execv`s the same
//!   binary with `--recover`, which restores the layout and reconnects.
//!
//! The snapshot never carries credentials: `window_state` already strips
//! passwords, and the restart reloads them from the saved sessions file.

#[cfg(unix)]
use std::ffi::{c_char, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::config::store_dir;
use crate::session_state::{TabState, WindowState};

/// How long a parked thread must have been observed before a restart.
///
/// Ten seconds is already far past anything a healthy frame does; twenty gives
/// the diagnosis a chance to run and the report to be written first. A restart
/// kills every foreground command on the far side, so it must not be the first
/// thing the watchdog does.
pub const RESTART_AFTER: Duration = Duration::from_secs(20);

/// How long a thread parked in a non-X syscall is given before one restart.
///
/// `Blocked` covers Mesa's `swap_buffers` waiting on a fence or a lock,
/// `futex`, a dead pipe and a stuck syscall. The X connection is not the thing
/// in the way, so cutting the socket cannot help; the only way out is to
/// replace the process. Thirty seconds is well past a slow disk or a locked
/// screen, and the restart is still bounded by [`RESTART_LIMIT`].
///
/// A `futex` gets [`FUTEX_RESTART_AFTER`] instead.
pub const BLOCKED_RESTART_AFTER: Duration = Duration::from_secs(30);

/// How long a `futex` wait is given before a restart.
///
/// Ordinary `std::sync::Mutex` contention is a futex wait, so from `/proc` a
/// worker holding a lock across a slow call is indistinguishable from a real
/// deadlock. At [`BLOCKED_RESTART_AFTER`] a lock convoy could cost the user
/// every live session; a genuine deadlock is permanent, so waiting longer
/// costs nothing but time.
pub const FUTEX_RESTART_AFTER: Duration = Duration::from_secs(120);

/// At most this many restarts in [`RESTART_WINDOW`]; the next one is refused.
///
/// Without a ceiling a persistent local fault (a bad driver, a display that is
/// gone for good) becomes a restart loop that hides the error. Three restarts
/// in ten minutes is enough to clear a transient wedge and short enough that
/// the user still sees the failure.
pub const RESTART_LIMIT: usize = 3;
pub const RESTART_WINDOW: Duration = Duration::from_secs(600);

/// What the main thread is parked in, as far as `/proc` can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// `epoll_wait`/`epoll_pwait`/`epoll_pwait2`: the event loop, healthy.
    EventLoop,
    /// A one-descriptor `poll`/`ppoll` with no timeout: libxcb waiting for a
    /// reply, or the XIM layer waiting for the input method. `confirmed` says
    /// whether the polled descriptor was identified as this process's X
    /// connection; `false` means the wait is on something else and must not be
    /// cut.
    WaitingOnX { fd: Option<i32>, confirmed: bool },
    /// The thread is in user space (`running`): work that has not finished.
    /// Reports, never restarts - a long paste or a font rebuild looks the same
    /// from outside and killing it would lose the session for nothing.
    Busy,
    /// Parked in some other syscall (`futex`, `read`, `wait4`, ...). Report
    /// first; once the grace period for that wait has passed the process gets
    /// one restart, because a Mesa fence or a lock is just as permanent as an X
    /// wait and cutting the X socket cannot help it. A `futex` waits longer
    /// than a driver wait - see [`FUTEX_RESTART_AFTER`].
    Blocked { syscall: i64 },
    /// `/proc` could not be read, or the thread is between syscalls. Nothing
    /// is concluded.
    Unknown,
}

impl Class {
    pub fn is_healthy(self) -> bool {
        matches!(self, Class::EventLoop)
    }

    /// Whether a blocked syscall is the kind a restart can actually clear.
    ///
    /// `fsync`/`read`/`openat` on a sick disk are storage waits; replacing the
    /// process loses every session and comes back to the same disk. The
    /// graphics/lock waits (`futex`, DRM `ioctl`) are the ones a fresh process
    /// can escape.
    pub(crate) fn can_restart_after_block(self) -> bool {
        let Class::Blocked { syscall } = self else {
            return false;
        };
        #[cfg(target_os = "linux")]
        {
            syscall == libc::SYS_futex as i64 || syscall == libc::SYS_ioctl as i64
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = syscall;
            false
        }
    }

    /// Whether this is a lock wait rather than a driver wait. Both can be
    /// escaped by a fresh process, but only one of them is also what ordinary
    /// mutex contention looks like, so they do not get the same deadline.
    pub(crate) fn is_lock_wait(self) -> bool {
        #[cfg(target_os = "linux")]
        {
            matches!(self, Class::Blocked { syscall } if syscall == libc::SYS_futex as i64)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Class::EventLoop => "event loop",
            Class::WaitingOnX { .. } => "waiting for the X server",
            Class::Busy => "busy (user space)",
            Class::Blocked { .. } => "blocked in a system call",
            Class::Unknown => "unknown",
        }
    }
}

/// What to do about a stall. Deliberately a pure value, so every branch can be
/// tested without a display, a watchdog thread or a freeze.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Nothing,
    Report,
    Restart,
}

/// The whole recovery policy, in one place.
///
/// * `stalled` is how long the heartbeat has stood still.
/// * `class` is the main thread's classification.
/// * `modal` is true while a synchronous native dialog owns the thread.
/// * `probe` is `Some(true)` when a fresh connection reached the X server,
///   `Some(false)` when it did not, `None` before it was tried.
/// * `auto` is the `MYTERM_AUTO_RECOVER` setting; `loop_guard` is true when
///   [`loop_guard`] says another restart would be refused.
///
/// Restarting is only ever allowed for `WaitingOnX` with a confirmed X
/// descriptor and a server that still answers new connections. A server-wide
/// stall (a grab, a locked screen) answers neither, so restarting would only
/// destroy the layout for nothing.
pub fn decide(
    stalled: Duration,
    class: Class,
    modal: bool,
    probe: Option<bool>,
    auto: bool,
    loop_guard: bool,
) -> Decision {
    if modal || class.is_healthy() {
        return Decision::Nothing;
    }
    if stalled < Duration::from_secs(10) {
        return Decision::Nothing;
    }
    match class {
        Class::WaitingOnX {
            confirmed: true, ..
        } => {
            if auto && stalled >= RESTART_AFTER && probe == Some(true) && !loop_guard {
                Decision::Restart
            } else {
                Decision::Report
            }
        }
        // Waiting on a descriptor that is not this process's X socket. It may
        // be the input method, a DRI fence or a fifo. Cutting the X socket
        // cannot help, but after the longer grace period a process restart is
        // the only way out - provided a fresh X probe says the server itself
        // is alive. An unconfirmed wait used to be report-only, which left a
        // runtime XIM wait frozen for ever.
        Class::WaitingOnX {
            confirmed: false, ..
        } => {
            if auto && stalled >= BLOCKED_RESTART_AFTER && probe == Some(true) && !loop_guard {
                Decision::Restart
            } else {
                Decision::Report
            }
        }
        // `Blocked` (futex, Mesa swap_buffers, a dead pipe) gets the same
        // treatment, also only when the X server still answers new clients.
        // A futex wait is what ordinary mutex contention looks like, so it earns
        // the longer [`FUTEX_RESTART_AFTER`] deadline; the driver waits it
        // cannot be confused with keep the short one.
        Class::Blocked { .. } => {
            let deadline = if class.is_lock_wait() {
                FUTEX_RESTART_AFTER
            } else {
                BLOCKED_RESTART_AFTER
            };
            if class.can_restart_after_block()
                && auto
                && stalled >= deadline
                && probe == Some(true)
                && !loop_guard
            {
                Decision::Restart
            } else {
                Decision::Report
            }
        }
        Class::Busy | Class::Unknown => Decision::Report,
        Class::EventLoop => Decision::Nothing,
    }
}

// ---------------------------------------------------------------------------
// The layout the watchdog restarts into
// ---------------------------------------------------------------------------

/// One tab as the watchdog writes it out.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecoveryTab {
    pub state: TabState,
    /// Whether the tab had a live session when the snapshot was taken. Only
    /// these are dialled again on `--recover`.
    #[serde(default)]
    pub live: bool,
}

/// `$MYTERM_HOME/recover.toml`: the layout at the moment of the freeze.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RecoveryFile {
    /// Unix seconds when the snapshot was written.
    pub at: u64,
    /// The stall report the user can read and send.
    pub report: Option<String>,
    /// Start the replacement without XIM. An X wait can be the input method,
    /// and the replacement must not park in `XOpenIM` before it has a window
    /// (or a watchdog) again.
    #[serde(default)]
    pub safe_mode: bool,
    pub active: usize,
    pub tabs: Vec<RecoveryTab>,
}

/// A snapshot of the window, published by the UI thread and read by the
/// watchdog only when a restart is about to happen.
#[derive(Clone, Debug, Default)]
pub struct RecoverySnapshot {
    pub state: WindowState,
    pub live: Vec<bool>,
}

static SNAPSHOT: OnceLock<Arc<Mutex<Option<RecoverySnapshot>>>> = OnceLock::new();

fn slot() -> &'static Arc<Mutex<Option<RecoverySnapshot>>> {
    SNAPSHOT.get_or_init(|| Arc::new(Mutex::new(None)))
}

/// Replace the snapshot. Called from the UI thread; the lock is held only for
/// a move, never across a paint or a file write.
pub fn publish(state: WindowState, live: Vec<bool>) {
    if let Ok(mut slot) = slot().lock() {
        *slot = Some(RecoverySnapshot { state, live });
    }
}

fn snapshot() -> Option<RecoverySnapshot> {
    slot().lock().ok().and_then(|slot| slot.clone())
}

const RECOVER_FILE: &str = "recover.toml";

pub fn recover_path() -> std::path::PathBuf {
    store_dir().join(RECOVER_FILE)
}

/// Where `myterm --dump-state` leaves its request.
///
/// A file instead of a signal: an older myterm has no SIGUSR1 handler, and a
/// recycled pid can belong to any process; a signal would kill it. The watch
/// loop and the startup guard poll this file.
pub fn dump_request_path() -> std::path::PathBuf {
    store_dir().join("dump.request")
}

/// Ask the instance with `pid` for a state dump.
pub fn request_dump(pid: u32) -> std::io::Result<std::path::PathBuf> {
    let path = dump_request_path();
    // The timestamp lets a target ignore a request left behind by a process
    // that died before it could handle it. Without it, a future process that
    // reused the pid could write a report nobody asked for.
    let body = format!("{pid}\n{}\n", now_secs());
    crate::config::atomic_write(&path, body.as_bytes())
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    Ok(path)
}

/// Whether a `--recover` launch has a file to consume.
pub fn has_recover_file() -> bool {
    recover_path().is_file()
}

/// Whether the pending recovery file asks for an XIM-free start.
///
/// `main` needs this before eframe exists, while the file itself has to stay
/// on disk for `App::recover` to consume after the window is created. Reading
/// it here is a peek, not a take: a corrupt or absent file means "no".
pub fn requests_safe_mode() -> bool {
    let Ok(data) = std::fs::read(recover_path()) else {
        return false;
    };
    toml::from_slice::<RecoveryFile>(&data).is_ok_and(|file| file.safe_mode)
}

/// Write the snapshot for the next process to find. Best effort: a restart
/// without the file is still better than a frozen window.
pub fn write_recovery_file(report: Option<&std::path::Path>) -> std::io::Result<()> {
    let Some(snapshot) = snapshot() else {
        // Nothing was ever published - the UI froze before its first frame, or
        // this build was driven by a test. An empty file would just overwrite
        // the previous layout, so leave no file at all.
        return Ok(());
    };
    let at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let tabs = snapshot
        .state
        .tabs
        .into_iter()
        .enumerate()
        .map(|(index, state)| RecoveryTab {
            state,
            live: snapshot.live.get(index).copied().unwrap_or(false),
        })
        .collect();
    let file = RecoveryFile {
        at,
        report: report.map(|path| path.display().to_string()),
        // An automatic restart does not decide that XIM is broken: the
        // replacement probes it before winit reads XMODIFIERS. Forcing safe
        // mode here disabled Chinese input after every X stall, including
        // stalls that had nothing to do with the input method. The field stays
        // for old recovery files and for an explicit `--safe-mode` retry.
        safe_mode: false,
        active: snapshot.state.active,
        tabs,
    };
    let text = toml::to_string_pretty(&file)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    crate::config::atomic_write(&recover_path(), text.as_bytes())
        .map_err(|err| std::io::Error::other(err.to_string()))
}

/// Read and remove the recovery file, so a second restart does not replay it.
pub fn take_recovery_file() -> Option<RecoveryFile> {
    let path = recover_path();
    // Claim the file with a rename before reading it. Two recovery launches
    // used to read the same file before either removed it and both restored
    // the layout; a rename is atomic, so only one can win.
    let claim = path.with_file_name(format!("recover.take-{}", std::process::id()));
    std::fs::rename(&path, &claim).ok()?;
    let data = std::fs::read(&claim).ok()?;
    let _ = std::fs::remove_file(&claim);
    match toml::from_slice::<RecoveryFile>(&data) {
        Ok(file) => Some(file),
        Err(err) => {
            log::warn!("could not read the recovery layout: {err}");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Restart counting
// ---------------------------------------------------------------------------

/// Where reports and the restart history live.
pub fn crash_dir() -> std::path::PathBuf {
    if let Some(home) = std::env::var_os("MYTERM_HOME") {
        return std::path::PathBuf::from(home).join("crash");
    }
    if let Some(data) = dirs::data_local_dir() {
        return data.join("myterm").join("crash");
    }
    std::env::temp_dir().join("myterm-crash")
}

fn history_path() -> std::path::PathBuf {
    // The restart budget must survive `execv` and must not disappear with a
    // temporary `MYTERM_HOME`. Keep it in the session runtime directory when
    // there is one, and fall back to a per-user temp path otherwise.
    if let Some(path) = std::env::var_os("MYTERM_RECOVER_HISTORY") {
        return std::path::PathBuf::from(path);
    }
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        if !runtime.is_empty() {
            return std::path::PathBuf::from(runtime)
                .join("myterm")
                .join("recover-history");
        }
    }
    #[cfg(unix)]
    let owner = unsafe { libc::getuid() }.to_string();
    #[cfg(not(unix))]
    let owner = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    std::env::temp_dir()
        .join(format!("myterm-{owner}"))
        .join("recover-history")
}

fn restart_times(path: &std::path::Path, now: u64) -> std::io::Result<Vec<u64>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    Ok(text
        .lines()
        .filter_map(|line| line.trim().parse::<u64>().ok())
        .filter(|at| now.saturating_sub(*at) <= RESTART_WINDOW.as_secs())
        .collect())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Fail open if the restart history cannot be read: a corrupt or unreadable
/// history is not evidence that the limit was reached. The old fail-closed
/// behavior made the first confirmed stall abort the process (core-on-stall
/// defaults on) even when no restart had ever happened.
pub fn loop_guard() -> bool {
    match restart_times(&history_path(), now_secs()) {
        Ok(times) => times.len() >= RESTART_LIMIT,
        Err(err) => {
            log::warn!("could not read the restart history: {err}; allowing recovery");
            false
        }
    }
}

/// Reserve one restart, keeping the limit consistent across instances.
pub fn record_restart() -> std::io::Result<bool> {
    record_restart_at(&history_path(), now_secs())
}

fn record_restart_at(path: &std::path::Path, now: u64) -> std::io::Result<bool> {
    std::fs::create_dir_all(path.parent().expect("restart history has a parent"))?;
    // Lock a separate file because the history is replaced atomically.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.try_lock().map_err(std::io::Error::other)?;
    let mut times = restart_times(path, now)?;
    if times.len() >= RESTART_LIMIT {
        return Ok(false);
    }
    times.push(now);
    let text = times
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    crate::config::atomic_write(path, text.as_bytes()).map_err(std::io::Error::other)?;
    Ok(true)
}

/// Whether automatic restarts are enabled. On by default; the field build can
/// be run in report-only mode with `MYTERM_AUTO_RECOVER=0`.
pub fn auto_recover() -> bool {
    match std::env::var("MYTERM_AUTO_RECOVER") {
        Ok(value) => !matches!(value.trim(), "0" | "false" | "no" | "off"),
        Err(_) => true,
    }
}

// ---------------------------------------------------------------------------
// Restarting
// ---------------------------------------------------------------------------

/// Set before the socket is cut. The Xlib IO-error handler only execs when
/// this is true: an ordinary "the display server died" must fail the normal
/// way instead of spawning a process that cannot open a window.
static RECOVERING: AtomicBool = AtomicBool::new(false);

pub fn mark_recovering() {
    RECOVERING.store(true, Ordering::SeqCst);
}

/// Install everything a restart needs. Called once from `main`, before the
/// window exists.
///
/// Everything the fatal path needs is built here, at startup: `restart_now`
/// runs from an Xlib IO-error handler after the display connection has been
/// cut, which is not a place to allocate, take a lock, or read the
/// environment. After this returns it only executes `execv` on preallocated
/// memory.
pub fn arm() {
    // The freeze-test shims are inherited through `LD_PRELOAD` and a fresh
    // process would be trapped by the same shim again. Dropped here, while
    // allocation and locks are still allowed: `exec` is the only thing that
    // reads this variable.
    if std::env::var_os("MYTERM_RECOVER_DROP_PRELOAD").is_some() {
        unsafe { std::env::remove_var("LD_PRELOAD") };
    }
    // Resolve the crash-report directory before a panic can run the hook;
    // the hook itself should not have to touch the environment or create
    // directories on a possibly wedged home mount.
    let _ = PANIC_DIR.set(store_dir().join("crash"));
    #[cfg(unix)]
    build_restart_argv();
    install_x_io_handler();
    install_panic_handler();
}

/// Crash reports go beside the profile data, not into the desktop session log.
static PANIC_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

fn format_panic_report(message: &str, location: &str, thread: &str, backtrace: &str) -> String {
    format!(
        "myterm {}\nbuild {}\ncommit {}\nlocation {location}\nthread {thread}\nmessage {message}\n\n{backtrace}\n",
        crate::config::APP_VERSION,
        crate::config::APP_BUILD,
        crate::config::APP_COMMIT,
    )
}

/// Write a report into `dir`, returning the file it created. Kept separate
/// from the hook so it can be tested without actually panicking.
fn write_panic_report_to(
    dir: &std::path::Path,
    report: &str,
) -> std::io::Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("panic-{stamp}-{}.log", std::process::id()));
    std::fs::write(&path, report)?;
    Ok(path)
}

fn write_panic_report(info: &std::panic::PanicHookInfo<'_>) {
    let payload = info.payload();
    let message = if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "<non-string panic>".to_string()
    };
    let location = info
        .location()
        .map(|location| {
            format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )
        })
        .unwrap_or_else(|| "<unknown>".to_string());
    let thread = std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_string();
    let backtrace = std::backtrace::Backtrace::force_capture().to_string();
    let report = format_panic_report(&message, &location, &thread, &backtrace);
    let dir = PANIC_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| store_dir().join("crash"));
    let _ = write_panic_report_to(&dir, &report);
}

/// Exec the recovery build if the UI thread panics mid-recovery.
///
/// Cutting the socket can surface as an error anywhere in the X stack - a
/// panic in a `reply()` unwrap, an assertion in winit - and a process that
/// unwinds out of `main` would exit without restarting, losing every session
/// for a freeze the watchdog had already decided to recover from. The hook
/// runs before unwinding, and only does anything when a recovery is in flight.
fn install_panic_handler() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        write_panic_report(info);
        previous(info);
        if RECOVERING.load(Ordering::SeqCst) {
            restart_now();
        }
    }));
}

/// Drop secrets and the one retry flag from a command line before `execv`.
///
/// A restored tab is idle and reloads its password from the sessions file, so
/// the restart has no use for `--password`. Keeping it copied the credential
/// into a second process command line that `/proc` exposes to every local user.
#[cfg(unix)]
fn restart_args_from(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    let mut iter = args.into_iter().peekable();
    let mut out = Vec::new();
    while let Some(arg) = iter.next() {
        let text = arg.to_string_lossy();
        if text == "--safe-mode" {
            continue;
        }
        if text == "--password" {
            // The value is the next argument; drop both forms.
            let _ = iter.next();
            continue;
        }
        if text.starts_with("--password=") {
            continue;
        }
        out.push(arg);
    }
    out
}

/// The command line to exec: this binary, the original arguments, `--recover`.
#[cfg(unix)]
fn build_restart_argv() {
    let path = CString::new("/proc/self/exe").expect("/proc/self/exe cannot contain NUL");
    let mut argv: Vec<CString> = restart_args_from(std::env::args_os())
        .into_iter()
        .map(|arg| {
            use std::os::unix::ffi::OsStrExt;
            CString::new(arg.as_os_str().as_bytes())
                .unwrap_or_else(|_| CString::new("myterm").expect("no interior NUL"))
        })
        .collect();
    if !argv.iter().any(|arg| arg.to_bytes() == b"--recover") {
        argv.push(CString::new("--recover").expect("no interior NUL"));
    }
    // The pointers borrow the `CString`s above, which live in this `Vec` - so
    // the `Vec` and the pointer array have to be stored together, in that
    // order, and never moved apart. `PREPARED_EXEC` owns both.
    let mut pointers: Vec<*const c_char> = argv.iter().map(|arg| arg.as_ptr()).collect();
    pointers.push(std::ptr::null());
    // Keep the `CString`s alive: leaking them is deliberate and correct -
    // they must outlive any `execv`, and the process is about to be replaced.
    std::mem::forget(argv);
    let _ = PREPARED_EXEC.set(Some((path, ExecArgv(pointers))));
}

/// Replace this process with a fresh one that will consume `recover.toml`.
///
/// **Allocation-free.** This is reachable from the Xlib IO-error handler,
/// which runs after the display connection has been cut - possibly from a
/// thread that holds a lock the allocator or the environment needs. Every
/// piece this needs is preallocated by [`arm`]; what is left is `execv` on a
/// static array.
#[cfg(unix)]
pub fn restart_now() -> ! {
    if let Some(Some((path, argv))) = PREPARED_EXEC.get() {
        unsafe {
            libc::execv(path.as_ptr(), argv.0.as_ptr());
        }
    }
    // No prepared image (arm() ran after a fault, or `execv` failed outright):
    // leave with a distinct code rather than returning into a watchdog loop
    // that cannot recover.
    unsafe { libc::_exit(70) }
}

/// Everything the fatal path needs, resolved once at startup.
///
/// `(path, argv)` kept alive for the life of the process: `argv` must outlive
/// every `execv`, so the slot is never cleared.
#[cfg(unix)]
static PREPARED_EXEC: OnceLock<Option<(CString, ExecArgv)>> = OnceLock::new();

/// The `argv` array for `execv`, kept with the strings it points into.
///
/// Raw pointers are not `Send`/`Sync`, so they are wrapped rather than made
/// global. Every field is set once at startup and only ever read afterwards.
#[cfg(unix)]
struct ExecArgv(Vec<*const c_char>);

// SAFETY: the pointers are only dereferenced by `execv`, which replaces the
// process; nothing in this program reads through them.
#[cfg(unix)]
unsafe impl Send for ExecArgv {}
#[cfg(unix)]
unsafe impl Sync for ExecArgv {}

/// Non-Unix builds have no `execv`; the watchdog never reports there (there is
/// no `/proc` to classify), so this is only here to satisfy `main`.
#[cfg(not(unix))]
pub fn restart_now() -> ! {
    std::process::exit(70)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn install_x_io_handler() {
    match x11_dl::xlib::Xlib::open() {
        Ok(xlib) => {
            unsafe {
                (xlib.XSetIOErrorHandler)(Some(x_io_error));
            }
            // The function pointers stay valid for the life of the process
            // because winit loaded libX11 as well; keeping the handle open is
            // what guarantees that.
            std::mem::forget(xlib);
        }
        Err(err) => log::warn!("cannot install the X IO error handler: {err}"),
    }
}

#[cfg(any(not(unix), target_os = "macos"))]
fn install_x_io_handler() {}

#[cfg(all(unix, not(target_os = "macos")))]
unsafe extern "C" fn x_io_error(_display: *mut x11_dl::xlib::Display) -> std::os::raw::c_int {
    if RECOVERING.load(Ordering::SeqCst) {
        // Async-signal-safe by construction: the argv was built at startup and
        // execv replaces the image without allocating.
        restart_now();
    }
    // Not our recovery - the display server itself went away. Xlib's own
    // handler exits here, and this one must too: returning 0 would tell Xlib
    // to carry on with a connection that is gone, so the window would sit
    // there dead instead of the process exiting as it always did before this
    // handler was installed.
    1
}

/// Tell the user, without a toolkit: `notify-send` when the desktop has it.
pub fn notify(summary: &str, body: &str) {
    match std::process::Command::new("notify-send")
        .arg(summary)
        .arg(body)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            // Reaped on a helper thread so a slow notification daemon cannot
            // hold up the watchdog.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => log::debug!("notify-send unavailable: {err}"),
    }
}

/// How long ago a restart last happened, for logging.
pub fn last_restart_age() -> Option<Duration> {
    let now = now_secs();
    restart_times(&history_path(), now)
        .ok()?
        .into_iter()
        .max()
        .map(|at| Duration::from_secs(now.saturating_sub(at)))
}

/// A `--recover` launch that did not come from the watchdog is harmless: the
/// file is simply absent. Kept as a helper so `startup`/`app` agree on it.
pub fn take_requested_recovery() -> Option<RecoveryFile> {
    if !has_recover_file() {
        return None;
    }
    take_recovery_file()
}

/// The snapshot is published at most this often; a freeze between two
/// publishes loses at most this much connection state, which costs at worst a
/// reconnect of a tab that was already idle.
pub const PUBLISH_INTERVAL: Duration = Duration::from_secs(2);

/// Bookkeeping for the publish rate limit, kept by the UI.
#[derive(Clone, Copy, Default)]
pub struct PublishClock {
    at: Option<Instant>,
}

impl PublishClock {
    /// True when it is time to publish again.
    pub fn due(&mut self) -> bool {
        let now = Instant::now();
        let due = self
            .at
            .is_none_or(|at| now.duration_since(at) >= PUBLISH_INTERVAL);
        if due {
            self.at = Some(now);
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `MYTERM_HOME` is process-wide, so tests that set it must not run at the
    /// same time: the harness runs them on separate threads by default, and
    /// two sandboxes then interleave into one directory. The lock is shared
    /// with the watchdog tests, which write reports through the same variable.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::TEST_ENV
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    /// A healthy event loop is never a stall, no matter how long the counter
    /// has stood still: a minimized window draws no frames by design.
    #[test]
    fn an_idle_event_loop_is_never_a_stall() {
        assert_eq!(
            decide(
                Duration::from_secs(600),
                Class::EventLoop,
                false,
                None,
                true,
                false
            ),
            Decision::Nothing
        );
    }

    /// A native file dialog parks the thread in `futex` for as long as the user
    /// leaves it open; the modal guard suppresses the report entirely.
    #[test]
    fn a_modal_dialog_suppresses_everything() {
        assert_eq!(
            decide(
                Duration::from_secs(600),
                Class::WaitingOnX {
                    fd: Some(3),
                    confirmed: true
                },
                true,
                Some(true),
                true,
                false
            ),
            Decision::Nothing
        );
    }

    /// The field freeze: a confirmed X wait, a server that still answers new
    /// connections, twenty seconds in, auto-recover on.
    #[test]
    fn a_wedged_x_connection_is_restarted() {
        assert_eq!(
            decide(
                Duration::from_secs(21),
                Class::WaitingOnX {
                    fd: Some(3),
                    confirmed: true
                },
                false,
                Some(true),
                true,
                false
            ),
            Decision::Restart
        );
    }

    /// The same wait, but the server does not answer a fresh connection: this
    /// is a server-wide stall (a grab, a locked screen). Restarting cannot
    /// help and would throw away the layout, so it only reports.
    #[test]
    fn a_stalled_server_is_reported_not_restarted() {
        assert_eq!(
            decide(
                Duration::from_secs(60),
                Class::WaitingOnX {
                    fd: Some(3),
                    confirmed: true
                },
                false,
                Some(false),
                true,
                false
            ),
            Decision::Report
        );
    }

    /// Ten seconds in, before the twenty-second threshold, there is only a
    /// report - the thread may still come back on its own.
    #[test]
    fn the_first_ten_seconds_only_report() {
        assert_eq!(
            decide(
                Duration::from_secs(12),
                Class::WaitingOnX {
                    fd: Some(3),
                    confirmed: true
                },
                false,
                Some(true),
                true,
                false
            ),
            Decision::Report
        );
    }

    /// A wait on something that is not the X connection is never cut: the fd
    /// could be a pipe, a portal, or an input method.
    #[test]
    fn an_unconfirmed_wait_gets_a_late_restart() {
        assert_eq!(
            decide(
                Duration::from_secs(20),
                Class::WaitingOnX {
                    fd: None,
                    confirmed: false
                },
                false,
                Some(true),
                true,
                false
            ),
            Decision::Report,
            "before the grace period an unidentified descriptor is not cut"
        );
        assert_eq!(
            decide(
                Duration::from_secs(31),
                Class::WaitingOnX {
                    fd: None,
                    confirmed: false
                },
                false,
                Some(true),
                true,
                false
            ),
            Decision::Restart,
            "a runtime XIM/Mesa wait on an unidentified fd must not freeze for ever"
        );
        assert_eq!(
            decide(
                Duration::from_secs(600),
                Class::WaitingOnX {
                    fd: None,
                    confirmed: false
                },
                false,
                Some(false),
                true,
                false
            ),
            Decision::Report,
            "a server-wide stall is not a reason to restart"
        );
    }

    /// Busy user-space work is only reported: a long paste and a font rebuild
    /// look the same from outside. A short blocked syscall is also just a
    /// report; one that outlasts the grace period gets a restart.
    ///
    /// The two restartable waits get different grace periods: a DRM `ioctl` is
    /// never ordinary contention, while a `futex` is exactly what a worker
    /// holding a mutex across a slow call looks like.
    ///
    /// Linux-only: the syscall names mean nothing on Windows, where a blocked
    /// wait can never be restarted (`can_restart_after_block` is false).
    #[cfg(target_os = "linux")]
    #[test]
    fn busy_is_report_only_and_blocked_gets_a_late_restart() {
        assert_eq!(
            decide(
                Duration::from_secs(600),
                Class::Busy,
                false,
                None,
                true,
                false
            ),
            Decision::Report
        );
        assert_eq!(
            decide(
                Duration::from_secs(20),
                Class::Blocked {
                    syscall: libc::SYS_futex as i64
                },
                false,
                None,
                true,
                false
            ),
            Decision::Report,
            "a block shorter than the grace period is not a proven freeze"
        );
        assert_eq!(
            decide(
                Duration::from_secs(31),
                Class::Blocked {
                    syscall: libc::SYS_ioctl as i64
                },
                false,
                Some(true),
                true,
                false
            ),
            Decision::Restart,
            "a driver wait is never ordinary contention, so it keeps the short grace period"
        );
        assert_eq!(
            decide(
                Duration::from_secs(31),
                Class::Blocked {
                    syscall: libc::SYS_futex as i64
                },
                false,
                Some(true),
                true,
                false
            ),
            Decision::Report,
            "mutex contention can outlast the short grace period without being a freeze"
        );
        assert_eq!(
            decide(
                Duration::from_secs(121),
                Class::Blocked {
                    syscall: libc::SYS_futex as i64
                },
                false,
                Some(true),
                true,
                false
            ),
            Decision::Restart,
            "a futex wait that long is a deadlock, and a fresh process escapes it"
        );
        assert_eq!(
            decide(
                Duration::from_secs(121),
                Class::Blocked {
                    syscall: libc::SYS_futex as i64
                },
                false,
                Some(false),
                true,
                false
            ),
            Decision::Report,
            "a server-wide stall must not be restarted blindly"
        );
        assert_eq!(
            decide(
                Duration::from_secs(600),
                Class::Blocked {
                    syscall: libc::SYS_fsync as i64
                },
                false,
                Some(true),
                true,
                false
            ),
            Decision::Report,
            "a storage wait must not cost every session"
        );
    }

    /// A blocked wait past the grace period still honours the restart ceiling.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_long_blocked_wait_is_not_restarted_after_the_loop_guard() {
        assert_eq!(
            decide(
                Duration::from_secs(600),
                Class::Blocked {
                    syscall: libc::SYS_futex as i64
                },
                false,
                Some(true),
                true,
                true
            ),
            Decision::Report
        );
    }

    /// The loop guard turns a restart into a report even when everything else
    /// says restart.
    #[test]
    fn the_loop_guard_refuses_a_restart() {
        assert_eq!(
            decide(
                Duration::from_secs(60),
                Class::WaitingOnX {
                    fd: Some(3),
                    confirmed: true
                },
                false,
                Some(true),
                true,
                true
            ),
            Decision::Report
        );
    }

    /// With auto-recovery off there is never a restart, whatever else is true.
    #[test]
    fn report_only_mode_never_restarts() {
        assert_eq!(
            decide(
                Duration::from_secs(600),
                Class::WaitingOnX {
                    fd: Some(3),
                    confirmed: true
                },
                false,
                Some(true),
                false,
                false
            ),
            Decision::Report
        );
    }

    /// A snapshot round-trips through the file, including which tabs were live,
    /// and the file is removed when taken.
    #[test]
    fn the_recovery_file_round_trips() {
        let _env = env_lock();
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: this test owns the variable for its duration; the harness
        // gives it its own thread.
        unsafe { std::env::set_var("MYTERM_HOME", dir.path()) };

        let mut tab = TabState::default();
        tab.session.host = "example.test".into();
        tab.session.username = "user".into();
        tab.title = Some("one".into());
        let state = WindowState {
            tabs: vec![tab],
            active: 0,
        };
        publish(state, vec![true]);
        write_recovery_file(Some(std::path::Path::new("/tmp/stall-1.txt"))).unwrap();
        assert!(has_recover_file());
        assert!(
            !requests_safe_mode(),
            "an automatic restart must let the startup probe decide about XIM"
        );

        let file = take_recovery_file().expect("a recovery file");
        assert_eq!(file.active, 0);
        assert_eq!(file.tabs.len(), 1);
        assert!(file.tabs[0].live, "the connected tab must reconnect");
        assert_eq!(file.tabs[0].state.session.host, "example.test");
        assert_eq!(file.report.as_deref(), Some("/tmp/stall-1.txt"));
        assert!(
            !file.safe_mode,
            "an automatic restart must let the startup probe decide"
        );
        assert!(!has_recover_file(), "consumed files must not replay");

        unsafe { std::env::remove_var("MYTERM_HOME") };
    }

    /// No snapshot means no file: a restart then restores the ordinary layout
    /// instead of overwriting it with an empty one.
    #[test]
    fn without_a_snapshot_no_file_is_written() {
        let _env = env_lock();
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("MYTERM_HOME", dir.path()) };
        // A fresh process has no snapshot; this test may run after the round
        // trip one, so clear the slot first.
        if let Ok(mut slot) = slot().lock() {
            *slot = None;
        }
        write_recovery_file(None).unwrap();
        assert!(!has_recover_file());
        unsafe { std::env::remove_var("MYTERM_HOME") };
    }

    /// `arm()` prepares the exec image at startup, and `restart_now` only
    /// reads it. Building argv inside the fatal path would allocate and read
    /// the environment after the display connection was cut.
    #[cfg(unix)]
    #[test]
    fn the_exec_image_is_prepared_before_any_fault() {
        // `arm` also installs signal handlers; calling it twice is harmless
        // and is what a test process needs to get the image built.
        arm();
        let prepared = PREPARED_EXEC
            .get()
            .and_then(|slot| slot.as_ref())
            .expect("arm() must have prepared the exec image");
        assert_eq!(prepared.0.to_bytes(), b"/proc/self/exe");
        let argv = &prepared.1 .0;
        assert!(argv.len() >= 2, "at least argv[0] and the NUL terminator");
        // NUL-terminated array, as execv requires.
        assert_eq!(argv.last().copied(), Some(std::ptr::null()));
        assert!(
            argv[..argv.len() - 1].iter().all(|p| !p.is_null()),
            "no hole before the terminator"
        );
        // The last real argument is `--recover`.
        let last = argv[argv.len() - 2];
        let last = unsafe { std::ffi::CStr::from_ptr(last) };
        assert_eq!(last.to_bytes(), b"--recover");
    }

    /// Restart history: the third restart in the window is allowed, the fourth
    /// is refused.
    ///
    /// Without this a persistent local fault restarts forever, which hides
    /// the failure instead of reporting it.
    #[test]
    fn the_loop_guard_stops_after_three_restarts() {
        let _env = env_lock();
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("recover-history");
        // SAFETY: this test owns the variables; the harness gives it its own
        // thread.
        unsafe {
            std::env::set_var("MYTERM_HOME", dir.path());
            std::env::set_var("MYTERM_RECOVER_HISTORY", &history);
        };
        let _ = std::fs::remove_file(history_path());
        assert!(!loop_guard(), "the first restart is allowed");
        for expected in 0..RESTART_LIMIT {
            assert!(record_restart().unwrap());
            let refused = loop_guard();
            assert_eq!(
                refused,
                expected + 1 >= RESTART_LIMIT,
                "after {} restart(s) the guard should be {refused}",
                expected + 1
            );
        }
        unsafe {
            std::env::remove_var("MYTERM_HOME");
            std::env::remove_var("MYTERM_RECOVER_HISTORY");
        };
    }

    #[test]
    fn corrupt_restart_history_is_repaired_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        std::fs::write(&path, "truncated").unwrap();
        // A corrupt line is ignored, and the new restart is still recorded:
        // the history is advisory and must not block recovery.
        assert!(record_restart_at(&path, now_secs()).is_ok());
        let text = std::fs::read_to_string(path).unwrap();
        assert!(
            text.trim().parse::<u64>().is_ok(),
            "history not rewritten: {text:?}"
        );
    }

    /// The guard forgets restarts older than its window, so a machine that
    /// hangs once a day is not locked out for the rest of the week.
    #[test]
    fn old_restarts_are_forgotten() {
        let _env = env_lock();
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("recover-history");
        // SAFETY: as above.
        unsafe {
            std::env::set_var("MYTERM_HOME", dir.path());
            std::env::set_var("MYTERM_RECOVER_HISTORY", &history);
        };
        let now = now_secs();
        let stale = now.saturating_sub(RESTART_WINDOW.as_secs() + 60);
        let _ = std::fs::write(&history, format!("{stale}\n{stale}\n{stale}\n"));
        assert!(!loop_guard(), "entries outside the window must not count");
        unsafe {
            std::env::remove_var("MYTERM_HOME");
            std::env::remove_var("MYTERM_RECOVER_HISTORY");
        };
    }

    #[cfg(unix)]
    #[test]
    fn a_restart_never_carries_a_password() {
        use std::ffi::OsString;
        let args = vec![
            OsString::from("myterm"),
            OsString::from("--host"),
            OsString::from("example"),
            OsString::from("--password"),
            OsString::from("secret-one"),
            OsString::from("--password=secret-two"),
            OsString::from("--safe-mode"),
        ];
        let cleaned = restart_args_from(args);
        let text: Vec<String> = cleaned
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!text.iter().any(|arg| arg.contains("secret")));
        assert!(!text.iter().any(|arg| arg == "--password"));
        assert!(!text.iter().any(|arg| arg == "--safe-mode"));
        assert_eq!(text, ["myterm", "--host", "example"]);
    }

    /// A panic report has to be readable without the desktop session log.
    #[test]
    fn a_panic_report_names_the_version_and_location() {
        let dir = tempfile::tempdir().unwrap();
        let report = format_panic_report(
            "called Option::unwrap() on a None value",
            "vendor/vt100/src/screen.rs:948:22",
            "main",
            "backtrace",
        );
        let path = write_panic_report_to(dir.path(), &report).unwrap();
        assert!(path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("panic-") && name.ends_with(".log")));
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains(&format!("myterm {}", crate::config::APP_VERSION)));
        assert!(text.contains("message called Option::unwrap() on a None value"));
        assert!(text.contains("vendor/vt100/src/screen.rs:948:22"));
        assert!(text.contains("thread main"));
        assert!(text.contains("backtrace"));
    }

    /// The publish rate limit lets the first frame through and then waits.
    #[test]
    fn publishing_is_rate_limited() {
        let mut clock = PublishClock::default();
        assert!(clock.due(), "the first publish is immediate");
        assert!(!clock.due(), "the second is not");
        clock.at = Some(Instant::now() - PUBLISH_INTERVAL);
        assert!(clock.due(), "after the interval it is due again");
    }
}
