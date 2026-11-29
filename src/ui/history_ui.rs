//! The command history window: everything the terminal has recorded, with a
//! search box and a way to throw it all away.

use egui::{RichText, ScrollArea, Vec2};

use crate::config::APP_NAME;
use crate::{t, tl};
use crate::ui::theme;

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
) -> Option<String> {
    let mut insert = None;
    let mut clear = false;

    egui::Window::new(tl!("Command history"))
        .id(egui::Id::new("command-history"))
        .open(open)
        .collapsible(false)
        .resizable(true)
        .default_size(Vec2::new(460.0, 420.0))
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .title_frame(theme::title_frame(ui))
        .show(ui.ctx(), |ui| {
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
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(history.len() > 0, egui::Button::new(t!("Clear all")))
                    .on_hover_text(t!("Removes every recorded command, here and in the file"))
                    .clicked()
                {
                    clear = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(tl!(
                            "Stored in {0}, plain text. A line starting with a space is not recorded.",
                            format!("{}/history.toml", APP_NAME)
                        ))
                        .size(10.0)
                        .color(theme::faint(ui)),
                    );
                });
            });
        });

    if clear {
        history.clear();
        *query = String::new();
    }
    insert
}
