//! The command history window: everything the terminal has recorded, with a
//! search box and a way to throw it all away.

use egui::{RichText, ScrollArea};

use crate::config::APP_NAME;
use crate::{t, tl};
use crate::ui::theme;

/// The window's width, in points. 460 fits the filter row and the wrapped
/// footnote; it is pinned because `Resize` only ever grows a window.
const WIDTH: f32 = 460.0;

/// Draw the history window. Returns the line the user asked to insert, and
/// whether the window should close.
///
/// The search is a plain substring match: the list is at most a few hundred
/// lines, so there is nothing to gain from anything cleverer, and a user
/// looking for a command knows a piece of it rather than a pattern.
pub fn history_window(
    ui: &mut egui::Ui,
    history: &mut crate::history::History,
    open: &mut bool,
    query: &mut String,
    protected: bool,
) -> Option<String> {
    let mut insert = None;
    let mut clear = false;

    let shown = egui::Window::new(tl!("Command history"))
        .id(egui::Id::new("command-history"))
        .open(open)
        .collapsible(false)
        .resizable(true)
        // Width pinned, not defaulted. `default_size` is a first-frame hint and
        // `Resize` only ever grows, so any row wider than the body widens the
        // window for good. The footer was that row: a `Clear all` button beside
        // a full sentence in a non-wrapping right-to-left child, ~450-500 px of
        // content in a 432 px body.
        .default_width(WIDTH)
        .min_width(WIDTH)
        .max_width(WIDTH)
        .default_height(420.0)
        .default_pos(crate::ui::center_pos(ui.ctx()))
        .title_frame(theme::title_frame(ui))
        .show(ui.ctx(), |ui| {
            ui.set_width(WIDTH - 2.0 * 14.0);
            ui.horizontal(|ui| {
                ui.add(theme::field(query).hint_text(t!("Filter")));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let here = history.len();
                    ui.label(
                        RichText::new(tl!("{0} commands", here))
                            .size(11.0)
                            .color(theme::muted(ui)),
                    );
                });
            });
            ui.add_space(6.0);

            let needle = query.trim();
            let rows: Vec<String> = history
                .recent()
                .filter(|line| needle.is_empty() || line.contains(needle))
                .cloned()
                .collect();
            if rows.is_empty() {
                ui.add_space(20.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(if needle.is_empty() {
                            t!("Nothing recorded yet")
                        } else {
                            t!("No command matches that")
                        })
                        .size(12.0)
                        .color(theme::muted(ui)),
                    );
                });
            } else {
                ScrollArea::vertical()
                    .auto_shrink([false, true])
                    .max_height(280.0)
                    .show(ui, |ui| {
                        for line in &rows {
                            let text = RichText::new(line).monospace().size(12.0);
                            if ui
                                .add(egui::Button::new(text).frame(false))
                                .on_hover_text(t!("Click to put this on the command line"))
                                .clicked()
                            {
                                insert = Some(line.clone());
                            }
                        }
                    });
            }

            ui.add_space(4.0);
            theme::hairline(ui);
            ui.add_space(6.0);
            if ui
                .add_enabled(history.len() > 0, egui::Button::new(t!("Clear all")))
                .on_hover_text(t!("Removes every recorded command, here and in the file"))
                .clicked()
            {
                clear = true;
            }
            // On its own line, and wrapped. Beside the button it was a
            // non-wrapping row of 375-496 px that widened the whole window.
            ui.add(
                egui::Label::new(
                    RichText::new(if protected {
                        tl!("Encrypted with the session vault. A line starting with a space is not recorded.").to_string()
                    } else {
                        t!(
                            "Stored in {0}, plain text. A line starting with a space is not recorded.",
                            format!("{}/history.toml", APP_NAME)
                        ).to_string()
                    })
                    .size(10.0)
                    .color(theme::faint(ui)),
                )
                .wrap(),
            );
        });

    if clear {
        history.clear();
        *query = String::new();
    }
    match &shown {
        Some(r) if *open => theme::raise_window_once(ui.ctx(), "history", r.response.layer_id),
        _ => theme::forget_window(ui.ctx(), "history"),
    }
    if shown.is_some_and(|r| theme::escape_closes(ui, r.response.layer_id)) {
        *open = false;
        theme::forget_window(ui.ctx(), "history");
    }
    insert
}
