//! A heartbeat the UI thread owes every frame, and a thread that notices when
//! it stops coming - then gets the window back.
//!
//! The failure this exists for: the window freezes while the process stays
//! alive, every SSH session is still connected, and there is nothing on screen
//! and nothing in the log to say why. A compositor keeps repainting the last
//! frame, so the window looks healthy; `ps` shows a lifetime average CPU figure
//! that says nothing about the present.
//!
//! Two things must be true for this to be useful, and both were wrong in the
//! version before this one:
//!
//! * **The classification must be right.** libxcb waits for a reply in
//!   `poll(fd, 1, -1)`, and glibc maps that onto `ppoll` on aarch64. Those were
//!   listed as "the idle event loop", so a real freeze was silent. Meanwhile a
//!   healthy minimalized window parks in `epoll_pwait`, which was not listed,
//!   so on x86_64 idle windows wrote false reports. The event loop is the
//!   `epoll` family on both architectures, and a one-descriptor `poll` with no
//!   timeout is the X server, not the event loop.
//! * **Diagnosis is not recovery.** A thread asleep in a blocking syscall is
//!   not ours to wake one syscall at a time, but the socket it sleeps on is:
//!   `shutdown(fd, SHUT_RDWR)` from this thread wakes libxcb in 49 ms
//!   (measured), after which the layout is saved, the process execs itself and
//!   the sessions reconnect. See [`crate::recovery`].
//!
//! What this watchdog still cannot fix, by design: a thread parked in user
//! space (a long paste, a font rebuild) or in a lock is only reported. Killing
//! that would lose the session for a stall that may finish on its own.

use std::io::Write;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::recovery::{self, Class, Decision};

/// How often the watcher looks.
const POLL: Duration = Duration::from_secs(2);

/// How long the startup guard waits for the first drawn frame.
///
/// A cold start on the field machines is 8-12 seconds. Thirty seconds is
/// already three times that; if the window has not drawn by then, the XIM
/// probe or the X connection is wedged, or GL context creation is stuck. The
/// guard writes a report and retries once with XIM off.
const STARTUP_DEADLINE: Duration = Duration::from_secs(30);

/// A slow but live startup is not a failed one. Font discovery, a cold page
/// cache or a settings directory on a slow mount can take far longer than the
/// report deadline; give it two minutes before treating it as unrecoverable.
const STARTUP_HARD_DEADLINE: Duration = Duration::from_secs(120);

/// How long the heartbeat may stand still before the UI is called stalled.
///
/// Longer than any legitimate frame: a resize storm, a slow font atlas or a
/// large paste can each take a second, and a false alarm would write a file for
/// nothing. Ten seconds of a still counter is not a busy frame.
pub const STALL: Duration = Duration::from_secs(10);

/// How long the probe of a fresh X connection may take.
///
/// A server that is merely busy answers in microseconds; three seconds is
/// already a stall, and it must not hold up the watchdog for long.
const PROBE_LIMIT: Duration = Duration::from_secs(3);

/// How often a fresh X connection is tried while the UI is frozen.
const PROBE_INTERVAL: Duration = Duration::from_secs(10);

/// How long the restart path waits for its own file writes.
///
/// Long enough for a healthy disk (milliseconds), short enough that a hung one
/// cannot stop the restart. See [`bounded`].
const IO_LIMIT: Duration = Duration::from_secs(5);

/// Shared between the UI thread and the watcher.
#[derive(Default)]
pub struct Heartbeat {
    /// Bumped when the UI enters application logic, including hidden passes.
    ///
    /// A monotonic counter rather than a timestamp: the watcher only needs to
    /// know whether it moved, and comparing two `Instant`s across threads is
    /// the same work for more state.
    frames: AtomicU64,

    /// The report written for the stall currently being watched, if any.
    ///
    /// The restart path used to write a second report ten seconds later. One
    /// freeze then left two nearly identical files, and the recovery file
    /// pointed at the newer one. Reuse the first: it is the same stall, and a
    /// stale path is dropped as soon as the UI draws again.
    last_report: std::sync::Mutex<Option<std::path::PathBuf>>,
}

/// Set by the UI when it is quitting. No watchdog restart may run after this:
/// a slow save during `on_exit` must not reopen the window the user closed.
static EXITING: AtomicBool = AtomicBool::new(false);

/// Restarts in this process, used when the on-disk history cannot be written.
///
/// The file is the cross-process budget; this is the fallback that stops a
/// restart loop on a read-only/full/hung settings directory.
static MEMORY_RESTARTS: std::sync::Mutex<Vec<Instant>> = std::sync::Mutex::new(Vec::new());

fn memory_loop_guard() -> bool {
    let mut times = MEMORY_RESTARTS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    times.retain(|at| at.elapsed() <= recovery::RESTART_WINDOW);
    times.len() >= recovery::RESTART_LIMIT
}

fn memory_record_restart() {
    let mut times = MEMORY_RESTARTS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    times.retain(|at| at.elapsed() <= recovery::RESTART_WINDOW);
    times.push(Instant::now());
}

/// Reserve one restart in both budgets. Returns false when the ceiling is hit;
/// a storage failure falls back to the in-process ledger instead of blocking
/// recovery forever.
fn reserve_restart() -> bool {
    if memory_loop_guard() {
        log::warn!("restart ceiling reached in this process; not restarting");
        return false;
    }
    match bounded_critical(IO_LIMIT, recovery::record_restart) {
        Some(Ok(true)) => {
            memory_record_restart();
            true
        }
        Some(Ok(false)) => {
            log::warn!("restart ceiling reached on disk; not restarting");
            false
        }
        Some(Err(err)) => {
            log::warn!("could not write the restart history ({err}); using the in-process ledger");
            memory_record_restart();
            true
        }
        None => {
            log::warn!("restart history write timed out; using the in-process ledger");
            memory_record_restart();
            true
        }
    }
}

/// Cleared when this launch will not open a window (lock refusal/forward);
/// the startup guard must not exec/abort after that.
static STARTUP_GUARD_DISARMED: AtomicBool = AtomicBool::new(false);

/// Run before saving on exit and as soon as the close request is seen.
pub fn request_exit() {
    EXITING.store(true, Ordering::SeqCst);
}

fn exiting() -> bool {
    EXITING.load(Ordering::SeqCst)
}

/// Stop the startup guard for a launch that will not produce a window.
pub fn disarm_startup_guard() {
    STARTUP_GUARD_DISARMED.store(true, Ordering::SeqCst);
}

fn startup_guard_disarmed() -> bool {
    STARTUP_GUARD_DISARMED.load(Ordering::SeqCst)
}

/// Set by the first `App::ui` frame, read by the startup guard.
///
/// It is deliberately a process-wide flag: the guard starts before eframe
/// exists and cannot hold the app's heartbeat yet. Once a frame has been drawn
/// the ordinary watchdog takes over.
static FIRST_FRAME: AtomicBool = AtomicBool::new(false);

/// Set only after a real `App::ui` paint, not a logic-only pass.
static FIRST_DRAWN: AtomicBool = AtomicBool::new(false);

/// Called at the end of `App::ui`.
pub fn mark_first_drawn() {
    FIRST_DRAWN.store(true, Ordering::Release);
}

fn first_drawn() -> bool {
    FIRST_DRAWN.load(Ordering::Acquire)
}

/// Set by the dump-request watcher thread, consumed by the watch/guard.
static DUMP_PID: AtomicU32 = AtomicU32::new(0);

/// When this process started, for an honest `uptime:` in a requested report.
///
/// The dump watcher has no `started` of its own; it used to pass zero, so a
/// report asked for an hour after launch still said `uptime: 0s`.
static PROCESS_STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn note_process_start() {
    let _ = PROCESS_STARTED.set(Instant::now());
}

fn process_uptime() -> Duration {
    PROCESS_STARTED
        .get()
        .map(Instant::elapsed)
        .unwrap_or_default()
}

impl Heartbeat {
    /// Count one frame. Called from the UI thread, so it must be cheap: one
    /// relaxed atomic increment.
    pub fn beat(&self) {
        self.frames.fetch_add(1, Ordering::Relaxed);
        FIRST_FRAME.store(true, Ordering::Release);
    }

    fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    fn set_last_report(&self, path: Option<std::path::PathBuf>) {
        *self
            .last_report
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = path;
    }

    fn take_last_report(&self) -> Option<std::path::PathBuf> {
        self.last_report
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
    }

    /// Process-wide, so a dialog opened by a free function (the file pickers
    /// live in `ui::dialogs` and `ui::browser`, which have no `Heartbeat`) is
    /// still seen by the watcher.
    fn modal_count(&self) -> u64 {
        MODAL.load(Ordering::Relaxed)
    }

    /// Declare a synchronous native dialog that is about to block this thread.
    pub fn modal(&self) -> ModalGuard {
        modal()
    }
}

/// Process-wide count of synchronous native dialogs.
static MODAL: AtomicU64 = AtomicU64::new(0);

/// Declare a synchronous native dialog that is about to block the UI thread.
///
/// `rfd`'s file dialogs go through the XDG portal and block on a D-Bus reply
/// with no timeout. While one is open the UI thread is legitimately parked in
/// `futex` for as long as the user stares at it, which looks exactly like the
/// "blocked" stall class. The guard turns that into silence instead of a
/// report, and is released on drop - including on panic.
pub fn modal() -> ModalGuard {
    MODAL.fetch_add(1, Ordering::SeqCst);
    ModalGuard
}

/// Releases one modality when the dialog it guards closes.
pub struct ModalGuard;

