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
