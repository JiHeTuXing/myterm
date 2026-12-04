//! The egui front-end: session sidebar, terminal tabs, SFTP browser, dialogs.
//!
//! * [`app`] - the `eframe::App` shell that owns tabs, modals and the runtime.
//! * [`terminal`] - the VT100 widget.
//! * [`sidebar`] - the session tree.
//! * [`bookmarks`] - every saved session as one flat, searchable list.
//! * [`browser`] - the dual-pane SFTP / local file browser.
//! * [`dialogs`] - session properties, credentials, host keys, settings.
//! * [`properties`] - what one file is, and its permission bits.
//! * [`theme`] - the design tokens every panel paints with.

pub mod app;
pub mod bookmarks;
pub mod browser;
pub mod caption;
pub mod dialogs;
pub mod file_dialog;
pub mod history_ui;
pub mod properties;
mod security;
pub mod send_bar;
pub mod sidebar;
pub mod terminal;
pub mod theme;
#[cfg(target_os = "windows")]
mod windows_caption;

pub use app::{App, Startup};

/// Where a dialog should first appear: near the middle of the window.
///
/// Handed to `default_pos`, not `anchor`. `anchor` re-places a window every
/// frame, so a dialog anchored that way could not be dragged - it moved for one
/// frame and snapped back - and every window in the program was stuck in the
/// middle for exactly that reason. `default_pos` is read on the first frame and
/// then the user's own position wins.
///
/// The point is the window's top-left. A dialog's own size is not known until
/// it has been laid out once, so this offsets by a fixed amount that puts a
/// typical dialog's centre close enough to the window's; the exact position is
/// not what anyone is checking, and it stops windows opening under the pointer.
pub fn center_pos(ctx: &egui::Context) -> egui::Pos2 {
    let rect = ctx.content_rect();
    (rect.center() - egui::Vec2::new(220.0, 190.0)).max(rect.min)
}

/// Draw into the room this [`egui::Ui`] was handed, and report exactly that
/// room back - never whatever the contents happened to ask for.
///
/// A resizable [`egui::Panel`] re-reads its own width from the rect its body
/// occupied on the previous frame. So a single child that overflows by a
/// pixel - a wide table, a long path, a row of buttons - widens the dock by a
/// pixel every frame until the terminal beside it is squeezed away. Here the
/// parent decides the size once and the contents are clipped to it.
pub fn fill_available<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let rect = ui.available_rect_before_wrap();
    let layout = *ui.layout();
    fill_rect(ui, rect, layout, add_contents)
}

/// [`fill_available`] over one box the caller picked, with a layout of its own.
///
/// `Ui::allocate_ui` inherits the parent layout, so a list dropped into a
/// horizontal row lays its header out beside its body.
pub fn fill_rect<R>(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    layout: egui::Layout,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
    let output = add_contents(&mut child);
    ui.advance_cursor_after_rect(rect);
    output
}
