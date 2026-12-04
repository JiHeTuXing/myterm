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

    // `myterm --dump-state [PID]` is a diagnostic command, not a window: ask a
    // running instance's watchdog to write the same report a stall would.
    // This is the external trigger for the one situation where the UI cannot
    // be used to ask for anything.
    if let Some(pid) = cli.dump_state_target() {
        #[cfg(unix)]
        {
            let pid = if pid == 0 {
                myterm::single_instance::SingleInstance::owner_pid().unwrap_or(0)
            } else {
                pid
            };
            if pid == 0 {
                eprintln!(
                    "[myterm] no running instance was found in this settings directory; \
                     pass a pid: myterm --dump-state <pid>"
                );
            } else {
                // SAFETY: `kill` only needs a pid and a signal number.
                let sent = unsafe { libc::kill(pid as i32, libc::SIGUSR1) } == 0;
                if sent {
                    eprintln!("[myterm] asked pid {pid} for a state dump");
                } else {
                    eprintln!(
                        "[myterm] could not signal pid {pid}: {}",
                        std::io::Error::last_os_error()
                    );
                }
            }
        }
        #[cfg(not(unix))]
        eprintln!("[myterm] --dump-state is only supported on Unix");
        return Ok(());
    }

    // Everything a restart needs, before the window can freeze: the command
    // line to exec, the X IO-error handler that runs it when the watchdog cuts
    // the connection, and the signal handler that lets a stall report carry the
    // UI thread's userspace stack. Each is a no-op when the platform or the
    // environment cannot support it.
    myterm::recovery::arm();
    myterm::watchdog::install_stack_probe();

    #[cfg(windows)]
    let instance = match myterm::instance::Instance::start(&cli) {
        Ok(myterm::instance::Launch::Forwarded) => return Ok(()),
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
    // A launch that names a connection is a request for that session, not a
    // stray second click, so it is allowed a window of its own.
    #[cfg(unix)]
    let _instance = if cli.asks_to_connect() {
        None
    } else {
        match myterm::single_instance::SingleInstance::acquire() {
        Ok(Some(guard)) => Some(guard),
        // Another window owns the directory. Say so and stop.
        Ok(None) => {
            let pid = myterm::single_instance::SingleInstance::owner_pid();
            eprintln!(
                "[myterm] another window is already running for this settings directory{}; \
                 close it first, or use MYTERM_HOME to run a second one",
                pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
            );
            // A launcher shows nothing on stderr, so say it visibly too. The
            // dialog needs a helper the desktop may not have - the portal
            // backend failed on a machine without zenity - so a failure here
            // must not turn a clean refusal into a crash: the message above is
            // already on stderr and in the journal.
            if std::env::var_os("DISPLAY").is_some() {
                let _ = std::panic::catch_unwind(|| {
                    rfd::MessageDialog::new()
                        .set_title(APP_NAME)
                        .set_level(rfd::MessageLevel::Warning)
                        .set_description(format!(
                            "myterm is already running{}.\n\nIf its window is not visible, it may have stopped responding - close it from the task manager and start it again.",
                            pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
                        ))
                        .show();
                });
            }
            return Ok(());
        }
        // The lock file could not be created: starting is more useful than
        // refusing because a settings directory is read-only.
            Err(err) => {
                log::warn!("could not take the single-instance lock: {err}");
                None
            }
        }
    };

    // A probe that cannot answer must not become a window that never appears.
    // It is deliberately after the single-instance lock: a second click must
    // not start a second probe and a second window.
    if !ime_disabled
        && !keep_xim
        && std::env::var_os("XMODIFIERS").is_some()
        && !myterm::startup::Args::input_method_answers(std::time::Duration::from_secs(2))
    {
        // SAFETY: still the only thread; eframe has not been entered.
        unsafe { std::env::remove_var("XMODIFIERS") };
        ime_notice = true;
        eprintln!(
            "[myterm] the desktop input method did not answer; running without XIM"
        );
    }

    // The watchdog inside `App` starts with the first frame. Everything
    // before that - the X connection, `XOpenIM`, GL context creation - has no
    // heartbeat, so a hang there was invisible. This guard covers that gap:
    // after the deadline it writes the same report, then retries once with
    // XIM off. A safe-mode retry that still cannot draw aborts (leaving a
    // core) instead of sitting there for ever.
    myterm::watchdog::arm_startup_guard(safe_mode);
    let mut startup = cli.into_startup(&config);
    startup.safe_mode = safe_mode;
    startup.ime_disabled = ime_notice;

    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([config.window_width, config.window_height])
        .with_min_inner_size([760.0, 420.0])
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
            #[cfg(windows)]
            let app = app.with_instance(instance);
            Ok(Box::new(app))
        }),
    )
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