impl Drop for ModalGuard {
    fn drop(&mut self) {
        MODAL.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Start watching, if the environment has not turned it off.
///
/// Returns the handle the UI thread beats on. The watcher thread is detached:
/// it holds only a weak copy of the counter and exits with the process, so a
/// window that closes does not need to wait for it.
pub fn start() -> Arc<Heartbeat> {
    let beat = Arc::new(Heartbeat::default());
    // Never in a test binary. Each real watcher spawns a thread that samples
    // `/proc` and can write a report and restart the process; a unit test that
    // happens to build an `App` would arm all of that against a test harness
    // whose "main thread" is parked in a futex by design. That produced
    // hundreds of junk reports and left watcher threads behind.
    if cfg!(test) || std::env::var_os("MYTERM_NO_WATCHDOG").is_some() {
        return beat;
    }
    // The classification reads `/proc/<tid>/syscall`, and every decision
    // depends on it. Without that file the watcher could only ever guess;
    // running a thread that cannot conclude anything would be worse than not
    // running one, because it would look like protection.
    if !cfg!(target_os = "linux") {
        return beat;
    }
    // On a Linux architecture without a syscall table every healthy idle
    // window would look Blocked and be restarted three times, then abort.
    // Without the table the watcher must stay inert; the dump watcher and
    // startup guard still run.
    if ARCH.event_loop.is_empty() {
        log::warn!("no UI-stall syscall table for this architecture; watchdog disabled");
        return beat;
    }
    let watched = Arc::downgrade(&beat);
    let spawned = std::thread::Builder::new()
        .name("myterm-watchdog".into())
        .spawn(move || watch(watched));
    if let Err(err) = spawned {
        // A machine that cannot spare one thread is a machine where the rest
        // of the program has bigger problems; losing the watchdog is not fatal.
        log::warn!("could not start the UI watchdog: {err}");
    }
    beat
}

/// Start the guard that covers the window between `main` and the first frame.
///
/// The ordinary watcher cannot run there: it is created by `App::new`, which
/// happens after winit has built its event loop, created the X connection and
/// called `XOpenIM`. That is precisely where the 12-04 freeze lived. This
/// guard watches the same main thread from before eframe starts; after the
/// first frame it exits and the ordinary watcher is in charge.
///
/// `safe_mode` means the first attempt already failed: a second attempt that
/// still draws nothing aborts for a core instead of staying invisible for
/// ever.
#[cfg(target_os = "linux")]
pub fn arm_startup_guard(safe_mode: bool) {
    note_process_start();
    if cfg!(test) || std::env::var_os("MYTERM_NO_WATCHDOG").is_some() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("myterm-startup-guard".into())
        .spawn(move || {
            let mut started = Instant::now();
            let mut startup_reported = false;
            let mut hard_warned = false;
            loop {
                std::thread::sleep(POLL);
                if exiting() || startup_guard_disarmed() {
                    return;
                }
                dump_if_requested(started.elapsed());
                if first_drawn() {
                    return;
                }
                if started.elapsed() < STARTUP_DEADLINE {
                    continue;
                }

                let sample = sample_main_thread();
                let class = sample.map(|sample| sample.class).unwrap_or(Class::Unknown);
                let x_wait = matches!(class, Class::WaitingOnX { .. });
                let probe = if x_wait {
                    Some(probe_x_server())
                } else {
                    None
                };
                if !startup_reported {
                    let report = bounded(IO_LIMIT, move || {
                        write_report_with(started.elapsed(), class, probe, false, ReportKind::Startup)
                    })
                    .flatten();
                    match &report {
                        Some(path) => {
                            startup_reported = true;
                            log::error!(
                                "startup drew no frame in {}s ({}); wrote {}",
                                started.elapsed().as_secs(),
                                class.label(),
                                path.display()
                            );
                        }
                        None => log::error!(
                            "startup drew no frame in {}s ({}) and the report could not be written",
                            started.elapsed().as_secs(),
                            class.label()
                        ),
                    }
                }

                // The first frame may have landed while the report was being
                // written. Do not kill or replace a window that just started.
                if first_drawn() {
                    return;
                }

                if !x_wait {
                    // A storage/GL/user-space wait is not something a no-XIM
                    // retry can fix. It may still be a genuinely slow startup,
                    // so keep the report and wait for the hard deadline before
                    // leaving. An unreadable `/proc` also lands here: not
                    // knowing where the thread is parked is not evidence that
                    // the process must die.
                    if started.elapsed() < STARTUP_HARD_DEADLINE {
                        if !hard_warned {
                            hard_warned = true;
                            log::warn!(
                                "startup is parked in {}; waiting until {}s",
                                class.label(),
                                STARTUP_HARD_DEADLINE.as_secs()
                            );
                        }
                        continue;
                    }
                    recovery::notify(
                        "myterm: startup failed",
                        "myterm could not open its window. A report was written to the crash directory; start it again after the problem is fixed.",
                    );
                    std::process::exit(70);
                }

                if probe != Some(true) {
                    // The X server itself is not answering this client's probe.
                    // Restarting cannot help; wait for it to come back.
                    log::warn!("startup X wait, but a fresh X connection did not answer; waiting");
                    started = Instant::now();
                    continue;
                }

                if safe_mode {
                    // The no-XIM retry has failed too. A process that sits
                    // here can never be diagnosed again; leave the core and
                    // the report instead.
                    if core_on_stall() {
                        log::error!("safe-mode startup failed; aborting for a core dump");
                        recovery::notify(
                            "myterm: startup failed",
                            "myterm could not open its window even without the input method. A report was written to the crash directory.",
                        );
                        unsafe { libc::abort() };
                    }
                    log::error!(
                        "safe-mode startup failed; core dump disabled, exiting with the report"
                    );
                    recovery::notify(
                        "myterm: startup failed",
                        "myterm could not open its window even without the input method. A report was written to the crash directory.",
                    );
                    std::process::exit(70);
                }

                // The retry keeps the original arguments (including --recover
                // if this was a recovery) and adds --safe-mode. `exec` replaces
                // this process, so the single-instance lock is released and
                // retaken by the new image.
                let exe = std::env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into());
                let mut args: Vec<std::ffi::OsString> =
                    std::env::args_os().skip(1).collect();
                if !args
                    .iter()
                    .any(|arg| arg.to_string_lossy() == "--safe-mode")
                {
                    args.push("--safe-mode".into());
                }
                if first_drawn() {
                    return;
                }
                use std::os::unix::process::CommandExt;
                let err = std::process::Command::new(exe).args(&args).exec();
                log::error!("could not start the safe-mode retry: {err}");
                std::process::exit(70);
            }
        });
    if let Err(err) = spawned {
        log::warn!("could not start the startup guard: {err}");
    }
}

#[cfg(not(target_os = "linux"))]
pub fn arm_startup_guard(_safe_mode: bool) {}

/// Start the thread that watches `dump.request` and never blocks a recovery
/// thread on the settings directory.
///
/// Reading the request file on a hung NFS home used to park the watchdog before
/// it could sample or restart the UI. This thread may block; the watcher and
/// startup guard only consume an atomic.
pub fn arm_dump_watcher() {
    note_process_start();
    if cfg!(test) || std::env::var_os("MYTERM_NO_WATCHDOG").is_some() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("myterm-dump-watcher".into())
        .spawn(|| loop {
            read_dump_request();
            // On Linux the ordinary watcher/startup guard write the report;
            // on platforms without a watcher this thread does it itself.
            dump_if_requested(process_uptime());
            std::thread::sleep(POLL);
        });
    if let Err(err) = spawned {
        log::warn!("could not start the dump watcher: {err}");
    }
}

/// Read and claim a `dump.request` for this pid.
///
/// The read goes through `bounded`: the request lives in the settings
/// directory, which is exactly the mount that can be hung, and this runs on the
/// dump-watcher thread - the one that has to stay free to notice a request at
/// all.
fn read_dump_request() {
    let request = recovery::dump_request_path();
    let path = request.clone();
    let Some(text) = bounded_dump(IO_LIMIT, move || std::fs::read_to_string(&path).ok()).flatten()
    else {
        return;
    };
    let mut lines = text.lines();
    let Ok(pid) = lines.next().unwrap_or_default().trim().parse::<u32>() else {
        remove_dump_request(&request);
        return;
    };
    let sent = lines
        .next()
        .and_then(|line| line.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    if sent == 0 || now.saturating_sub(sent) > 60 {
        // A request from a process that died before it was handled. Remove it
        // even when its pid is not ours, so a stale file does not linger.
        remove_dump_request(&request);
        return;
    }
    if pid != std::process::id() {
        // The request belongs to another live instance sharing this settings
        // directory. Leave it for that process.
        return;
    }
    remove_dump_request(&request);
    DUMP_PID.store(pid, Ordering::SeqCst);
}

/// Remove a request without letting a wedged settings mount park the dump
/// watcher; a failed removal simply leaves it for the next poll.
fn remove_dump_request(path: &std::path::Path) {
    let path = path.to_path_buf();
    let _ = bounded_dump(IO_LIMIT, move || std::fs::remove_file(path));
}

/// Write the same report the watcher would, for an explicit `--dump-state`.
fn dump_if_requested(uptime: Duration) {
    let pid = DUMP_PID.swap(0, Ordering::SeqCst);
    if pid == 0 || pid != std::process::id() {
        return;
    }
    let sample = sample_main_thread();
    let class = sample.map(|sample| sample.class).unwrap_or(Class::Unknown);
    let probe = if matches!(
        class,
        Class::WaitingOnX {
            confirmed: true,
            ..
        }
    ) {
        Some(probe_x_server())
    } else {
        None
    };
    let path = bounded_dump(IO_LIMIT, move || {
        write_report_with(uptime, class, probe, false, ReportKind::Requested)
    })
    .flatten();
    match path {
        Some(path) => log::warn!("wrote a state dump on request: {}", path.display()),
        None => log::error!("a state dump was requested but the report could not be written"),
    }
}

fn watch(watched: std::sync::Weak<Heartbeat>) {
    let started = Instant::now();
    let mut seen = 0;
    let mut since = Instant::now();
    let mut reported = false;
    // The last classification, so a thread parked in one place can be told
    // from one that is merely between frames.
    let mut previous: Option<(Option<i64>, Class)> = None;
    let mut last_probe: Option<Instant> = None;
    let mut probe_result: Option<bool> = None;
    let mut notified = false;
    let mut last_notice: Option<Instant> = None;
    let mut last_attempt: Option<Instant> = None;
    loop {
        std::thread::sleep(POLL);
        if exiting() {
            return;
        }
        dump_if_requested(started.elapsed());
        let Some(beat) = watched.upgrade() else {
            return;
        };
        let now = beat.frames();
        if now != seen {
            seen = now;
            since = Instant::now();
            previous = None;
            probe_result = None;
            last_probe = None;
            notified = false;
            // The UI came back. If it had stalled before, say so once: a hang
            // that recovers on its own is still a bug worth knowing about.
            if reported {
                log::warn!("the UI thread started answering again after a stall");
                reported = false;
            }
            beat.set_last_report(None);
            continue;
        }
        // A dialog the user opened is not a freeze, whatever the counter says.
        if beat.modal_count() > 0 {
            since = Instant::now();
            reported = false;
            previous = None;
            last_probe = None;
            probe_result = None;
            notified = false;
            beat.set_last_report(None);
            continue;
        }
        if since.elapsed() < STALL {
            continue;
        }
        let Some((class, parked)) = observe(&mut previous) else {
            // `/proc` unreadable: nothing to conclude, and resetting the
            // counter would hide a real freeze behind a transient read error.
            previous = None;
            continue;
        };
        if class.is_healthy() {
            // A healthy idle window: egui had nothing to draw, so the event
            // loop is waiting for input. The stall clock starts over, because
            // the time spent idle is not the time spent frozen.
            since = Instant::now();
            previous = None;
            reported = false;
            last_probe = None;
            probe_result = None;
            notified = false;
            beat.set_last_report(None);
            continue;
        }
        if !parked {
            // One observation cannot tell a parked thread from one that is
            // merely between syscalls; keep the stall clock running and look
            // again in two seconds.
            continue;
        }

        let stalled = since.elapsed();
        // A long paste, a font atlas rebuild or a CPU-heavy unlock is work,
        // not a freeze. Ten seconds of user space was too eager; give it a
        // minute before writing a report nobody asked for.
        if class == Class::Busy && stalled < Duration::from_secs(60) {
            continue;
        }
        // Probe only when a restart is possibly on the table, and at most every
        // few seconds: opening a connection is cheap but not free, and the
        // answer is what separates "this client is wedged" from "the server is".
        // Probe from the moment a stall is reportable, not only once a restart
        // is on the table: the first report must say whether the server is
        // serving anyone, and that answer is exactly what tells the reader
        // (and `decide`) a wedged client from a stalled server.
        let wants_probe =
            matches!(class, Class::WaitingOnX { .. } | Class::Blocked { .. }) && stalled >= STALL;
        if wants_probe && last_probe.is_none_or(|at| at.elapsed() >= PROBE_INTERVAL) {
            last_probe = Some(Instant::now());
            probe_result = Some(probe_x_server());
        }
        // An old "answered" must not authorise a restart minutes later: the
        // server can stall after answering. Only a probe taken while the
        // restart decision is being made counts.
        let probe_is_current = last_probe.is_some_and(|at| at.elapsed() <= Duration::from_secs(5));

        let probe = probe_result.filter(|_| probe_is_current);
        let auto = recovery::auto_recover();
        let confirmed_x = matches!(
            class,
            Class::WaitingOnX {
                confirmed: true,
                ..
            }
        );
        let unconfirmed_x = matches!(
            class,
            Class::WaitingOnX {
                confirmed: false,
                ..
            }
        );
        let blocked_wait = class.can_restart_after_block();
        let actionable = (confirmed_x && stalled >= recovery::RESTART_AFTER && probe == Some(true))
            || ((unconfirmed_x || blocked_wait)
                && stalled >= recovery::BLOCKED_RESTART_AFTER
                && probe == Some(true));
        let refused = actionable
            && auto
            && (bounded(IO_LIMIT, recovery::loop_guard).unwrap_or(false) || memory_loop_guard());
        let decision =
            recovery::decide(stalled, class, beat.modal_count() > 0, probe, auto, refused);

        // Reports alone do not imply a fault the user can act on. Only alert
        // when the same wait persists and automatic recovery is unavailable.
        if decision == Decision::Report
            && actionable
            && (!auto || refused)
            && !notified
            && last_notice.is_none_or(|at| at.elapsed() >= Duration::from_secs(600))
            && still_parked(&beat, now, class, sample_main_thread().map(|s| s.class))
        {
            notified = true;
            last_notice = Some(Instant::now());
            recovery::notify(
                "myterm: window stalled",
                "Automatic recovery is unavailable. Close and reopen myterm if the window stays frozen. See the latest stall report in the crash directory.",
            );
        }
        if decision == Decision::Report && reported {
            continue;
        }

        match decision {
            Decision::Nothing => {
                since = Instant::now();
                previous = None;
            }
            Decision::Report => {
                reported = true;
                let uptime = started.elapsed();
                let path = bounded(IO_LIMIT, move || {
                    write_report_with(uptime, class, probe_result, refused, ReportKind::Stall)
                })
                .flatten();
                beat.set_last_report(path.clone());
                match path {
                    Some(path) => log::error!(
                        "the UI thread has not drawn a frame in {}s ({}); wrote {}",
                        stalled.as_secs(),
                        class.label(),
                        path.display()
                    ),
                    None => log::error!(
                        "the UI thread has not drawn a frame in {}s ({}) and the report could not be written",
                        stalled.as_secs(),
                        class.label()
                    ),
                }
                // A confirmed stall that the restart ceiling refuses to
                // recover is the one case where a core is worth more than a
                // living process: the window will never come back on its own,
                // and the report alone loses the native stack.
                if actionable
                    && auto
                    && refused
                    && core_on_stall()
                    && still_parked(&beat, now, class, sample_main_thread().map(|s| s.class))
                {
                    log::error!(
                        "a confirmed stall has exhausted automatic recovery; aborting for a core dump"
                    );
                    recovery::notify(
                        "myterm: window stalled",
                        "Automatic recovery was refused after repeated restarts. A core dump and a report were written for diagnosis.",
                    );
                    std::process::abort();
                }
            }
            Decision::Restart => {
                if last_attempt.is_none_or(|at| at.elapsed() >= PROBE_INTERVAL) {
                    last_attempt = Some(Instant::now());
                    #[cfg(target_os = "linux")]
                    match class {
                        Class::WaitingOnX {
                            confirmed: true, ..
                        } => restart_if_still_waiting(&beat, now, class, started.elapsed(), probe),
                        Class::WaitingOnX { .. } | Class::Blocked { .. } => {
                            restart_after_parked_wait(&beat, now, class, started.elapsed())
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

/// The same parked thread, the same frame, and still no frame since.
fn still_parked(beat: &Heartbeat, frame: u64, expected: Class, current: Option<Class>) -> bool {
    current == Some(expected) && beat.frames() == frame && beat.modal_count() == 0
}

#[cfg(target_os = "linux")]
fn restart_if_still_waiting(
    beat: &Heartbeat,
    frame: u64,
    expected: Class,
    uptime: Duration,
    probe: Option<bool>,
) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::MetadataExt;

    let Class::WaitingOnX {
        fd: Some(fd),
        confirmed: true,
    } = expected
    else {
        return;
    };
    // Pin the socket before the slow work. An integer descriptor can be
    // recycled while diagnostics or persistence are running.
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 {
        return;
    }
    let socket = unsafe { OwnedFd::from_raw_fd(duplicate) };
    let identity = |fd| {
        std::fs::metadata(format!("/proc/self/fd/{fd}"))
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino()))
    };
    let pinned = identity(socket.as_raw_fd());
    if pinned.is_none() || !is_our_x_socket(socket.as_raw_fd()) {
        return;
    }
    let valid = || {
        !exiting()
            && identity(fd) == pinned
            && still_parked(beat, frame, expected, sample_main_thread().map(|s| s.class))
    };
    if !valid() {
        return;
    }

    let report = match beat.take_last_report() {
        Some(path) => Some(path),
        None => bounded(IO_LIMIT, move || {
            write_report_with(uptime, expected, probe, false, ReportKind::Stall)
        })
        .flatten(),
    };
    if !valid() || !probe_x_server() {
        return;
    }
    // A server grab can end just as the probe completes. Let the old
    // connection make progress before committing to a restart.
    std::thread::sleep(POLL);
    if !valid() {
        return;
    }
    // Reserve the restart last. Checking `valid()` after this used to leave a
    // restart in the history for a process that recovered during the write;
    // three such races disabled automatic recovery for ten minutes.
    if !reserve_restart() {
        return;
    }
    // The UI may have recovered while the history was being written. Do not
    // replace a working window; one budget entry may be left behind.
    if !valid() {
        return;
    }

    // Write the layout only after the restart has actually been reserved.
    // Doing it first left a recovery file behind when the budget refused the
    // restart, so the next ordinary launch tried to restore a layout that was
    // never going to be restarted.
    let layout = bounded(IO_LIMIT, move || {
        recovery::write_recovery_file(report.as_deref())
    });
    if !matches!(layout, Some(Ok(()))) {
        // The layout is a convenience. A read-only or hung settings directory
        // must not turn a recoverable freeze into a permanent one; the next
        // process falls back to window.toml.
        log::warn!("could not save the recovery layout; restarting without it");
    }

    recovery::mark_recovering();
    // The descriptor is `F_DUPFD_CLOEXEC`; `execv` closes it with the rest of
    // the image. Do not shut the socket down first and then sleep: the old UI
    // thread can wake from that shutdown and return out of `main` before the
    // watchdog reaches `restart_now`, losing every session. Replacing the
    // image directly is both faster and race-free.
    log::error!("confirmed X11 stall: restarting myterm");
    recovery::restart_now();
}

/// Restart a thread parked in a non-X syscall.
///
/// There is no socket to cut: the thread may be in Mesa's fence, a futex, or a
/// dead pipe. Replacing the process is the only way out, and the report and
/// layout are written first. The process is not killed; `execv` replaces it,
/// so the recovery path is the same one the X case uses.
#[cfg(target_os = "linux")]
fn restart_after_parked_wait(beat: &Heartbeat, frame: u64, expected: Class, uptime: Duration) {
    let valid =
        || !exiting() && still_parked(beat, frame, expected, sample_main_thread().map(|s| s.class));
    if !valid() {
        return;
    }

    let report = match beat.take_last_report() {
        Some(path) => Some(path),
        None => bounded(IO_LIMIT, move || {
            write_report_with(uptime, expected, None, false, ReportKind::Stall)
        })
        .flatten(),
    };
    if !valid() {
        return;
    }
    if !reserve_restart() {
        return;
    }
    // The UI may have recovered while the history was being written. Do not
    // replace a working window; one budget entry may be left behind.
    if !valid() {
        return;
    }
    // Write the layout only after the restart is actually reserved, for the
    // same reason the X path does: otherwise a refused restart leaves a
    // recovery file for a window that never restarted.
    let layout = bounded(IO_LIMIT, move || {
        recovery::write_recovery_file(report.as_deref())
    });
    if !matches!(layout, Some(Ok(()))) {
        log::warn!("could not save the recovery layout; restarting without it");
    }

    recovery::mark_recovering();
    log::error!(
        "confirmed stall outside a confirmed X connection ({expected:?}): restarting myterm without cutting a socket"
    );
    recovery::restart_now();
}

/// Classify the main thread and say whether it looks parked.
///
/// `previous` carries the last syscall number and classification. A thread
/// that is cycling through frames changes both constantly, so seeing the same
/// pair twice in a row is what makes it parked. `Class::Busy` has no syscall
/// number (it is in user space), so repeating `Busy` is what parks it.
fn observe(previous: &mut Option<(Option<i64>, Class)>) -> Option<(Class, bool)> {
    let sample = sample_main_thread()?;
    if sample.class == Class::Unknown {
        return None;
    }
    let parked = previous
        .as_ref()
        .is_some_and(|(last, last_class)| *last == sample.number && *last_class == sample.class);
    *previous = Some((sample.number, sample.class));
    Some((sample.class, parked && !sample.class.is_healthy()))
}

/// One reading of `/proc/self/task/<pid>/syscall`, with its arguments parsed as
/// far as this platform can.
#[derive(Debug)]
pub(crate) struct Sample {
    pub number: Option<i64>,
    pub class: Class,
}

/// Read and classify the main thread.
///
/// On Linux the main thread is the process id. `running` means user space,
/// which is [`Class::Busy`] - not a freeze we may cut our way out of.
pub(crate) fn sample_main_thread() -> Option<Sample> {
    #[cfg(target_os = "linux")]
    {
        let tid = std::process::id();
        let line = std::fs::read_to_string(format!("/proc/self/task/{tid}/syscall")).ok()?;
        Some(classify_syscall(&line, |fd| is_our_x_socket(fd)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Turn one `/proc/<pid>/syscall` line into a [`Class`].
///
/// Kept separate from the file read so the parsing rules - the whole point of
/// the fix - can be tested against real syscalls without a display.
pub(crate) fn classify_syscall(line: &str, is_x_socket: impl Fn(i32) -> bool) -> Sample {
    classify_for_arch(ARCH, line, is_x_socket)
}

fn classify_for_arch(table: &ArchTable, line: &str, is_x_socket: impl Fn(i32) -> bool) -> Sample {
    let line = line.trim();
    if line == "running" || line.is_empty() {
        return Sample {
            number: None,
            class: Class::Busy,
        };
    }
    let mut parts = line.split_whitespace();
    let Ok(number) = parts.next().unwrap_or_default().parse::<i64>() else {
        // An unparseable line is not proof of a freeze; the caller treats it as
        // a fresh baseline.
        return Sample {
            number: None,
            class: Class::Unknown,
        };
    };
    // Arguments are printed as raw registers in hex; the count varies by
    // syscall and the kernel may omit trailing unused ones. Parsed as `u64`:
    // a pointer's top bit is set on a 64-bit kernel, and `i64` would overflow.
    let mut args = parts.map(|arg| u64::from_str_radix(arg.trim_start_matches("0x"), 16).ok());

    if is_event_loop_in(table, number) {
        return Sample {
            number: Some(number),
            class: Class::EventLoop,
        };
    }
    if is_wait_on_x_in(table, number) {
        // `poll(fds, nfds, timeout)` / `ppoll(fds, nfds, tmo_p, sigmask)`.
        // Only a single descriptor with no timeout is the libxcb / XIM shape:
        // a timeout or several descriptors means a loop with work to do.
        let (fds, nfds, timeout) = (
            args.next().flatten(),
            args.next().flatten(),
            args.next().flatten(),
        );
        // The third argument is a `poll` timeout (`int`, -1 = forever) or a
        // `ppoll` `timespec` pointer (null = forever) depending on which call
        // glibc used, which in turn depends on the architecture.
        let no_timeout = timeout
            .is_some_and(|value| poll_waits_forever(table.plain_poll == Some(number), value));
        if nfds == Some(1) && no_timeout {
            let fd = fds.and_then(|address| read_pollfd_fd(address as usize));
            return Sample {
                number: Some(number),
                class: Class::WaitingOnX {
                    fd,
                    confirmed: fd.is_some_and(&is_x_socket),
                },
            };
        }
        // A poll with a timeout is a wait loop, not a wedged connection.
        return Sample {
            number: Some(number),
            class: Class::Blocked { syscall: number },
        };
    }
    Sample {
        number: Some(number),
        class: Class::Blocked { syscall: number },
    }
}

/// The first `pollfd.fd` at a userspace address the parked thread still owns.
///
/// **Not** a plain dereference. The address comes from `/proc`, and the thread
/// may leave `poll` - popping the array off its stack - between that read and
/// this one. A raw read would then take the whole process down with SIGSEGV,
/// in the one thread that exists to recover it. `process_vm_readv` on our own
/// pid turns a stale address into `EFAULT` instead.
#[cfg(target_os = "linux")]
fn read_pollfd_fd(address: usize) -> Option<i32> {
    if address < 4096 {
        return None;
    }
    let mut pollfd = libc::pollfd {
        fd: -1,
        events: 0,
        revents: 0,
    };
    let local = libc::iovec {
        iov_base: &mut pollfd as *mut libc::pollfd as *mut libc::c_void,
        iov_len: std::mem::size_of::<libc::pollfd>(),
    };
    let remote = libc::iovec {
        iov_base: address as *mut libc::c_void,
        iov_len: std::mem::size_of::<libc::pollfd>(),
    };
    // SAFETY: both iovecs describe valid memory - one ours, one in our own
    // address space - and the call only reads.
    let pid = std::process::id() as libc::pid_t;
    let read = unsafe { libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) };
    if read < std::mem::size_of::<libc::pollfd>() as isize {
        return None;
    }
    (pollfd.fd >= 0).then_some(pollfd.fd)
}

#[cfg(not(target_os = "linux"))]
fn read_pollfd_fd(_address: usize) -> Option<i32> {
    None
}

/// Whether `fd` in this process is a connection to the X server.
///
/// Asked of the kernel with `getpeername` rather than looked up in
/// `/proc/net/unix`: a *connected* Unix socket has no `Path` column there -
/// only the listening end does - so an inode match finds nothing, and every
/// freeze then looks unconfirmed. The peer's `sun_path` is exactly the display
/// socket (`/tmp/.X11-unix/X96`), which is what the freeze-test shims use for
/// the same purpose.
#[cfg(unix)]
pub(crate) fn is_our_x_socket(fd: i32) -> bool {
    peer_path(fd).is_some_and(|path| path.contains("X11-unix"))
}

#[cfg(not(unix))]
pub(crate) fn is_our_x_socket(_fd: i32) -> bool {
    false
}

/// The path of a Unix socket's peer.
///
/// Abstract sockets have a leading NUL and their name in the bytes after it,
/// which is why this trims at the first NUL rather than treating the path as
/// C string.
#[cfg(unix)]
fn peer_path(fd: i32) -> Option<String> {
    if fd < 0 {
        return None;
    }
    // SAFETY: the buffer is zeroed, `getpeername` writes at most `len` bytes
    // into it, and the call only reads the descriptor.
    unsafe {
        let mut addr: libc::sockaddr_un = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        if libc::getpeername(
            fd,
            &mut addr as *mut libc::sockaddr_un as *mut libc::sockaddr,
            &mut len,
        ) != 0
        {
            return None;
        }
        if addr.sun_family != libc::AF_UNIX as libc::sa_family_t {
            return None;
        }
        // Xlib reaches the server over the *abstract* socket
        // (`\0/tmp/.X11-unix/X0`) when the server offers one, so the name
        // starts with a NUL and the rest may have no terminator at all. A
        // pathname socket is NUL-terminated instead. Handle both: drop one
        // leading NUL if present, then read to the end of the name.
        let usable =
            (len as usize).saturating_sub(std::mem::offset_of!(libc::sockaddr_un, sun_path));
        let name: Vec<u8> = addr
            .sun_path
            .iter()
            .take(usable.min(addr.sun_path.len()))
            .map(|byte| *byte as u8)
            .collect();
        let name = match name.split_first() {
            Some((0, rest)) => rest.to_vec(),
            _ => name,
        };
        let name: Vec<u8> = name.into_iter().take_while(|byte| *byte != 0).collect();
        Some(String::from_utf8_lossy(&name).into_owned())
    }
}

/// Whether `number` is a syscall a healthy UI thread waits in.
///
/// Only the `epoll` family: that is what calloop/winit's event loop parks in
/// (`epoll_pwait` on a kernel without `epoll_pwait2` support, `epoll_pwait2`
/// otherwise; `epoll_wait` is the plain form).
///
/// **Not** `poll`/`ppoll`. libxcb waits for an X reply in `poll(fd, 1, -1)`,
/// which glibc maps onto `ppoll` on aarch64 - the exact syscall the field
/// freeze was parked in. Listing it here is what made the previous watchdog
/// silently ignore every real freeze.
#[cfg(all(test, target_os = "linux"))]
fn is_event_loop(number: i64) -> bool {
    is_event_loop_in(ARCH, number)
}

/// Whether `number` is an event-loop wait in `table`. Separate from the table
/// lookup so every table can be checked from one test.
fn is_event_loop_in(table: &ArchTable, number: i64) -> bool {
    table.event_loop.contains(&number)
}

/// The syscall numbers this build's architecture uses.
///
/// Plain data rather than a `cfg`-gated `match`, because **both** field bugs
/// lived in these numbers and a test that only compiles the running machine's
/// table cannot catch the other one:
///
/// * `poll` was listed as the event loop. It is not - libxcb waits for an X
///   reply in exactly that call, so every real freeze was silent.
/// * `epoll_pwait` was missing. A healthy minimised window parks there, so
///   x86_64 wrote a false report every couple of seconds.
///
/// With the table as data, `the_event_loop_table_is_right_on_every_architecture`
/// checks both tables on whatever machine runs the tests.
#[derive(Clone, Copy, Debug)]
struct ArchTable {
    /// `epoll_wait` / `epoll_pwait` / `epoll_pwait2` for this build.
    event_loop: &'static [i64],
    /// The `poll`-family waits libxcb (or XIM) parks in.
    wait_on_x: &'static [i64],
    /// The plain `poll`, if this architecture has one.
    plain_poll: Option<i64>,
}

/// x86_64: `poll`=7, `ppoll`=271, `epoll_wait`=232, `epoll_pwait`=281,
/// `epoll_pwait2`=441.
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
const X86_64: ArchTable = ArchTable {
    event_loop: &[232, 281, 441],
    wait_on_x: &[7, 271],
    plain_poll: Some(7),
};

/// aarch64: `epoll_pwait`=22, `ppoll`=73, `epoll_pwait2`=441. No plain `poll`:
/// glibc maps it onto `ppoll`.
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "aarch64")),
    allow(dead_code)
)]
const AARCH64: ArchTable = ArchTable {
    event_loop: &[22, 441],
    wait_on_x: &[73],
    plain_poll: None,
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ARCH: &ArchTable = &X86_64;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const ARCH: &ArchTable = &AARCH64;
/// Everywhere else `/proc/<tid>/syscall` is not read, so an empty table keeps
/// the module compiling without claiming anything.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
const ARCH: &ArchTable = &ArchTable {
    event_loop: &[],
    wait_on_x: &[],
    plain_poll: None,
};

/// Whether a poll-family timeout argument means "wait for ever".
///
/// `poll` passes an `int` and -1 means forever; `ppoll` passes a `timespec`
/// pointer and NULL means forever. The two are indistinguishable once the
/// register is printed as a number, so which convention applies has to come
/// from the syscall number.
///
/// The `-1` is an `int`, but the kernel prints the whole register and glibc
/// sign-extends it: x86_64 reports `0xffffffffffffffff`, not `0xffffffff`.
/// Comparing the full 64-bit value - or parsing it as `i64` - read every
/// infinite wait as "has a timeout", which is the exact misreading this
/// watchdog exists to fix. Only the low 32 bits of a plain `poll` timeout are
/// meaningful.
///
/// Takes the convention as an argument rather than asking [`ARCH`], so both
/// encodings are testable on either architecture.
fn poll_waits_forever(plain_poll: bool, timeout: u64) -> bool {
    if plain_poll {
        (timeout as u32 as i32) == -1
    } else {
        // A null pointer. `0` is how every printed form spells it.
        timeout == 0
    }
}

/// Whether `number` is a poll-family wait in `table`.
fn is_wait_on_x_in(table: &ArchTable, number: i64) -> bool {
    table.wait_on_x.contains(&number)
}

#[cfg(target_os = "linux")]
enum ProbeSlot {
    Idle,
    Running(Instant),
    Retired(Instant, std::process::Child),
}

#[cfg(target_os = "linux")]
type ProbeSlots = std::sync::Mutex<[ProbeSlot; 2]>;

#[cfg(target_os = "linux")]
fn reserve_probe(slots: &ProbeSlots, now: Instant, cooldown: Duration) -> Option<usize> {
    let mut slots = slots.try_lock().ok()?;
    for slot in slots.iter_mut() {
        if let ProbeSlot::Retired(_, child) = slot {
            if reaped(child) {
                *slot = ProbeSlot::Idle;
            }
        }
    }
    if slots.iter().any(|slot| match slot {
        ProbeSlot::Running(start) | ProbeSlot::Retired(start, _) => {
            now.saturating_duration_since(*start) < cooldown
        }
        ProbeSlot::Idle => false,
    }) {
        return None;
    }
    let index = slots
        .iter()
        .position(|slot| matches!(slot, ProbeSlot::Idle))?;
    slots[index] = ProbeSlot::Running(now);
    Some(index)
}

/// Try a fresh X connection and one round trip.
///
/// This is the test that separates "this client's connection is wedged from
/// 'the server is not serving anyone". A new connection that answers means a
/// restart can help; one that does not means the server is stalled (a grab, a
/// locked screen) and a restart would only lose the layout.
#[cfg(target_os = "linux")]
pub(crate) fn probe_x_server() -> bool {
    static SLOTS: ProbeSlots = std::sync::Mutex::new([ProbeSlot::Idle, ProbeSlot::Idle]);
    single_probe(&SLOTS, PROBE_LIMIT, || {
        let mut command = std::process::Command::new("/proc/self/exe");
        run_x_probe(command.arg("--probe-x-server"), PROBE_LIMIT)
    })
}

#[cfg(target_os = "linux")]
fn single_probe(
    slots: &'static ProbeSlots,
    limit: Duration,
    probe: impl FnOnce() -> Result<bool, std::process::Child> + Send + std::panic::UnwindSafe + 'static,
) -> bool {
    let Some(index) = reserve_probe(slots, Instant::now(), Duration::from_secs(60)) else {
        return false;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("myterm-x-probe".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(probe).unwrap_or(Ok(false));
            let answered = matches!(result, Ok(true));
            slots.lock().unwrap_or_else(|err| err.into_inner())[index] = match result {
                Ok(_) => ProbeSlot::Idle,
                Err(child) => ProbeSlot::Retired(Instant::now(), child),
            };
            let _ = tx.send(answered);
        });
    if spawned.is_err() {
        slots.lock().unwrap_or_else(|err| err.into_inner())[index] = ProbeSlot::Idle;
        return false;
    }
    rx.recv_timeout(limit).unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn probe_x_server() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn run_x_probe(
    command: &mut std::process::Command,
    limit: Duration,
) -> Result<bool, std::process::Child> {
    use std::process::Stdio;
    let deadline = Instant::now() + limit;
    let Ok(mut child) = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Ok(false);
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                if !reap_bounded(&mut child, Duration::from_millis(500)) {
                    return Err(child);
                }
                return Ok(false);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub fn probe_x_server_once() -> bool {
    use x11rb::protocol::xproto::ConnectionExt;
    unsafe { libc::alarm(5) };
    let Ok((conn, _screen)) = x11rb::rust_connection::RustConnection::connect(None) else {
        return false;
    };
    // `GetInputFocus` is a single synchronous round trip with no side effects.
    conn.get_input_focus()
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some()
}

/// How many abandoned I/O helpers may be outstanding at once per ledger.
///
/// Each one is a thread parked in a `read`/`sync_all` on the disk that wedged
/// the UI in the first place, so they cannot be cancelled - only waited out.
/// Without a ceiling a hung settings directory added one thread per watchdog
/// tick, and this is the layer whose whole job is to recover from that state.
const MAX_ABANDONED_IO: usize = 4;

/// The dump watcher has its own ledger: a request read that hangs must not
/// consume the slots the restart path needs to write its cross-process budget.
const MAX_DUMP_IO: usize = 2;

/// Restart-history writes get their own single slot. A hung report or layout
/// write must not make the on-disk restart ceiling unreachable.
const MAX_CRITICAL_IO: usize = 1;

/// One pool's abandoned helpers and how many reservations are in use.
struct Ledger {
    abandoned: Vec<std::thread::JoinHandle<()>>,
    active: usize,
}

impl Ledger {
    const fn new() -> Self {
        Self {
            abandoned: Vec::new(),
            active: 0,
        }
    }
}

static ABANDONED: std::sync::Mutex<Ledger> = std::sync::Mutex::new(Ledger::new());
static DUMP_ABANDONED: std::sync::Mutex<Ledger> = std::sync::Mutex::new(Ledger::new());
static CRITICAL_ABANDONED: std::sync::Mutex<Ledger> = std::sync::Mutex::new(Ledger::new());

/// Run file work that must finish before a restart, giving up after `limit`.
///
/// The restart path writes two files and then `execv`s. On the disk that made
/// the UI freeze in the first place - a failing drive, a hung network mount -
/// a write or its `sync_all` can block for minutes, which would trade a
/// recoverable freeze for an unrecoverable hang. The layout is a convenience:
/// losing it costs the user their tab arrangement, while not restarting costs
/// them every session.
fn bounded<F: FnOnce() -> T + Send + 'static, T: Send + 'static>(
    limit: Duration,
    work: F,
) -> Option<T> {
    bounded_with(limit, work, &ABANDONED, MAX_ABANDONED_IO)
}

/// Bounded work for the dump watcher, with a separate ledger.
fn bounded_dump<F: FnOnce() -> T + Send + 'static, T: Send + 'static>(
    limit: Duration,
    work: F,
) -> Option<T> {
    bounded_with(limit, work, &DUMP_ABANDONED, MAX_DUMP_IO)
}

/// Bounded work for the restart-history write, with a separate ledger.
fn bounded_critical<F: FnOnce() -> T + Send + 'static, T: Send + 'static>(
    limit: Duration,
    work: F,
) -> Option<T> {
    bounded_with(limit, work, &CRITICAL_ABANDONED, MAX_CRITICAL_IO)
}

/// [`bounded`] with an explicit ledger, so tests can exercise the ceiling
/// without a parallel test's work being refused by a global one.
fn bounded_with<F: FnOnce() -> T + Send + 'static, T: Send + 'static>(
    limit: Duration,
    work: F,
    ledger: &std::sync::Mutex<Ledger>,
    max: usize,
) -> Option<T> {
    // Reap finished helpers and reserve a slot in one critical section. The
    // check-then-spawn was not atomic: concurrent callers could all observe a
    // free slot and exceed the ceiling.
    {
        let mut ledger = ledger.lock().unwrap_or_else(|err| err.into_inner());
        let before = ledger.abandoned.len();
        ledger
            .abandoned
            .retain(|handle| !handle.is_finished());
        let finished = before.saturating_sub(ledger.abandoned.len());
        ledger.active = ledger.active.saturating_sub(finished);
        if ledger.active >= max {
            let active = ledger.active;
            // Do not log while holding the ledger: a blocked stderr pipe would
            // then freeze the recovery path that is trying to get past it.
            drop(ledger);
            log::warn!(
                "{active} recovery I/O helpers are still stuck; not starting another"
            );
            return None;
        }
        ledger.active += 1;
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("myterm-recover-io".into())
        .spawn(move || {
            let _ = tx.send(work());
        });
    let handle = match spawned {
        Ok(handle) => handle,
        Err(_) => {
            release_io_slot(ledger);
            return None;
        }
    };
    match rx.recv_timeout(limit) {
        Ok(value) => {
            // The helper is done; join it so it does not linger as a zombie.
            let _ = handle.join();
            release_io_slot(ledger);
            Some(value)
        }
        Err(_) => {
            // A thread cannot be killed, so this one is abandoned - but it is
            // remembered, so the next call can reap it or refuse to add more.
            log::warn!("a recovery I/O helper outlived its {limit:?} deadline");
            ledger
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .abandoned
                .push(handle);
            None
        }
    }
}

fn release_io_slot(ledger: &std::sync::Mutex<Ledger>) {
    let mut ledger = ledger.lock().unwrap_or_else(|err| err.into_inner());
    ledger.active = ledger.active.saturating_sub(1);
}

/// Whether a stall that automatic recovery cannot fix should leave a core.
///
/// On by default because the field report asked for one; `MYTERM_CORE_ON_STALL=0`
/// keeps the process alive for an operator who wants to attach a debugger.
fn core_on_stall() -> bool {
    match std::env::var("MYTERM_CORE_ON_STALL") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}

/// A file-name-safe stamp for the report.
fn file_stamp() -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    // Seconds alone collided when the startup guard and the watcher wrote in
    // the same second: both staged `.stall-<sec>-<pid>.part`, and one truncated
    // the other. Nanoseconds keep simultaneous reports distinct.
    format!("{}-{}", now.as_secs(), now.subsec_nanos())
}

/// Where a report goes. `MYTERM_HOME` first, so a test instance writes into
/// its own sandbox instead of the user's home.
pub(crate) fn report_dir() -> std::path::PathBuf {
    recovery::crash_dir()
}

/// Write one report, and return where it went.
///
/// Every section is best-effort: `/proc` entries can vanish between listing and
/// reading, and a permission problem on one file must not lose the others.
/// The report, with the restart decision spelled out.
///
/// `loop_guard` matters to whoever reads this: when a restart was refused
/// because too many have already happened, the window will stay frozen, and
/// the report is the only place that can say so - the UI it belongs to is the
/// thing that is not drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReportKind {
    /// The ordinary watchdog noticed a stalled UI.
    Stall,
    /// No first frame appeared before the startup deadline.
    Startup,
    /// `myterm --dump-state` left a request file; the UI may be healthy.
    Requested,
}

fn write_report_with(
    uptime: Duration,
    class: Class,
    probe: Option<bool>,
    loop_guard: bool,
    kind: ReportKind,
) -> Option<std::path::PathBuf> {
    let dir = report_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let stamp = file_stamp();
    let path = dir.join(format!("stall-{stamp}-{}.txt", std::process::id()));
    // Written beside the target and renamed into place. The report is produced
    // on a deadline-bounded helper thread, so a restart can outlive this write;
    // a reader must then find either the whole file or nothing, never half of
    // one that looks complete.
    let staged = dir.join(format!(".stall-{stamp}-{}.part", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Reports carry dmesg and Xorg tails; they are for the owner, not the
        // whole machine.
        options.mode(0o600);
    }
    let mut file = options.open(&staged).ok()?;

    let pid = std::process::id();
    let intro = match kind {
        ReportKind::Stall => format!(
            "The UI thread has not drawn a frame for over {} seconds.",
            STALL.as_secs()
        ),
        ReportKind::Startup => format!(
            "The application has not drawn its first frame within {} seconds.",
            STARTUP_DEADLINE.as_secs()
        ),
        ReportKind::Requested => "A state dump was requested with `myterm --dump-state`.".into(),
    };
    let _ = writeln!(
        file,
        "myterm UI stall report\n\
         ======================\n\
         pid: {pid}\n\
         version: {}\n\
         build: {}\n\
         commit: {}\n\
         uptime: {}s\n\
         time: {}\n\
         \n\
         {intro}\n\
         diagnosis: {}\n\
         fresh X connection: {}\n\
         \n\
         The process is alive and its connections are untouched: a compositor\n\
         keeps showing the last frame, so a screenshot cannot tell this state\n\
         from a working window.\n",
        crate::config::APP_VERSION,
        crate::config::APP_BUILD,
        crate::config::APP_COMMIT,
        uptime.as_secs(),
        crate::util::clock_time(SystemTime::now()),
        class.label(),
        match probe {
            Some(true) => "answered",
            Some(false) => "did not answer",
            None => "not tried",
        },
    );
    if loop_guard {
        let _ = writeln!(
            file,
            "\nA restart was NOT attempted: {} automatic restarts have already happened in\n\
             the last {} minutes, so the limit is reached. The window will stay frozen\n\
             until you close it by hand. Send this report and the one before it.\n",
            recovery::RESTART_LIMIT,
            recovery::RESTART_WINDOW.as_secs() / 60,
        );
    }

    // Which thread is the UI one. On Linux the main thread is the process id.
    let _ = writeln!(file, "\n== threads ==");
    if let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        let mut ids: Vec<String> = entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        ids.sort_by_key(|id| id.parse::<u32>().unwrap_or(0));
        for id in ids {
            let comm = std::fs::read_to_string(format!("/proc/{pid}/task/{id}/comm"))
                .unwrap_or_default()
                .trim()
                .to_string();
            let state = std::fs::read_to_string(format!("/proc/{pid}/task/{id}/stat"))
                .ok()
                .and_then(|line| {
                    // The state letter is the third field, after the name in
                    // parentheses - which may itself contain spaces.
                    let after = line.rsplit_once(") ")?.1;
                    after.split_whitespace().next().map(str::to_string)
                })
                .unwrap_or_default();
            let wchan = std::fs::read_to_string(format!("/proc/{pid}/task/{id}/wchan"))
                .unwrap_or_default()
                .trim()
                .to_string();
            let _ = writeln!(file, "{id:>8}  {state:<3} {comm}  [{wchan}]");
        }
    }

    let _ = writeln!(file, "\n== main thread ==");
    // The raw line plus what it means. A bare "73 0x... 0x1 0x0 ..." says
    // nothing without the table, and the reader of a report is usually not in
    // a position to look one up.
    match sample_main_thread() {
        Some(sample) => {
            let _ = writeln!(
                file,
                "parsed: {} [{}]",
                sample.class.label(),
                match sample.class {
                    Class::WaitingOnX {
                        fd: Some(fd),
                        confirmed,
                    } => format!(
                        "fd={fd} ({})",
                        if confirmed {
                            "this process's X connection"
                        } else {
                            "not the X connection - not cut"
                        }
                    ),
                    Class::Blocked { syscall } => format!("syscall {syscall}"),
                    _ => String::new(),
                }
            );
        }
        None => {
            let _ = writeln!(file, "parsed: unavailable");
        }
    }
    for (label, path) in [
        ("syscall", format!("/proc/{pid}/syscall")),
        ("wchan", format!("/proc/{pid}/wchan")),
        ("status", format!("/proc/{pid}/status")),
    ] {
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let _ = writeln!(file, "-- {label} --\n{text}");
            }
            Err(err) => {
                let _ = writeln!(file, "-- {label} -- unreadable: {err}");
            }
        }
    }

    // The userspace stack is the one thing `/proc/<pid>/syscall` cannot give:
    // which line of winit or eframe issued the request that never came back.
    let _ = writeln!(file, "\n== main thread stack ==");
    match capture_main_thread_stack() {
        Some(frames) if !frames.is_empty() => {
            let _ = writeln!(
                file,
                "raw return addresses, newest call last. Symbolise with\n\
                 `addr2line -f -C -e /usr/bin/myterm --debug-file=myterm.debug <address>`\n\
                 or `eu-addr2line`, against the same build (the release build carries\n\
                 line tables and the .deb ships myterm.debug).\n"
            );
            for frame in frames {
                let _ = writeln!(file, "{frame:#x}");
            }
            // The executable's load address is random per process, so a bare
            // address cannot be mapped back to `file:line` without knowing
            // which segment it fell in. The map lines for this binary are the
            // smallest thing that makes the report self-contained.
            let _ = writeln!(
                file,
                "\n-- /proc/self/maps (this executable) --\n{}",
                executable_maps()
            );
        }
        _ => {
            let _ = writeln!(file, "unavailable (no signal handler installed?)");
        }
    }

    // The X socket this process owns, not every X socket on the machine.
    let _ = writeln!(file, "\n== X11 connection ==");
    let _ = writeln!(file, "DISPLAY={:?}", std::env::var("DISPLAY"));
    let _ = writeln!(file, "XMODIFIERS={:?}", std::env::var("XMODIFIERS"));
    for (label, value) in startup_facts() {
        let _ = writeln!(file, "{label}: {value}");
    }
    #[cfg(target_os = "linux")]
    let _ = writeln!(
        file,
        "last bounded X11 reply timeout (seq, type, wait): {:?}",
        winit::platform::x11::last_reply_timeout()
    );
    match our_x_socket_fds() {
        fds if fds.is_empty() => {
            let _ = writeln!(file, "no X socket fd could be identified");
        }
        fds => {
            for fd in fds {
                #[cfg(unix)]
                let peer = peer_path(fd).unwrap_or_default();
                #[cfg(not(unix))]
                let peer = String::new();
                let local = std::fs::read_link(format!("/proc/self/fd/{fd}"))
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|_| format!("socket:[?]"));
                let _ = writeln!(file, "fd {fd}  peer {peer}  {local}");
                #[cfg(target_os = "linux")]
                if let Some(inode) = local
                    .strip_prefix("socket:[")
                    .and_then(|value| value.strip_suffix(']'))
                {
                    use std::io::Read;
                    let mut rows = String::new();
                    if let Ok(sockets) = std::fs::File::open("/proc/net/unix") {
                        let _ = sockets.take(1024 * 1024).read_to_string(&mut rows);
                        if let Some(row) = rows
                            .lines()
                            .find(|row| row.split_whitespace().nth(6) == Some(inode))
                        {
                            let _ = writeln!(file, "unix: {row}");
                        }
                    }
                }
            }
        }
    }

    // The input method is the other process the UI thread can wait on forever.
    let _ = writeln!(file, "\n== input method ==");
    #[cfg(target_os = "linux")]
    {
        let helper = run_bounded(
            "pgrep",
            &["-P", &pid.to_string(), "-f", "--", "--xim-helper"],
            Duration::from_secs(2),
        );
        if let Some(helper) = helper.ok().and_then(|out| out.trim().parse::<u32>().ok()) {
            let _ = writeln!(file, "xim helper pid {helper}");
            for field in ["syscall", "wchan", "status"] {
                if let Ok(text) = std::fs::read_to_string(format!("/proc/{helper}/{field}")) {
                    let _ = writeln!(file, "helper {field}: {text}");
                }
            }
        } else {
            let _ = writeln!(file, "xim helper: unavailable");
        }
    }
    for name in ["fcitx", "fcitx5", "sogouImeService", "ibus-daemon"] {
        match process_state(name) {
            Some(state) => {
                let _ = writeln!(file, "{name}: {state}");
            }
            None => {
                let _ = writeln!(file, "{name}: not running");
            }
        }
    }

    // The graphics driver is the prime suspect for a client the server stops
    // serving, so keep the last lines of the two logs that would show it.
    let _ = writeln!(file, "\n== kernel / Xorg log tails ==");
    let _ = writeln!(
        file,
        "-- dmesg --\n{}",
        tail_command("dmesg", &["--ctime"], 40)
    );
    for log in [
        "/var/log/Xorg.0.log",
        "/var/log/Xorg.1.log",
        "/var/log/Xorg.99.log",
    ] {
        // Bounded, for the same reason as `dmesg`: a log on a sick disk or a
        // network mount must not hold up the thread that is about to restart
        // the process. Only this process's own housekeeping is skipped on
        // timeout, and the report says so.
        match run_bounded("tail", &["-n", "40", "--", log], Duration::from_secs(2)) {
            Ok(text) => {
                let _ = writeln!(file, "-- {log} (last 40 lines) --\n{text}");
            }
            Err(err) => {
                let _ = writeln!(file, "-- {log} -- unavailable: {err}");
            }
        }
    }

    let _ = writeln!(
        file,
        "\n== what to send ==\n\
         Send this file with `myterm.debug` for the same build if it is available:\n\
         it maps the stack above to file and line.\n"
    );
    file.flush().ok()?;
    drop(file);
    std::fs::rename(&staged, &path).ok()?;
    Some(path)
}

/// The `/proc/self/maps` lines for this executable.
///
/// A PIE binary is loaded at a random address, so the raw return addresses in
/// the stack section only become `file:line` once the reader knows which
/// segment they point into. Filtered to this binary to keep the report
/// readable - the rest of the maps (libraries, heap, stack) is noise for this
/// purpose.
fn executable_maps() -> String {
    use std::fmt::Write as _;
    let path = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    let mut out = String::new();
    for line in maps.lines() {
        if line.contains(&path) {
            let _ = writeln!(out, "{line}");
        }
    }
    if out.is_empty() {
        out.push_str("(not found; symbolise with the same build's unfiltered maps)");
    }
    out
}

/// Facts gathered once at startup, so the report does not have to query a
/// possibly-wedged server while the window is frozen.
static STARTUP_FACTS: std::sync::Mutex<Vec<(&'static str, String)>> =
    std::sync::Mutex::new(Vec::new());

/// Add one startup fact. Later facts replace earlier ones of the same name.
pub fn record_fact(label: &'static str, value: impl Into<String>) {
    let value = value.into();
    if value.trim().is_empty() {
        return;
    }
    let mut facts = STARTUP_FACTS.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(slot) = facts.iter_mut().find(|(name, _)| *name == label) {
        slot.1 = value;
    } else {
        facts.push((label, value));
    }
}

/// Record what the machine looked like when the window opened.
///
/// Called once as the window is created. The queries themselves run on a
/// helper thread: `.reply()` has no deadline, and a server that stops serving
/// this client would otherwise keep the first frame from ever being drawn.
/// A thread stuck in that call is one leak, not a frozen window.
pub fn record_startup_facts() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if let Err(err) = std::thread::Builder::new()
            .name("myterm-startup-facts".into())
            .spawn(record_startup_facts_blocking)
        {
            log::warn!("could not start the startup-facts thread: {err}");
        }
    });
}

fn record_startup_facts_blocking() {
    record_fact(
        "session",
        std::env::var("XDG_SESSION_TYPE").unwrap_or_default(),
    );
    record_fact(
        "desktop",
        std::env::var("XDG_CURRENT_DESKTOP")
            .or_else(|_| std::env::var("DESKTOP_SESSION"))
            .unwrap_or_default(),
    );
    #[cfg(target_os = "linux")]
    if let Ok(display) = std::env::var("DISPLAY") {
        if let Ok((conn, screen)) = x11rb::rust_connection::RustConnection::connect(Some(&display))
        {
            use x11rb::connection::Connection;
            use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
            let setup = conn.setup();
            record_fact("x screen", format!("{screen}"));
            record_fact("x screens", format!("{}", setup.roots.len()));
            if let Some(root) = setup.roots.get(screen as usize) {
                record_fact(
                    "x size",
                    format!("{}x{}", root.width_in_pixels, root.height_in_pixels),
                );
                // Monitor count and layout, from RandR. A freeze on the field
                // machine happened with three monitors of three sizes, and a
                // monitor hotplug is one of the events that makes winit issue
                // a burst of synchronous RandR queries - so the layout at
                // startup is exactly the context a future report needs.
                let randr = (|| {
                    use x11rb::protocol::randr::ConnectionExt as _;
                    let version = conn.randr_query_version(1, 6).ok()?.reply().ok()?;
                    let resources = conn
                        .randr_get_screen_resources_current(root.root)
                        .ok()?
                        .reply()
                        .ok()?;
                    let mut described = Vec::new();
                    for output in resources.outputs.iter().take(8) {
                        let Ok(cookie) =
                            conn.randr_get_output_info(*output, resources.config_timestamp)
                        else {
                            continue;
                        };
                        let Ok(info) = cookie.reply() else {
                            continue;
                        };
                        if info.connection != x11rb::protocol::randr::Connection::CONNECTED {
                            continue;
                        }
                        // The size lives on the CRTC, not the output.
                        let size = {
                            let crtc_info = if info.crtc == 0 {
                                None
                            } else {
                                conn.randr_get_crtc_info(info.crtc, resources.config_timestamp)
                                    .ok()
                                    .and_then(|cookie| cookie.reply().ok())
                            };
                            crtc_info
                                .map(|crtc| format!("{}x{}", crtc.width, crtc.height))
                                .unwrap_or_else(|| "?".into())
                        };
                        described.push(format!(
                            "{} {size}",
                            if info.name.is_empty() {
                                format!("#{output}")
                            } else {
                                String::from_utf8_lossy(&info.name).into_owned()
                            },
                        ));
                    }
                    Some(format!(
                        "{} (RandR {}.{}): {}",
                        described.len(),
                        version.major_version,
                        version.minor_version,
                        described.join(", ")
                    ))
                })();
                if let Some(randr) = randr {
                    record_fact("monitors", randr);
                }
                // The window manager's name, through the ICCCM check window.
                let wm_name = (|| {
                    let atom = |name: &[u8]| -> Option<u32> {
                        conn.intern_atom(false, name)
                            .ok()
                            .and_then(|cookie| cookie.reply().ok())
                            .map(|reply| reply.atom)
                    };
                    let check = atom(b"_NET_SUPPORTING_WM_CHECK")?;
                    let check = conn
                        .get_property(false, root.root, check, AtomEnum::WINDOW, 0, 1)
                        .ok()?
                        .reply()
                        .ok()?;
                    let window = check.value32()?.next()?;
                    let name = conn
                        .get_property(false, window, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 64)
                        .ok()?
                        .reply()
                        .ok()?;
                    Some(String::from_utf8_lossy(&name.value).into_owned())
                })();
                if let Some(name) = wm_name {
                    record_fact("window manager", name);
                }
            }
        }
    }
}

fn startup_facts() -> Vec<(&'static str, String)> {
    STARTUP_FACTS
        .lock()
        .map(|facts| facts.clone())
        .unwrap_or_default()
}

/// This process's open X connections.
fn our_x_socket_fds() -> Vec<i32> {
    let mut fds = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(fd) = name.parse::<i32>() else {
                continue;
            };
            if is_our_x_socket(fd) {
                fds.push(fd);
            }
        }
    }
    fds.sort();
    fds
}

