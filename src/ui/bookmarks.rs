//! The bookmark window: one list of every saved session, with the actions the
//! sidebar offers but reachable without hunting for a row.
//!
//! The sidebar already lists the sessions, so why a second window? Because a
//! user who has just saved a session and closed its tab has nowhere to see it
//! if the panel is hidden - and "I saved it, where did it go" is the whole
//! complaint this window answers. It also gives a plain, sortable view for a
//! long list where the tree's folders get in the way.

use egui::{RichText, ScrollArea, Sense};

use crate::config::{Protocol, Session};
use crate::i18n::tr;
use crate::ui::theme;
use crate::{t, tl};
use crate::util::fuzzy_match;

/// The window's width, in points.
///
/// 520 fits a name, a `user@host:port` line and three buttons on one row
/// without crowding, and leaves the list readable on a 1280-wide screen where
/// a full-width window looked like a mistake.
const WIDTH: f32 = 520.0;

/// What the user asked for. The app turns these into state changes.
#[derive(Debug, Default)]
pub struct Actions {
    pub connect: Option<usize>,
    pub edit: Option<usize>,
    pub delete: Option<usize>,
    pub new_session: Option<Protocol>,
    /// Create a folder, with the parent path as the value.
    pub new_folder: Option<String>,
    /// A bookmark was dragged onto another one: `(session, gap index,
    /// destination folder)` in the unfiltered session list.
    pub reorder: Option<(usize, usize, String)>,
    /// The window's close box, or `Esc`.
    pub close: bool,
}

