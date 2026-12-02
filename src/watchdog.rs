//! A heartbeat the UI thread owes every frame, and a thread that notices when
//! it stops coming.
//!
//! The failure this exists for: the window freezes while the process stays
//! alive, every SSH session is still connected, and there is nothing on screen
//! and nothing in the log to say why. A compositor keeps repainting the last
//! frame, so the window looks healthy; `ps` shows a lifetime average CPU figure
//! that says nothing about the present. Without a record, the only thing a user
//! can do is kill the process and lose every session with it.
//!
//! The UI thread bumps a counter on every frame. A separate thread watches that
//! counter and, when it has not moved for [`STALL`], writes a report: the
//! thread table, `/proc/self/syscall` and `wchan` for the main thread, the X
//! socket state, and the reason the throttle in `vendor/eframe` logs separately.
//! That file is the difference between "it hung again" and a fixable bug report.
//!
//! This cannot un-freeze the UI - a thread asleep in a blocking syscall is not
//! ours to wake. It makes the next occurrence diagnosable, which is the part
//! that was missing.

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the watcher looks.
const POLL: Duration = Duration::from_secs(2);

/// How long the heartbeat may stand still before the UI is called stalled.
///
/// Longer than any legitimate frame: a resize storm, a slow font atlas or a
/// large paste can each take a second, and a false alarm would write a file for
/// nothing. Ten seconds of a still counter is not a busy frame.
const STALL: Duration = Duration::from_secs(10);

/// Shared between the UI thread and the watcher.
#[derive(Default)]
pub struct Heartbeat {
    /// Milliseconds since the watch began, bumped once per frame.
    ///
    /// A monotonic counter rather than a timestamp: the watcher only needs to
    /// know whether it moved, and comparing two `Instant`s across threads is
    /// the same work for more state.
    frames: AtomicU64,
    /// Milliseconds since the watch began, set by the UI thread. Used to date
    /// the report without asking the system clock twice.
    started: AtomicU64,
}

impl Heartbeat {
    /// Count one frame. Called from the UI thread, so it must be cheap: two
    /// relaxed atomics and nothing else.
    pub fn beat(&self) {
        self.frames.fetch_add(1, Ordering::Relaxed);
    }

    fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }
}