fn process_state(name: &str) -> Option<String> {
    let text = run_bounded("pgrep", &["-a", name], Duration::from_secs(2)).ok()?;
    let pids: Vec<&str> = text
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    if pids.is_empty() {
        return None;
    }
    let mut described = Vec::new();
    for pid in pids.iter().take(4) {
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|line| {
                line.rsplit_once(") ")?
                    .1
                    .split_whitespace()
                    .next()
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let wchan = std::fs::read_to_string(format!("/proc/{pid}/wchan"))
            .unwrap_or_default()
            .trim()
            .to_string();
        described.push(format!("pid {pid} state {state} wchan {wchan}"));
    }
    Some(described.join("; "))
}

/// Run a command and collect its stdout, giving up after a short deadline.
///
/// **Never `output()` unbounded.** These commands run on the watchdog thread
/// while the window is frozen, and the reason it is frozen may be a sick disk
/// or a stuck kernel log reader - `dmesg` on exactly that machine can sit for
/// minutes. An unbounded diagnostic would then block the thread that writes
/// the report *and* performs the restart: the diagnostic would cost the
/// recovery. A child that misses the deadline is killed and reported as
/// unfinished.
fn run_bounded(command: &str, args: &[&str], limit: Duration) -> Result<String, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| err.to_string())?;
    // Read on a helper thread so the deadline holds even if the child fills
    // the pipe slowly; the reader is dropped (and the pipe closed) on timeout.
    let mut stdout = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::Builder::new()
        .name(format!("myterm-{command}"))
        .spawn(move || {
            let mut text = String::new();
            if let Some(stdout) = stdout.as_mut() {
                let _ = stdout.read_to_string(&mut text);
            }
            let _ = tx.send(text);
        });
    if reader.is_err() {
        let _ = child.kill();
        reap_bounded(&mut child, Duration::from_millis(500));
        return Err("could not start a reader".into());
    }
    match rx.recv_timeout(limit) {
        Ok(text) => {
            // Reap it; a command that closed its stdout but hangs on exit is
            // still not our problem.
            reap_bounded(&mut child, Duration::from_millis(200));
            Ok(text)
        }
        Err(_) => {
            let _ = child.kill();
            // `wait()` after `kill()` is unbounded if the child is stuck in
            // uninterruptible I/O. Poll for a bounded while, then leave the
            // corpse to init rather than hang the report path.
            reap_bounded(&mut child, Duration::from_millis(1000));
            Err(format!("no answer within {}s", limit.as_secs()))
        }
    }
}

