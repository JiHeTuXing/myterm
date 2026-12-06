#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! myterm: the desktop GUI.
//!
//! The SSH/SFTP/SCP engine lives in the library so that `igssh`, `igscp` and
//! `igsftp` can reuse it.

use clap::Parser;
use eframe::NativeOptions;
use myterm::config::{Config, APP_NAME, APP_VERSION};
use myterm::icon;
use myterm::startup::Args;
use myterm::ui::App;

fn main() -> eframe::Result {
    env_logger::init();
    let cli = Args::parse();
    if let Some(profile) = cli.profile() {
        if let Err(err) = myterm::config::set_profile(profile) {
            eprintln!("[myterm] {err:#}");
            std::process::exit(2);
        }
    }

    // The input-method probe is a fresh process on purpose: `XOpenIM` can
    // block for ever, and a fresh process can be killed without risking the
    // GUI's threads or locks. It exits before recovery/config/eframe.
    if cli.is_ime_probe() {
        std::process::exit(if myterm::startup::Args::probe_input_method_once() {
            0
        } else {
            1
        });
    }

    // `myterm --dump-state [PID]` is a diagnostic command, not a window. It
    // leaves a request file in the target's settings directory; the target's
    // watchdog (or startup guard, if the window never appeared) notices it and
    // writes the same report a stall would. A request file is used instead of
    // a signal so this can never kill an older myterm, or any other process
    // that happens to occupy a recycled pid.
    if let Some(pid) = cli.dump_state_target() {
        let pid = if pid == 0 {
            #[cfg(unix)]
            {
                myterm::single_instance::SingleInstance::owner_pid().unwrap_or(0)
            }
            #[cfg(not(unix))]
            {
                0
            }
        } else {
            pid
        };
        if pid == 0 {
            eprintln!(
                "[myterm] no running instance was found in this settings directory; \
                 pass a pid: myterm --dump-state <pid>"
            );
        } else {
            match myterm::recovery::request_dump(pid) {
                Ok(path) => eprintln!(
                    "[myterm] asked pid {pid} for a state dump ({})",
                    path.display()
                ),
                Err(err) => eprintln!("[myterm] could not request a state dump: {err}"),
            }
        }
        return Ok(());
    }

    // Everything a restart needs, before the window can freeze: the command
    // line to exec, the X IO-error handler that runs it when the watchdog cuts
    // the connection, and the signal handler that lets a stall report carry the
    // UI thread's userspace stack. Each is a no-op when the platform or the
    // environment cannot support it.
    myterm::recovery::arm();
    myterm::watchdog::install_stack_probe();
    // The request-file reader is on its own thread: a hung settings directory
    // must not park the startup guard or the watchdog before they can help.
    myterm::watchdog::arm_dump_watcher();

    // Arm the startup guard before reading the config or taking the
    // single-instance lock. Those touch the settings directory and can block
    // on a dead network mount; the previous order left exactly that window
    // unprotected while holding the lock. A `--recover` file asking for safe
    // mode is read below; if the first attempt hangs and the guard retries
    // once without XIM, the second process sees the file and keeps safe mode.
    myterm::watchdog::arm_startup_guard(cli.is_safe_mode());

    #[cfg(windows)]
    let instance = match myterm::instance::Instance::start(&cli) {
        Ok(myterm::instance::Launch::Forwarded) => {
            myterm::watchdog::disarm_startup_guard();
            return Ok(());
        }
        Ok(myterm::instance::Launch::Window(instance)) => instance,
        Err(err) => {
            rfd::MessageDialog::new()
                .set_title(APP_NAME)
                .set_level(rfd::MessageLevel::Error)
                .set_description(format!("Could not open the connection in myterm: {err}"))
                .show();
            return Err(eframe::Error::AppCreation(Box::new(err)));
        }
    };

    let config = Config::load();

    // Two independent reasons to turn XIM off before winit reads it:
    //
    // * the setting, or a safe-mode retry;
    // * the startup probe below, when the desktop input method does not
    //   answer within its deadline.
    //
    // `XOpenIM` is the one call on the startup path that can park the process
    // for ever: when fcitx (or another XIM server) is wedged it waits in
    // `ppoll` with no timeout. The 12-04 field report ended exactly there.
    // The probe runs in a child process with its own Xlib display, so a
    // wedged server costs two seconds and an automatic fallback instead of a
    // window that never appears. The built-in local input method remains
    // available; only the external XIM server is skipped.
    let recovery_safe = cli.is_recover() && myterm::recovery::requests_safe_mode();
    let safe_mode = cli.is_safe_mode() || recovery_safe;
    // Safe mode outranks the debugging override: a retry that still talks to
    // the same wedged server would be pointless.
    let keep_xim = !safe_mode && std::env::var_os("MYTERM_KEEP_XIM").is_some();
    let ime_disabled = safe_mode || !config.use_input_method;
    let mut ime_notice = safe_mode;

    if ime_disabled && !keep_xim {
        // SAFETY: the main thread, before any other thread exists and before
        // winit reads the environment.
        unsafe { std::env::remove_var("XMODIFIERS") };
        if safe_mode {
            eprintln!("[myterm] safe mode: running this launch without XIM");
        } else {
            // Said out loud because the effect is invisible: the process
            // simply behaves as if the desktop had no input method.
            eprintln!("[myterm] input method disabled by settings; running without XIM");
        }
    }

    // A probe that cannot answer must not become a window that never appears.
    // It runs before the single-instance lock: the probe starts a separate
    // `--probe-ime` process, and it must not inherit the lock file. If the
    // parent is killed during the probe, an orphan holding that lock would make
    // every later launch refuse to start with a pid that is still alive but
    // shows no window. A second launch may probe twice; that is a much smaller
    // problem than a stale lock.
    if !ime_disabled
        && !keep_xim
        && std::env::var_os("XMODIFIERS").is_some()
        && !myterm::startup::Args::input_method_answers(std::time::Duration::from_secs(4))
    {
        // SAFETY: still the only thread; eframe has not been entered.
        unsafe { std::env::remove_var("XMODIFIERS") };
        ime_notice = true;
        eprintln!(
            "[myterm] the desktop input method did not answer; running without XIM"
        );
    }

    // One window per settings directory on Unix.
    //
    // Windows forwards a second launch into the running window; Unix had no
    // guard at all, so a user whose window never appeared - the input method
    // wedged before the first frame - could click the launcher again and again.
    // One field report shows seven processes, six stuck in the same Xlib call.
    // A second window cannot help in that state, and it multiplies whatever is
    // wrong; refusing the launch and saying so is both honest and cheap.
    //
    // `--recover` takes the same lock: it *is* the window, restarted, and the
    // old process has already exited by the time it runs.
    //
    // Every ordinary launch takes the lock, including `--host` / `--session`.
    // If another window owns the directory, a local socket asks it to open the
    // requested session as a new tab. Two windows sharing one settings
    // directory overwrite each other's sessions, layout and history.
    //
    // `--jumpserver` stays exempt until its stdin/token transport is confirmed:
    // the connector templates still pass a temporary token on the command line
    // and cannot be changed without breaking that client.
    // JumpServer is exempt from the lock, and a lock failure still opens a
    // window. Both may hold an old snapshot; they must never write the profile.
    #[allow(unused_mut)]
    let mut read_only = cfg!(unix) && cli.is_jumpserver();
    #[cfg(unix)]
    let mut handoff_seen = None;
    #[cfg(unix)]
    let _instance = if cli.is_jumpserver() {
        log::warn!(
            "--jumpserver bypasses the single-instance lock until its token transport is confirmed"
        );
        None
    } else {
        match myterm::single_instance::SingleInstance::acquire() {
            Ok(Some(guard)) => {
                match myterm::handoff::start() {
                    Ok(server) => handoff_seen = Some(server),
                    Err(err) => log::warn!("could not start the launch handoff: {err:#}"),
                }
                Some(guard)
            }
            Ok(None) => {
                // Recovery and safe mode are the watchdog talking, not a user
                // asking for another tab. Never let the running window swallow
                // them; the old refusal is the honest answer.
                if cli.is_recover() || cli.is_safe_mode() {
                    return refuse_second_launch("this is a watchdog recovery launch");
                }
                match myterm::handoff::forward(&cli) {
                    Ok(()) => {
                        myterm::watchdog::disarm_startup_guard();
                        return Ok(());
                    }
                    Err(err) => {
                        return refuse_second_launch(&format!(
                            "the running window did not accept the launch: {err:#}"
                        ));
                    }
                }
            }
            // The lock file could not be created: starting is more useful than
            // refusing because a settings directory is read-only.
            Err(err) => {
                log::warn!("could not take the single-instance lock: {err}");
                read_only = true;
                None
            }
        }
    };

    // The watchdog inside `App` starts with the first frame. Everything
    // before that - the X connection, `XOpenIM`, GL context creation - has no
    // heartbeat, so a hang there was invisible. The guard armed above covers
    // that gap: after the deadline it writes the same report, then retries
    // once with XIM off. A safe-mode retry that still cannot draw aborts
    // (leaving a core) instead of sitting there for ever.
    let mut startup = cli.into_startup(&config);
    startup.safe_mode = safe_mode;
    startup.ime_disabled = ime_notice;
    startup.read_only = read_only;

    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([config.window_width, config.window_height])
        // Logical points are multiplied by the display scale. 760x420 at 200%
        // is 1520x840 physical pixels, which does not fit a 1366x768 screen;
        // the window could not be opened at all. 600x360 is still usable at
        // 200% and leaves room for the terminal.
        .with_min_inner_size([600.0, 360.0])
        .with_title(format!("{APP_NAME} {APP_VERSION}"))
        // The caption is drawn by the application, in the same strip as the
        // menus. A native title bar costs a whole row of height to repeat a
        // name the tab strip already shows, and every platform draws it
        // differently; one row of our own looks the same everywhere and gives
        // the terminal that row back. `ui::caption` owns the buttons, the drag
        // and the resize edges.
        .with_decorations(false)
        // An undecorated window still gets an alpha channel on X11, and the
        // compositor blends the whole surface against whatever is behind it:
        // a look's surface arrived on screen at 61% of its own value, which is
        // why a light theme showed as `#939496` grey instead of paper. The
        // window is opaque by design - the caption strip is drawn, not cut
        // out - so say so.
        .with_transparent(false)
        .with_icon(app_icon());

    // glow draws through plain OpenGL, which is what the target machines can
    // actually run. The wgpu backend is not built in: Kylin V10 ships Mesa 20,
    // which finds a Vulkan device and then dies creating the compute pipelines
    // wgpu needs, so the window never appeared. Leaving that feature out also
    // keeps winit's wayland backend - and its pkg-config probe for
    // libwayland-client - out of the release build entirely.
    eframe::run_native(
        APP_NAME,
        NativeOptions {
            viewport,
            renderer: eframe::Renderer::Glow,
            ..Default::default()
        },
        Box::new(move |cc| {
            let app = App::with_startup(cc, startup);
            #[cfg(unix)]
            let app = app.with_handoff(handoff_seen);
            #[cfg(windows)]
            let app = app.with_instance(instance);
            Ok(Box::new(app))
        }),
    )
}