/// Start watching, if the environment has not turned it off.
///
/// Returns the handle the UI thread beats on. The watcher thread is detached:
/// it holds only a weak copy of the counter and exits with the process, so a
/// window that closes does not need to wait for it.
pub fn start() -> Arc<Heartbeat> {
    let beat = Arc::new(Heartbeat::default());
    if std::env::var_os("MYTERM_NO_WATCHDOG").is_some() {
        return beat;
    }
    let watched = Arc::clone(&beat);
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

fn watch(beat: Arc<Heartbeat>) {
    let started = Instant::now();
    beat.started
        .store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
    let mut seen = beat.frames();
    let mut since = Instant::now();
    let mut reported = false;
    loop {
        std::thread::sleep(POLL);
        let now = beat.frames();
        if now != seen {
            seen = now;
            since = Instant::now();
            // The UI came back. If it had stalled before, say so once: a hang
            // that recovers on its own is still a bug worth knowing about.
            if reported {
                log::warn!("the UI thread started answering again after a stall");
                reported = false;
            }
            continue;
        }
        if since.elapsed() < STALL {
            continue;
        }
        // A window that egui has decided not to redraw beats no heartbeat, and
        // that is not a stall: the UI thread is sitting in its event loop
        // waiting for input, exactly as it should be. Only report when the main
        // thread is stuck somewhere it cannot come back from.
        if !looks_stuck() {
            since = Instant::now();
            continue;
        }
        if reported {
            // One report per stall: a frozen window would otherwise write a
            // file every two seconds for as long as it sat there.
            continue;
        }
        reported = true;
        let path = write_report(started.elapsed());
        match path {
            Some(path) => log::error!(
                "the UI thread has not drawn a frame in {}s; wrote {}",
                since.elapsed().as_secs(),
                path.display()
            ),
            None => log::error!(
                "the UI thread has not drawn a frame in {}s and the report could not be written",
                since.elapsed().as_secs()
            ),
        }
    }
}

/// Whether the main thread is somewhere it cannot come back from.
///
/// A quiet window is not a stall. When egui has nothing to draw it simply does
/// not ask for a frame, and the main thread sits in its event loop - `epoll_wait`
/// or `poll` - which is healthy: the next event wakes it. The freeze this
/// watchdog exists for looks different: the thread is inside a syscall that
/// waits on another process (an X reply that will never come), so it never
/// reaches the event loop again.
///
/// On Linux the syscall number is in `/proc/self/syscall`. `epoll_wait` is 232
/// on x86_64 and `poll` is 7; both are the event loop and both are fine - the
/// difference is that the event loop is woken by input while a lost X reply is
/// not. Anything else, or a thread that is not in a syscall at all, means the
/// UI is doing work it has not finished, which after ten seconds is a stall.
fn looks_stuck() -> bool {
    let Ok(line) = std::fs::read_to_string("/proc/self/syscall") else {
        // No procfs: fall back to reporting, since a silent hang is the thing
        // worth catching and a false report costs only a file.
        return true;
    };
    let Some(number) = line.split_whitespace().next() else {
        return true;
    };
    let Ok(number) = number.parse::<i64>() else {
        return true;
    };
    !is_event_loop(number)
}

/// Whether `number` is the syscall a healthy UI thread sits in.
///
/// The numbers differ by architecture, and this program ships on both:
///   x86_64:  `epoll_wait` = 232, `poll` = 7
///   aarch64: `epoll_pwait` = 22, `ppoll` = 72
/// (aarch64 has no plain `poll`; glibc maps it onto `ppoll`.) Any other
/// architecture answers "not the event loop", which errs towards writing a
/// report rather than towards silence.
fn is_event_loop(number: i64) -> bool {
    #[cfg(target_arch = "x86_64")]
    return matches!(number, 7 | 232);
    #[cfg(target_arch = "aarch64")]
    return matches!(number, 22 | 72);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    false
}

/// A file-name-safe stamp for the report.
///
/// Local time is not available without a timezone database, so this is the Unix
/// epoch in seconds: sortable, unique enough for one report per stall, and it
/// needs nothing but the clock.
fn file_stamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// Where a report goes, and where the settings live.
///
/// `MYTERM_HOME` first, so a test instance writes into its own sandbox instead
/// of the user's home; then the platform data directory; then the temp
/// directory, because a report nobody can find is the same as no report.
fn report_dir() -> std::path::PathBuf {
    if let Some(home) = std::env::var_os("MYTERM_HOME") {
        return std::path::PathBuf::from(home).join("crash");
    }
    if let Some(data) = dirs::data_local_dir() {
        return data.join("myterm").join("crash");
    }
    std::env::temp_dir().join("myterm-crash")
}

/// Write one report, and return where it went.
///
/// Every section is best-effort: `/proc` entries can vanish between listing and
/// reading, and a permission problem on one file must not lose the others.
fn write_report(uptime: Duration) -> Option<std::path::PathBuf> {
    let dir = report_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let stamp = file_stamp();
    let path = dir.join(format!("stall-{stamp}.txt"));
    let mut file = std::fs::File::create(&path).ok()?;

    let pid = std::process::id();
    let _ = writeln!(
        file,
        "myterm UI stall report\n\
         ======================\n\
         pid: {pid}\n\
         version: {}\n\
         uptime: {}s\n\
         time: {}\n\
         \n\
         The UI thread has not drawn a frame for over {} seconds. The process is\n\
         alive and its connections are untouched: a compositor keeps showing the\n\
         last frame, so a screenshot cannot tell this state from a working window.\n",
        crate::config::APP_VERSION,
        uptime.as_secs(),
        crate::util::clock_time(std::time::SystemTime::now()),
        STALL.as_secs(),
    );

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
            let _ = writeln!(file, "{id:>8}  {state:<3} {comm}");
        }
    }

    let _ = writeln!(file, "\n== main thread ==");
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

    // A blocking X round trip is what the freeze looked like in the field, so
    // the socket state is the most useful thing in the file: a connection with
    // a request sent and nothing received is the signature.
    let _ = writeln!(file, "\n== X11 socket ==");
    let _ = writeln!(file, "DISPLAY={:?}", std::env::var("DISPLAY"));
    for line in std::fs::read_to_string("/proc/net/unix").unwrap_or_default().lines() {
        if line.contains(".X11-unix") {
            let _ = writeln!(file, "{line}");
        }
    }

    let _ = writeln!(
        file,
        "\n== what to send ==\n\
         This file is enough to identify the stall. If it repeats, check the log for\n\
         \"reading window state took\", which the eframe throttle writes when an X\n\
         round trip waits longer than half a second.\n"
    );
    file.flush().ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(STALL >= Duration::from_secs(5), "a false alarm writes a file");
        assert!(STALL <= Duration::from_secs(30), "a real hang would take too long");
        assert!(POLL < STALL);
    }

    /// The event loop's syscall numbers are recognised on both architectures
    /// this ships on, and anything else counts as stuck.
    ///
    /// The numbers are not the same: aarch64 has `epoll_pwait` = 22 and
    /// `ppoll` = 72, while x86_64 has `epoll_wait` = 232 and `poll` = 7. A
    /// whitelist written for one architecture read a healthy idle window as a
    /// hang on the other, which would have written a report every two minutes
    /// on the target machines.
    #[test]
    fn the_event_loop_syscall_is_architecture_aware() {
        #[cfg(target_arch = "x86_64")]
        for number in [7i64, 232] {
            assert!(is_event_loop(number), "{number} is the event loop on x86_64");
        }
        #[cfg(target_arch = "aarch64")]
        for number in [22i64, 72] {
            assert!(is_event_loop(number), "{number} is the event loop on aarch64");
        }
        // A blocking read on a socket or a lost X reply is not the event loop.
        for number in [0i64, 1, 61, 202] {
            assert!(!is_event_loop(number), "{number} is not the event loop");
        }
        // And this test thread, whatever it is doing, is not the UI's loop.
        assert!(looks_stuck());
    }

    /// The report lands under `MYTERM_HOME` when the environment names one, so
    /// a test run does not write into the user's data directory.
    #[test]
    fn the_report_directory_follows_myterm_home() {
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: this test is the only one touching this variable, and the
        // default test harness runs it on its own thread.
        unsafe { std::env::set_var("MYTERM_HOME", dir.path()) };
        let report = write_report(Duration::from_secs(11)).expect("a report");
        unsafe { std::env::remove_var("MYTERM_HOME") };

        assert!(report.starts_with(dir.path()), "wrote outside the sandbox: {report:?}");
        let text = std::fs::read_to_string(&report).unwrap();
        assert!(text.contains("myterm UI stall report"));
        assert!(text.contains(&format!("pid: {}", std::process::id())));
        assert!(text.contains("== main thread =="), "no thread state in the report");
        assert!(text.contains("== threads =="), "no thread table in the report");
    }
}