fn reaped(child: &mut std::process::Child) -> bool {
    match child.try_wait() {
        Ok(status) => status.is_some(),
        #[cfg(unix)]
        Err(error) => error.raw_os_error() == Some(libc::ECHILD),
        #[cfg(not(unix))]
        Err(_) => false,
    }
}

fn reap_bounded(child: &mut std::process::Child, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if reaped(child) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn tail_command(command: &str, args: &[&str], lines: usize) -> String {
    match run_bounded(command, args, Duration::from_secs(2)) {
        Ok(text) => {
            let mut tail: Vec<&str> = text.lines().rev().take(lines).collect();
            tail.reverse();
            tail.join("\n")
        }
        Err(err) => format!("unavailable: {err}"),
    }
}

// ---------------------------------------------------------------------------
// The main thread's userspace stack
// ---------------------------------------------------------------------------

/// Deep enough to reach from a `poll` inside libxcb down to the winit event
/// processor and the eframe frame loop.
const STACK_DEPTH: usize = 64;

/// Preallocated buffers. The handler must not allocate: `backtrace()` is
/// fine in practice but the result is copied here, and the signal handler
/// only ever writes into these.
#[cfg(target_os = "linux")]
/// Frames written by the signal handler.
///
/// Atomics rather than `static mut`: the writer runs in a signal handler on
/// another thread while the watchdog reads this, which is exactly the sharing
/// `static mut` cannot express. `STACK_LEN` is published last, so a non-zero
/// length always means a complete frame list.
static STACK_PC: [AtomicUsize; STACK_DEPTH] = [const { AtomicUsize::new(0) }; STACK_DEPTH];
#[cfg(target_os = "linux")]
static STACK_LEN: AtomicU64 = AtomicU64::new(0);
static STACK_READY: AtomicBool = AtomicBool::new(false);

/// Install the SIGRTMIN handler that dumps the main thread's stack on demand.
///
/// Called once from `main`. The handler is async-signal-safe (`backtrace()`
/// into a preallocated array), and `SA_RESTART` makes the interrupted
/// `poll` resume where it left off, so asking for a stack twice does not
/// disturb the freeze being diagnosed.
pub fn install_stack_probe() {
    #[cfg(target_os = "linux")]
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = stack_signal as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        let signal = libc::SIGRTMIN();
        let installed = libc::sigaction(signal, &action, std::ptr::null_mut()) == 0;
        if !installed {
            log::warn!("could not install the stall stack probe");
            return;
        }
        // Warm the unwinder now: the first `backtrace()` in a process loads
        // libgcc's unwinder, which is not something to do inside a signal
        // handler on a server that is not answering.
        let mut warm = [0usize; 8];
        let count = libc::backtrace(warm.as_mut_ptr() as *mut *mut libc::c_void, 8);
        STACK_READY.store(count > 0, Ordering::SeqCst);
    }
}