/// Explain why a second launch could not join the running window.
///
/// This process has no window and holds no lock; stand the startup guard down
/// before the dialog, which may block looking for a helper the desktop lacks.
#[cfg(unix)]
fn refuse_second_launch(reason: &str) -> eframe::Result {
    let pid = myterm::single_instance::SingleInstance::owner_pid();
    eprintln!(
        "[myterm] another window is already running for this settings directory{} but cannot \
         take this launch ({reason}); close it first, or use --profile <name>",
        pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
    );
    myterm::watchdog::disarm_startup_guard();
    if std::env::var_os("DISPLAY").is_some() {
        let _ = std::panic::catch_unwind(|| {
            rfd::MessageDialog::new()
                .set_title(APP_NAME)
                .set_level(rfd::MessageLevel::Warning)
                .set_description(format!(
                    "myterm is already running{}.\n\nThis launch could not be handed to it: {reason}.\n\nClose that window, or start an isolated instance with `myterm --profile <name>`.",
                    pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
                ))
                .show();
        });
    }
    // A distinct exit status lets a launcher tell a refusal from a normal
    // handoff or a successful start.
    std::process::exit(3);
}

/// The window and taskbar icon: the accent tile from [`icon`], which is also
/// what `build.rs` bakes into the executable as its Windows icon.
fn app_icon() -> egui::IconData {
    const SIZE: u32 = 64;
    egui::IconData {
        rgba: icon::paint(SIZE),
        width: SIZE,
        height: SIZE,
    }
}