/// Draw the bookmark window.
///
/// `open` is the app's flag: clearing it from the close box has to survive the
/// frame, so it is edited in place rather than rebuilt every pass.
pub fn window(
    ui: &mut egui::Ui,
    sessions: &[Session],
    live: &[String],
    open: &mut bool,
    query: &mut String,
) -> Actions {
    let mut actions = Actions::default();
    let mut shown_open = *open;

    let shown = egui::Window::new(tl!("Bookmarks"))
        .id(egui::Id::new("bookmarks"))
        .open(&mut shown_open)
        .collapsible(false)
        .resizable(true)
        .default_width(WIDTH)
        .max_width(WIDTH)
        .min_width(WIDTH)
        .default_height(440.0)
        .default_pos(crate::ui::center_pos(ui.ctx()))
        .title_frame(theme::title_frame(ui))
        .show(ui.ctx(), |ui| {
            // Width is pinned, not merely defaulted. Inside a fresh window
            // `available_width()` can be the whole screen on the first pass,
            // so a search box sized from it stretched the window edge to edge
            // and it never shrank back.
            ui.set_width(WIDTH - 32.0);
            // The buttons are laid out from the right edge first, and the
            // search box takes exactly what is left. Giving the box a guessed
            // `WIDTH - 210` left the row 11-23 px wider than the body - three
            // item gaps that nobody counted - and since `Resize` only grows,
            // the window followed and clipped `+ Folder`.
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::ghost(ui, t!("+ Folder")).clicked() {
                        actions.new_folder = Some(String::new());
                    }
                    if theme::ghost(ui, t!("+ New")).clicked() {
                        actions.new_session = Some(Protocol::Ssh);
                    }
                    let count = sessions.len();
                    ui.label(
                        RichText::new(tl!("{0} saved", count))
                            .size(11.0)
                            .color(theme::muted(ui)),
                    );
                    ui.add(
                        theme::field(query)
                            .hint_text(t!("Search bookmarks"))
                            .desired_width(ui.available_width()),
                    );
                });
            });
            ui.add_space(6.0);

            let needle = query.trim();
            let rows: Vec<(usize, &Session)> = sessions
                .iter()
                .enumerate()
                .filter(|(_, session)| {
                    needle.is_empty()
                        || fuzzy_match(&session.name, needle)
                        || fuzzy_match(&session.host, needle)
                        || fuzzy_match(&session.username, needle)
                        || fuzzy_match(&session.folder, needle)
                })
                .collect();

            if rows.is_empty() {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(if sessions.is_empty() {
                            t!("No saved bookmarks yet")
                        } else {
                            t!("No bookmark matches that")
                        })
                        .size(12.0)
                        .color(theme::muted(ui)),
                    );
                    if sessions.is_empty() {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(t!(
                                "Use Session > New SSH session to save one, and it will be listed here."
                            ))
                            .size(11.0)
                            .color(theme::muted(ui)),
                        );
                    }
                });
                return;
            }

            let (accent, muted) = (theme::accent(ui), theme::muted(ui));
            ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (index, session) in rows {
                        let on = live.iter().any(|target| *target == session.target());
                        let card = theme::card_with(ui, 10).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if needle.is_empty() {
                                    let grip = ui.add(
                                        egui::Label::new(
                                            RichText::new("\u{2630}").size(12.0).color(muted),
                                        )
                                        .sense(Sense::click_and_drag()),
                                    );
                                    if grip.drag_started() {
                                        grip.dnd_set_drag_payload(index);
                                    }
                                    grip.on_hover_cursor(egui::CursorIcon::Grab)
                                        .on_hover_text(t!(
                                            "Drag to reorder; dropping on another bookmark also moves it into that folder"
                                        ));
                                }
                                ui.label(
                                    RichText::new(session.protocol.icon())
                                        .size(13.0)
                                        .color(if on { accent } else { muted }),
                                );
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(session.title())
                                            .size(12.5)
                                            .strong()
                                            .color(ui.visuals().text_color()),
                                    );
                                    // The address is the row's real identity: a
                                    // list of three sessions called "服务器" is
                                    // told apart by where they point.
                                    let place = if session.host.is_empty() {
                                        tr(session.protocol.label()).to_string()
                                    } else {
                                        format!(
                                            "{}@{}:{}",
                                            session.username, session.host, session.port
                                        )
                                    };
                                    let detail = if session.folder.is_empty() {
                                        place
                                    } else {
                                        format!("{} \u{00b7} {}", session.folder, place)
                                    };
                                    ui.label(
                                        RichText::new(detail).size(11.0).color(muted),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button(t!("Delete")).clicked() {
                                            actions.delete = Some(index);
                                        }
                                        if ui.small_button(t!("Edit")).clicked() {
                                            actions.edit = Some(index);
                                        }
                                        if theme::primary(ui, t!("Connect")).clicked() {
                                            actions.connect = Some(index);
                                        }
                                        if on {
                                            ui.label(
                                                RichText::new(t!("live"))
                                                    .size(10.0)
                                                    .color(accent),
                                            );
                                        }
                                    },
                                );
                            });
                        });
                        if needle.is_empty() {
                            if let Some(moved) = card.response.dnd_release_payload::<usize>() {
                                if *moved != index {
                                    let pointer_y = ui
                                        .ctx()
                                        .pointer_latest_pos()
                                        .map_or(card.response.rect.center().y, |pos| pos.y);
                                    let before = pointer_y < card.response.rect.center().y;
                                    actions.reorder = Some((
                                        *moved,
                                        if before { index } else { index + 1 },
                                        session.folder.clone(),
                                    ));
                                }
                            }
                        }
                        ui.add_space(4.0);
                    }
                });
        });

    // Raise the window on its first frame: opened from a menu or a shortcut,
    // egui otherwise leaves the terminal above it and Escape goes to the shell.
    match &shown {
        Some(r) if shown_open => {
            theme::raise_window_once(ui.ctx(), "bookmarks", r.response.layer_id)
        }
        _ => theme::forget_window(ui.ctx(), "bookmarks"),
    }
    // Escape closes this window only when it is the thing on top. Read
    // bare, `ui.input` is the frame's whole event list, so an Escape typed
    // into the terminal shut a window the user was not looking at.
    let escaped = shown.is_some_and(|r| theme::escape_closes(ui, r.response.layer_id));
    if escaped {
        theme::forget_window(ui.ctx(), "bookmarks");
    }
    if !shown_open || escaped {
        actions.close = true;
    }
    *open = shown_open && !actions.close;
    actions
}