#[cfg(target_os = "linux")]
unsafe extern "C" fn stack_signal(_signal: libc::c_int) {
    // `backtrace` is not strictly async-signal-safe: the first call in a
    // process loads the unwinder and may allocate. `install_stack_probe` calls
    // it once at startup for exactly that reason, so the one in this handler
    // reuses an already-loaded unwinder. That is a deliberate, documented
    // trade: the alternative is having no userspace stack at all in the one
    // report that matters. It runs in a thread that is already parked, and a
    // second fault here would only lose the stack, not the process.
    let mut frames = [std::ptr::null_mut::<libc::c_void>(); STACK_DEPTH];
    let count = libc::backtrace(frames.as_mut_ptr(), STACK_DEPTH as libc::c_int);
    let count = count.max(0) as usize;
    for (index, frame) in frames.iter().take(count).enumerate() {
        STACK_PC[index].store(*frame as usize, Ordering::Release);
    }
    // Release: every frame above must be visible before the length that
    // announces them. The reader pairs with an acquire load.
    STACK_LEN.store(count as u64, Ordering::Release);
}

/// Ask the main thread for its stack and return the raw return addresses.
fn capture_main_thread_stack() -> Option<Vec<usize>> {
    #[cfg(target_os = "linux")]
    unsafe {
        if !STACK_READY.load(Ordering::SeqCst) {
            return None;
        }
        STACK_LEN.store(0, Ordering::SeqCst);
        let pid = std::process::id() as i32;
        let signal = libc::SIGRTMIN();
        if libc::syscall(libc::SYS_tgkill, pid, pid, signal) != 0 {
            return None;
        }
        // The handler runs in the parked thread the moment it is scheduled;
        // a second is far more than enough for a thread that is runnable.
        let deadline = Instant::now() + Duration::from_secs(1);
        while STACK_LEN.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let count = STACK_LEN.load(Ordering::Acquire) as usize;
        if count == 0 {
            return None;
        }
        Some(
            (0..count.min(STACK_DEPTH))
                .map(|index| STACK_PC[index].load(Ordering::Acquire))
                .collect(),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// `MYTERM_HOME` is process-wide; the report tests must not interleave,
    /// and the recovery tests write through the same variable.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::TEST_ENV
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    /// The counter only ever moves forward, and the watcher sees every frame.
    #[test]
    fn beats_are_counted() {
        let beat = Heartbeat::default();
        assert_eq!(beat.frames(), 0);
        for expected in 1..=5 {
            beat.beat();
            assert_eq!(beat.frames(), expected);
        }
    }

    /// The stall threshold is far longer than a slow frame, so a resize storm
    /// or a big paste does not write a report.
    #[test]
    fn the_stall_threshold_is_not_a_frame_budget() {
        assert!(
            STALL >= Duration::from_secs(5),
            "a false alarm writes a file"
        );
        assert!(
            STALL <= Duration::from_secs(30),
            "a real hang would take too long"
        );
        assert!(POLL < STALL);
    }

    /// A modal dialog silences the watchdog and say so exactly once.
    #[test]
    fn the_modal_guard_counts_and_releases() {
        let beat = Heartbeat::default();
        assert_eq!(beat.modal_count(), 0);
        {
            let _guard = beat.modal();
            assert_eq!(beat.modal_count(), 1);
            {
                let _nested = beat.modal();
                assert_eq!(beat.modal_count(), 2);
            }
            assert_eq!(beat.modal_count(), 1);
        }
        assert_eq!(beat.modal_count(), 0);
    }

    /// Both architecture tables, checked on whatever machine runs this.
    ///
    /// The two watchdog bugs this project actually shipped were both table
    /// errors, and a `cfg`-gated test can only ever see one table. These
    /// assertions run everywhere, so a change to either entry is caught by
    /// `cargo test` on any machine - not only on the architecture that
    /// happens to be affected.
    #[test]
    fn the_event_loop_table_is_right_on_every_architecture() {
        for (name, table, poll, ppoll) in [
            ("x86_64", &X86_64, Some(7i64), Some(271i64)),
            ("aarch64", &AARCH64, None, Some(73)),
        ] {
            // The event loop is the epoll family only.
            assert!(
                is_event_loop_in(table, 441),
                "{name}: epoll_pwait2 must be the event loop"
            );
            // `poll`/`ppoll` are libxcb waiting for X, never "idle".
            for number in [poll, ppoll].into_iter().flatten() {
                assert!(
                    !is_event_loop_in(table, number),
                    "{name}: {number} is a poll-family wait, not the event loop"
                );
                assert!(
                    is_wait_on_x_in(table, number),
                    "{name}: {number} must classify as waiting on X"
                );
            }
            // A minimised window parks in epoll_pwait, which must be present.
            let epoll_pwait = if name == "x86_64" { 281 } else { 22 };
            assert!(
                is_event_loop_in(table, epoll_pwait),
                "{name}: epoll_pwait must be the event loop or minimised windows alarm"
            );
            // The plain-`poll` convention follows the table.
            assert_eq!(
                table.plain_poll == Some(7) || table.plain_poll == Some(271),
                poll.is_some(),
                "{name}: only an architecture with plain poll can have its -1 convention"
            );
        }
    }

    /// The event loop is the `epoll` family and nothing else.
    ///
    /// The numbers are not the same on both architectures, and getting it
    /// wrong is silent in both directions: a `poll` listed as the event loop
    /// hides every real freeze (libxcb waits for X replies in exactly that
    /// call), and `epoll_pwait` missing from the list writes a false report
    /// every two seconds for a minimised window.
    #[test]
    fn the_event_loop_syscall_is_architecture_aware() {
        assert!(
            is_event_loop(libc::SYS_epoll_pwait2 as i64),
            "epoll_pwait2 is the event loop on a Linux 5.11+ kernel"
        );

        #[cfg(target_arch = "x86_64")]
        {
            assert!(is_event_loop(libc::SYS_epoll_wait as i64));
            assert!(is_event_loop(libc::SYS_epoll_pwait as i64));
            // The field-freeze syscall, on x86_64.
            assert!(
                !is_event_loop(libc::SYS_poll as i64),
                "poll is libxcb waiting for X"
            );
        }
        #[cfg(target_arch = "aarch64")]
        {
            assert!(is_event_loop(libc::SYS_epoll_pwait as i64));
            // glibc maps `poll` onto `ppoll` here; both are libxcb's wait.
            assert!(
                !is_event_loop(libc::SYS_ppoll as i64),
                "ppoll is libxcb waiting for X"
            );
        }
        // `read`, `futex`, `clock_nanosleep`: healthy too, but not the loop.
        for number in [0i64, 1, 61, 63, 98, 115, 202] {
            assert!(!is_event_loop(number), "{number} is not the event loop");
        }
    }

    /// A parked thread that is not the event loop is stuck; one that moves on
    /// is not, and a healthy idle window is never stuck.
    #[test]
    fn a_parked_thread_is_told_from_a_busy_one() {
        let mut previous = None;
        let Some((class, stuck)) = observe(&mut previous) else {
            // `/proc` unavailable on this machine: nothing to assert.
            return;
        };
        assert!(!stuck, "one observation cannot prove a thread is parked");
        let (class_again, stuck) = observe(&mut previous).expect("a second reading");
        // The test thread is doing the same thing twice, so the pair repeats.
        if class_again == class {
            assert_eq!(stuck, !class.is_healthy(), "{class:?} twice means parked");
        }
    }

    /// The exact shape of the field freeze: `poll(fds, 1, -1)` on the X socket.
    ///
    /// This is a real syscall in a real thread, read through the same
    /// `/proc` path the watchdog uses, so a wrong table cannot pass.
    #[test]
    fn a_poll_with_no_timeout_is_recognised_as_waiting_on_x() {
        use std::os::fd::AsRawFd;
        let (read_end, write_end) = pipe();
        let read_fd = read_end.as_raw_fd();
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // SAFETY: `gettid` takes no arguments and cannot fail.
            let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
            let mut fds = [libc::pollfd {
                fd: read_fd,
                events: libc::POLLIN,
                revents: 0,
            }];
            let _ = tid_tx.send(tid);
            // Blocks until the test closes the write end.
            unsafe { libc::poll(fds.as_mut_ptr(), 1, -1) };
            fds[0].revents
        });
        let tid = tid_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the worker tid");
        // The thread is in `poll` as soon as it has sent the tid; poll until
        // `/proc` agrees, since the scheduler may not have entered the syscall
        // yet on a loaded machine.
        let line = wait_for_syscall(tid, |line| {
            classify_syscall(line, |_| true).class
                == Class::WaitingOnX {
                    fd: Some(read_fd),
                    confirmed: true,
                }
        });
        let sample = classify_syscall(&line, |_| true);
        assert!(
            matches!(sample.class, Class::WaitingOnX { fd: Some(fd), confirmed: true } if fd == read_fd),
            "expected a single-descriptor X wait, got {:?} from {:?}",
            sample.class,
            line
        );
        // Release the worker.
        drop(write_end);
        let _ = worker.join();
        drop(read_end);
    }

    /// A real event loop wait must classify as healthy, not as a stall.
    #[test]
    fn a_real_epoll_wait_is_the_event_loop() {
        let epoll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        assert!(epoll >= 0, "epoll_create1 failed");
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // SAFETY: `gettid` takes no arguments and cannot fail.
            let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
            let _ = tid_tx.send(tid);
            let mut events = [libc::epoll_event { events: 0, u64: 0 }; 4];
            unsafe { libc::epoll_wait(epoll, events.as_mut_ptr(), 4, 500) };
        });
        let tid = tid_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the worker tid");
        let line = wait_for_syscall(tid, |line| {
            matches!(classify_syscall(line, |_| false).class, Class::EventLoop)
        });
        let sample = classify_syscall(&line, |_| false);
        assert!(
            matches!(sample.class, Class::EventLoop),
            "epoll_wait must be the event loop, got {:?} from {:?}",
            sample.class,
            line
        );
        let _ = worker.join();
        unsafe { libc::close(epoll) };
    }

    /// A connected Unix socket must be identified as the X connection, and an
    /// unrelated one must not.
    ///
    /// This is what stands between "waiting for X" and "waiting for anything":
    /// without it the freeze is unconfirmed and nothing is ever restarted.
    #[test]
    fn the_x_connection_is_identified_by_its_peer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("X11-unix");
        std::fs::create_dir_all(&path).unwrap();
        let path = path.join("X99");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        let _server = listener.accept().unwrap();
        assert!(
            is_our_x_socket(std::os::fd::AsRawFd::as_raw_fd(&client)),
            "a socket whose peer is an X11 socket must be recognised"
        );

        let other = dir.path().join("some.sock");
        let listener = std::os::unix::net::UnixListener::bind(&other).unwrap();
        let client = std::os::unix::net::UnixStream::connect(&other).unwrap();
        let _server = listener.accept().unwrap();
        assert!(
            !is_our_x_socket(std::os::fd::AsRawFd::as_raw_fd(&client)),
            "a socket to something that is not X must not be cut"
        );

        // The abstract namespace, which is what Xlib actually connects to when
        // the server offers it: the name starts with a NUL and is *not*
        // NUL-terminated, so a naive `take_while(!= 0)` reads it as empty.
        use std::os::linux::net::SocketAddrExt as _;
        use std::os::unix::net::UnixListener as Listener;
        let name = format!("/tmp/.X11-unix/X{}", std::process::id());
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = Listener::bind_addr(&addr).unwrap();
        let client = std::os::unix::net::UnixStream::connect_addr(&addr).unwrap();
        let _server = listener.accept().unwrap();
        assert!(
            is_our_x_socket(std::os::fd::AsRawFd::as_raw_fd(&client)),
            "an abstract X11 socket must be recognised"
        );
    }

    /// A thread in user space is "busy", and `decide` refuses to restart it.
    #[test]
    fn a_running_thread_is_busy_and_never_restarted() {
        let sample = classify_syscall("running", |_| true);
        assert_eq!(sample.class, Class::Busy);
        assert_eq!(
            recovery::decide(
                Duration::from_secs(600),
                sample.class,
                false,
                Some(true),
                true,
                false
            ),
            recovery::Decision::Report
        );
    }

    /// File work on the restart path is bounded.
    ///
    /// The disk that caused the freeze in the first place is exactly the one
    /// whose writes can hang, and the restart happens after this returns. A
    /// write that never finishes must not become the reason the window never
    /// comes back.
    #[test]
    fn a_stuck_file_write_cannot_block_the_restart() {
        let started = Instant::now();
        let outcome = bounded(Duration::from_millis(200), || {
            std::thread::sleep(Duration::from_secs(30));
            1u8
        });
        let took = started.elapsed();
        assert!(
            outcome.is_none(),
            "a write that never finishes must give up"
        );
        assert!(
            took < Duration::from_secs(3),
            "waited {took:?} for a write that never finishes"
        );
    }

    /// Abandoned helpers are remembered, so a hung disk cannot add one thread
    /// per watchdog tick for ever.
    ///
    /// A thread cannot be killed, so the only bound available is refusing to
    /// start more. This drives the ceiling and checks both halves: it stops
    /// accepting work once the limit is reached, and it accepts again as soon
    /// as the stuck helpers finish.
    #[test]
    fn stuck_helpers_do_not_accumulate_without_bound() {
        // A private ledger: filling the global one would make every other test
        // that calls `bounded` fail whenever cargo runs them in parallel.
        let abandoned = std::sync::Mutex::new(Ledger::new());
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Fill the ceiling with helpers that cannot finish until released.
        for _ in 0..MAX_ABANDONED_IO {
            let release = release.clone();
            let outcome = bounded_with(
                Duration::from_millis(20),
                move || {
                    while !release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    1u8
                },
                &abandoned,
                MAX_ABANDONED_IO,
            );
            assert!(outcome.is_none(), "a stuck helper must give up");
        }
        // The next call must refuse rather than spawn a fifth thread.
        let refused = bounded_with(
            Duration::from_millis(20),
            || 1u8,
            &abandoned,
            MAX_ABANDONED_IO,
        );
        assert!(
            refused.is_none(),
            "a fifth helper was started while {MAX_ABANDONED_IO} were still stuck"
        );

        // Once they finish, the ceiling frees itself - no manual reset.
        release.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut accepted = false;
        while Instant::now() < deadline {
            if bounded_with(
                Duration::from_millis(50),
                || 1u8,
                &abandoned,
                MAX_ABANDONED_IO,
            )
            .is_some()
            {
                accepted = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            accepted,
            "finished helpers were never reaped, so the ceiling stayed reached"
        );
    }

    /// A write that does finish still returns its result.
    #[test]
    fn a_quick_file_write_returns_its_result() {
        assert_eq!(bounded(Duration::from_secs(2), || 7u8), Some(7));
    }

    /// A diagnostic command that hangs must not hold up the report.
    ///
    /// `dmesg` on the machine that freezes is exactly the command likely to
    /// sit there, and this runs on the watchdog thread that also performs the
    /// restart. The deadline is what keeps the diagnosis from costing the
    /// recovery.
    #[test]
    fn a_hanging_diagnostic_command_is_bounded() {
        let started = Instant::now();
        let result = run_bounded("sleep", &["30"], Duration::from_millis(300));
        let took = started.elapsed();
        assert!(result.is_err(), "a sleeping command must not return output");
        assert!(
            took < Duration::from_secs(3),
            "waited {took:?} for a command that never finishes"
        );
    }

    /// A command that does finish still returns its output.
    #[test]
    fn a_quick_diagnostic_command_returns_its_output() {
        let out =
            run_bounded("printf", &["hello"], Duration::from_secs(2)).expect("printf must run");
        assert_eq!(out, "hello");
    }

    #[test]
    fn a_stuck_probe_is_reaped_before_the_next_probe() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "echo $$ >\"$1\"; exec sleep 60", "probe"])
            .arg(&pid_file);
        assert!(!run_x_probe(&mut command, Duration::from_secs(1)).unwrap());
        let pid = std::fs::read_to_string(pid_file).unwrap();
        assert!(!std::path::Path::new(&format!("/proc/{}", pid.trim())).exists());
        assert!(run_x_probe(&mut std::process::Command::new("true"), PROBE_LIMIT).unwrap());
    }

    #[test]
    fn a_stuck_probe_allows_only_one_spare_after_cooldown() {
        let start = Instant::now();
        let cooldown = Duration::from_secs(60);
        let child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let slots = std::sync::Mutex::new([ProbeSlot::Retired(start, child), ProbeSlot::Idle]);
        assert_eq!(reserve_probe(&slots, start, cooldown), None);
        assert_eq!(reserve_probe(&slots, start + cooldown, cooldown), Some(1));
        assert_eq!(reserve_probe(&slots, start + 2 * cooldown, cooldown), None);
        if let ProbeSlot::Retired(_, child) = &mut slots.lock().unwrap()[0] {
            child.kill().unwrap();
            assert!(reap_bounded(child, PROBE_LIMIT));
        }
        assert_eq!(
            reserve_probe(&slots, start + 2 * cooldown, cooldown),
            Some(0)
        );
        assert!(matches!(slots.lock().unwrap()[1], ProbeSlot::Running(_)));
    }

    /// The x86_64 encoding of "poll forever".
    ///
    /// glibc sign-extends the `int` -1 into a 64-bit register, so the kernel
    /// prints `0xffffffffffffffff`. Parsing that as `i64` overflows (and
    /// `unwrap_or(0)` then read it as a *timeout*, exactly the misreading that
    /// hid the field freeze). The low 32 bits are what `poll` means, and both
    /// spellings must classify as an infinite wait.
    #[test]
    fn the_poll_timeout_is_read_as_an_int() {
        // Both encodings, on every architecture: this is the argument-parsing
        // rule, not the syscall table, so it must be testable anywhere. The
        // bug it guards was an `i64` parse of `0xffffffffffffffff`, which
        // overflowed and fell back to 0 - "has a timeout" - on exactly the
        // machine the freeze was reported from.
        for forever in [0xffff_ffff_ffff_ffffu64, 0xffff_ffff] {
            assert!(
                poll_waits_forever(true, forever),
                "poll(-1) printed as {forever:#x} is an infinite wait"
            );
        }
        // A real timeout is not infinite.
        assert!(!poll_waits_forever(true, 0xfa), "poll(250) has a timeout");
        assert!(!poll_waits_forever(true, 0), "poll(0) returns immediately");
        // `ppoll` passes a pointer: null means forever, anything else does not.
        assert!(
            poll_waits_forever(false, 0),
            "ppoll(NULL) is an infinite wait"
        );
        assert!(
            !poll_waits_forever(false, 0x7ffd_1234),
            "ppoll(timespec) has a timeout"
        );
    }

    #[test]
    fn the_actual_syscall_parser_handles_both_linux_abis() {
        for (arch, line, idle) in [
            (&X86_64, "7 0x0 0x1 0xffffffff", "281"),
            (&AARCH64, "73 0x0 0x1 0x0", "22"),
        ] {
            assert_eq!(
                classify_for_arch(arch, idle, |_| false).class,
                Class::EventLoop
            );
            assert!(matches!(
                classify_for_arch(arch, line, |_| false).class,
                Class::WaitingOnX {
                    confirmed: false,
                    ..
                }
            ));
        }
        for line in ["73 0x1000 0x1", "73 0x1000 0x1 broken"] {
            assert_eq!(
                classify_for_arch(&AARCH64, line, |_| true).class,
                Class::Blocked { syscall: 73 }
            );
        }
    }

    #[test]
    fn restart_requires_the_same_wait_after_preparation() {
        let beat = Heartbeat::default();
        let expected = Class::WaitingOnX {
            fd: Some(3),
            confirmed: true,
        };
        assert!(!still_parked(&beat, 0, expected, None));
        assert!(!still_parked(&beat, 0, expected, Some(Class::EventLoop)));
        assert!(!still_parked(
            &beat,
            0,
            expected,
            Some(Class::WaitingOnX {
                fd: Some(4),
                confirmed: true
            })
        ));
        beat.beat();
        assert!(!still_parked(&beat, 0, expected, Some(expected)));
    }

    /// A poll with several descriptors or with a timeout is a wait loop with
    /// work to do, not a wedged connection.
    #[test]
    fn a_poll_with_a_timeout_is_not_a_wedged_x_wait() {
        for line in [
            // poll(fds, 2, -1)
            "7 0x1000 0x2 0xffffffff",
            // poll(fds, 1, 250)
            "7 0x1000 0x1 0xfa",
        ] {
            let sample = classify_syscall(line, |_| true);
            assert!(
                matches!(sample.class, Class::Blocked { syscall: 7 }),
                "{line} classified as {:?}",
                sample.class
            );
        }
    }

    /// An unparseable line is "unknown", not "frozen".
    #[test]
    fn an_unreadable_line_is_not_evidence_of_a_freeze() {
        assert_eq!(classify_syscall("", |_| false).class, Class::Busy);
        assert_eq!(classify_syscall("garbage", |_| false).class, Class::Unknown);
        assert_eq!(classify_syscall("???", |_| false).class, Class::Unknown);
    }

    /// A refusal is explained in the report, because the window cannot be.
    ///
    /// When the restart limit is reached the window stays frozen; the report
    /// is the only place that can say why nothing happened.
    #[test]
    fn a_refused_restart_is_explained_in_the_report() {
        let _env = env_lock();
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: this test owns the variable for its duration.
        unsafe { std::env::set_var("MYTERM_HOME", dir.path()) };
        let report = write_report_with(
            Duration::from_secs(30),
            Class::WaitingOnX {
                fd: Some(3),
                confirmed: true,
            },
            Some(true),
            true,
            ReportKind::Stall,
        )
        .expect("a report");
        unsafe { std::env::remove_var("MYTERM_HOME") };

        let text = std::fs::read_to_string(&report).unwrap();
        assert!(
            text.contains("A restart was NOT attempted"),
            "a refused restart must be explained: {text}"
        );
        assert!(text.contains("close it by hand"));
    }

    /// The report lands under `MYTERM_HOME` when the environment names one, so
    /// a test run does not write into the user's data directory.
    #[test]
    fn the_report_directory_follows_myterm_home() {
        let _env = env_lock();
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: this test is the only one touching this variable, and the
        // default test harness runs it on its own thread.
        unsafe { std::env::set_var("MYTERM_HOME", dir.path()) };
        let report = write_report_with(
            Duration::from_secs(11),
            Class::WaitingOnX {
                fd: Some(3),
                confirmed: false,
            },
            Some(false),
            false,
            ReportKind::Stall,
        )
        .expect("a report");
        unsafe { std::env::remove_var("MYTERM_HOME") };

        assert!(
            report.starts_with(dir.path()),
            "wrote outside the sandbox: {report:?}"
        );
        let text = std::fs::read_to_string(&report).unwrap();
        assert!(text.contains("myterm UI stall report"));
        assert!(text.contains(&format!("pid: {}", std::process::id())));
        assert!(
            text.contains("== main thread =="),
            "no thread state in the report"
        );
        assert!(
            text.contains("== threads =="),
            "no thread table in the report"
        );
        assert!(text.contains("== main thread stack =="), "no stack section");
        assert!(text.contains("fresh X connection: did not answer"));
    }

    #[test]
    fn a_startup_report_says_it_is_the_first_frame() {
        let _env = env_lock();
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("MYTERM_HOME", dir.path()) };
        let report = write_report_with(
            Duration::from_secs(30),
            Class::WaitingOnX {
                fd: Some(3),
                confirmed: false,
            },
            Some(false),
            false,
            ReportKind::Startup,
        )
        .expect("a report");
        unsafe { std::env::remove_var("MYTERM_HOME") };

        let text = std::fs::read_to_string(&report).unwrap();
        assert!(text.contains("first frame"));
        assert!(!text.contains("The UI thread has not drawn a frame"));
    }

    #[test]
    fn a_requested_dump_says_so_and_does_not_claim_a_stall() {
        let _env = env_lock();
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("MYTERM_HOME", dir.path()) };
        let report = write_report_with(
            Duration::from_secs(5),
            Class::EventLoop,
            None,
            false,
            ReportKind::Requested,
        )
        .expect("a report");
        unsafe { std::env::remove_var("MYTERM_HOME") };

        let text = std::fs::read_to_string(&report).unwrap();
        assert!(text.contains("A state dump was requested with `myterm --dump-state`"));
        assert!(text.contains("diagnosis: event loop"));
    }

    #[test]
    fn a_dump_request_is_consumed_only_by_its_pid() {
        let _env = env_lock();
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("MYTERM_HOME", dir.path()) };
        let request = recovery::dump_request_path();

        recovery::request_dump(std::process::id() + 1).unwrap();
        read_dump_request();
        dump_if_requested(Duration::from_secs(1));
        assert!(request.is_file(), "another pid's request was consumed");

        recovery::request_dump(std::process::id()).unwrap();
        read_dump_request();
        dump_if_requested(Duration::from_secs(1));
        assert!(!request.exists(), "our request was not consumed");
        let reports = std::fs::read_dir(dir.path().join("crash")).unwrap().count();
        assert!(reports > 0, "no report was written for the request");

        unsafe { std::env::remove_var("MYTERM_HOME") };
    }

    #[test]
    fn the_first_frame_flag_is_set_by_a_beat() {
        // The flag is process-wide and other tests may already have beaten a
        // heartbeat; setting it again is harmless and this test must not
        // depend on test order.
        let beat = Heartbeat::default();
        beat.beat();
        assert!(FIRST_FRAME.load(Ordering::Acquire));
    }

    // --- helpers ---------------------------------------------------------

    fn pipe() -> (std::fs::File, std::fs::File) {
        use std::os::fd::FromRawFd;
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), 0) };
        assert_eq!(rc, 0, "pipe2 failed");
        unsafe {
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        }
    }

    /// Read `tid`'s syscall line until it matches, or return the last one read.
    ///
    /// A freshly spawned thread is still in user space for a moment; polling
    /// removes the race without weakening the assertion (the closure is the
    /// same rule the test asserts on).
    fn wait_for_syscall(tid: u32, matches: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut last = String::new();
        while Instant::now() < deadline {
            last = read_tid_syscall(tid);
            if matches(&last) {
                return last;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        last
    }

    fn read_tid_syscall(tid: u32) -> String {
        let pid = std::process::id();
        std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/syscall"))
            .unwrap_or_else(|_| "running".into())
    }
}
