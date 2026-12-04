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

    // `use_input_method = false` means "do not talk to the desktop input
    // method". winit still makes the built-in local input method available,
    // which speaks to Xlib only, so fcitx (or whatever is wedged) is never
    // contacted.
    //
    // XIM is the only part of the X stack that can park this process with no
    // timeout and no cancellation: `XOpenIM` at startup and `XSetICValues` on
    // every cursor move both block until the input method answers. When fcitx
    // wedges, so does myterm - and so does every other application talking to
    // that input method, which is why one application's hang reads as "the
    // laptop's keyboard died". There is no reliable way to detect a wedged XIM
    // server from inside the process (a stopped server still owns its
    // selection, which is all the protocol exposes), so the honest control is
    // this switch plus the environment override below.
    //
    // Done before the window exists: winit reads XMODIFIERS once, while
    // building its event loop.
    if !config.use_input_method && std::env::var_os("MYTERM_KEEP_XIM").is_none() {
        // SAFETY: the main thread, before any other thread exists and before
        // winit reads the environment.
        unsafe { std::env::remove_var("XMODIFIERS") };
        // Said out loud because the effect is invisible: the process simply
        // behaves as if the desktop had no input method.
        eprintln!("[myterm] input method disabled by settings; running without XIM");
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

    let startup = cli.into_startup(&config);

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
