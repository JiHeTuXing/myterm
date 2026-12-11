//! The session browser on the left: a searchable folder tree of saved sessions.

use std::collections::{BTreeMap, HashSet};

use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Response, RichText, Sense, Ui, Vec2};

use crate::config::{Protocol, Session};
use crate::i18n::tr;
use crate::{t, tl};
use crate::ui::theme;
use crate::util::fuzzy_match;

/// What the user did to the tree; the app turns these into state changes.
#[derive(Debug, Default)]
pub struct Actions {
    /// Move the session sidebar to the opposite side of the window.
    pub swap_side: bool,
    /// Hide the sidebar from its own header button.
    pub hide: bool,
    pub connect: Vec<usize>,
    pub edit: Option<usize>,
    pub delete: Option<usize>,
    pub duplicate: Option<usize>,
    pub new_session: Option<(Protocol, String)>,
    pub new_folder: Option<String>,
    pub rename_folder: Option<String>,
    pub delete_folder: Option<String>,
    /// A session was dragged onto a folder: `(session, destination path)`. An
    /// empty path means the top level.
    pub move_to: Option<(usize, String)>,
    /// A session was dragged onto another session: `(session, gap index,
    /// destination folder)`. The gap is in the old flat list; the folder is
    /// the target row's folder, so dropping across folders also re-files it.
    pub reorder: Option<(usize, usize, String)>,
    pub open_settings: bool,
}

/// A row the user right-clicked, so the app can show a menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Session(usize),
    Folder(String),
}

#[derive(Default)]
pub struct Sidebar {
    expanded: HashSet<String>,
    filter: String,
    menu: Option<Target>,
}

/// In-memory tree built from the flat session list.
#[derive(Default)]
struct Branch {
    name: String,
    path: String,
    folders: BTreeMap<String, Branch>,
    sessions: Vec<usize>,
}

impl Branch {
    fn insert(&mut self, parts: &[&str], index: usize) {
        match parts.split_first() {
            None => self.sessions.push(index),
            Some((head, rest)) => {
                let child = self
                    .folders
                    .entry((*head).to_string())
                    .or_insert_with(|| Branch {
                        name: (*head).to_string(),
                        path: if self.path.is_empty() {
                            (*head).to_string()
                        } else {
                            format!("{}/{}", self.path, head)
                        },
                        ..Default::default()
                    });
                child.insert(rest, index);
            }
        }
    }

    /// Make sure the folder nodes along `parts` exist, with no session in them.
    fn touch(&mut self, parts: &[&str]) {
        let Some((head, rest)) = parts.split_first() else {
            return;
        };
        let child = self.folders.entry((*head).to_string()).or_insert_with(|| Branch {
            name: (*head).to_string(),
            path: if self.path.is_empty() {
                (*head).to_string()
            } else {
                format!("{}/{}", self.path, head)
            },
            ..Default::default()
        });
        child.touch(rest);
    }

    fn matches(&self, filter: &str, sessions: &[Session]) -> bool {
        filter.is_empty()
            || fuzzy_match(&self.name, filter)
            || self
                .sessions
                .iter()
                .any(|i| session_matches(&sessions[*i], filter))
            || self.folders.values().any(|f| f.matches(filter, sessions))
    }
}

fn session_matches(session: &Session, filter: &str) -> bool {
    fuzzy_match(&session.name, filter)
        || fuzzy_match(&session.host, filter)
        || fuzzy_match(&session.username, filter)
}

impl Sidebar {
    /// Draw the panel and report what happened.
    ///
    /// `folders` is the store's list of paths, which is what makes an empty
    /// folder visible: the tree below is built from sessions, so a folder with
    /// nothing in it would otherwise not exist to drop a bookmark onto.
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        sessions: &[Session],
        folders: &[String],
        live: &[String],
    ) -> Actions {
        let mut actions = Actions::default();
        let width = ui.available_width();
        let muted = theme::muted(ui);

        // The panel header carries the one set of actions: a second row of
        // "+ SSH / + SFTP" buttons at the bottom only repeated what the menu
        // bar and the right-click menu already offer.

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(tl!("Sessions"))
                    .size(12.5)
                    .strong()
                    .color(ui.visuals().text_color()),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // The panel's own switch, next to the panel it hides. It used
                // to live in the tab strip, which put it on the far side of the
                // window whenever the list was docked on the right.
                if theme::ghost(ui, "\u{2630}")
                    .on_hover_text(t!("Hide the session list"))
                    .clicked()
                {
                    actions.hide = true;
                }
                if theme::ghost(ui, "\u{21c4}")
                    .on_hover_text(t!("Move this panel to the other side"))
                    .clicked()
                {
                    actions.swap_side = true;
                }
                // Two entries: a bookmark, or a folder to put one in. The
                // protocol is chosen inside the bookmark dialog, so listing
                // SSH / SFTP / SCP / local here only repeated a field the user
                // was about to be asked for anyway.
                ui.menu_button(t!("+"), |ui| {
                    if ui.button(t!("New bookmark")).clicked() {
                        actions.new_session = Some((Protocol::Ssh, String::new()));
                        ui.close();
                    }
                    if ui.button(t!("New folder")).clicked() {
                        actions.new_folder = Some(String::new());
                        ui.close();
                    }
                });
            });
            let count = sessions.len().to_string();
            theme::badge(ui, &count, muted, ui.visuals().widgets.hovered.weak_bg_fill);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::ghost(ui, t!("\u{2699}"))
                    .on_hover_text(t!("Settings"))
                    .clicked()
                {
                    actions.open_settings = true;
                }
            });
        });
        ui.add_sized(
            [width, 24.0],
            egui::TextEdit::singleline(&mut self.filter)
                .hint_text(t!("Search bookmarks"))
                .vertical_align(egui::Align::Center),
        );
        ui.add_space(2.0);
        theme::hairline(ui);
        ui.add_space(4.0);

        let mut root = Branch::default();
        for path in folders {
            let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
            root.touch(&parts);
        }
        for (index, session) in sessions.iter().enumerate() {
            root.insert(&session.folder_parts(), index);
        }

        // The blank part of the panel is also a target: right-clicking there
        // creates at the top level, and dropping there files a session out of
        // whatever folder it is in. Without this the only way to un-file a
        // session would be to edit its folder by hand.
        let background = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.tree(ui, &root, sessions, live, &mut actions);
                // Something has to be allocated under the rows for a
                // right-click to land on, or the empty half of the panel
                // belongs to no widget and swallows nothing.
                let rest = ui.available_height().max(60.0);
                let (rect, response) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), rest), Sense::click());
                (rect, response)
            })
            .inner;

        if let Some(moved) = dropped_session(&background.1) {
            actions.move_to = Some((moved, String::new()));
        }
        background.1.context_menu(|ui| {
            folder_menu(ui, "", &mut actions);
        });

        actions
    }
    fn tree(
        &mut self,
        ui: &mut Ui,
        branch: &Branch,
        sessions: &[Session],
        live: &[String],
        actions: &mut Actions,
    ) {
        if !branch.matches(&self.filter, sessions) {
            return;
        }
        for folder in branch.folders.values() {
            let open = self.expanded.contains(&folder.path) || !self.filter.is_empty();
            let glyph = if open { "\u{25be}" } else { "\u{25b8}" };
            let response = row(
                ui,
                &format!("{glyph} \u{1f4c1}"),
                &folder.name,
                "",
                false,
                Sense::click(),
            )
            .on_hover_text(&folder.path);
            if response.clicked() {
                if open {
                    self.expanded.remove(&folder.path);
                } else {
                    self.expanded.insert(folder.path.clone());
                }
            }
            if response.secondary_clicked() {
                self.menu = Some(Target::Folder(folder.path.clone()));
            }
            response.context_menu(|ui| folder_menu(ui, &folder.path, actions));

            // A folder is a drop target for a session dragged from anywhere in
            // the tree. `dnd_drop_zone` highlights it while something is in
            // the air, so it is obvious where the session would land.
            if let Some(moved) = dropped_session(&response) {
                actions.move_to = Some((moved, folder.path.clone()));
                // A folder that just received something should be open, or the
                // session disappears into a closed branch and reads as deleted.
                self.expanded.insert(folder.path.clone());
            }

            if open {
                ui.indent(egui::Id::new(&folder.path), |ui| {
                    self.tree(ui, folder, sessions, live, actions);
                });
            }
        }

        for index in branch.sessions.iter().copied() {
            let session = &sessions[index];
            if !self.filter.is_empty() && !session_matches(session, &self.filter) {
                continue;
            }
            let title = session.title();
            // A session named after its own host does not need it twice.
            let note = if session.host.is_empty() {
                tr(session.protocol.label()).to_string()
            } else if title.contains(&session.host) {
                session.port.to_string()
            } else {
                format!("{}:{}", session.host, session.port)
            };
            let on = live.iter().any(|target| *target == session.target());
            let tip = format!(
                "{}\n{}:{}\n{}\n{}\n{}",
                session.target(),
                session.host,
                session.port,
                t!("Double-click to connect"),
                t!("Drag onto a folder to file it"),
                t!("Drag to reorder; dropping on another bookmark also moves it into that folder")
            );
            // One response carries both gestures. Asking for `drag` with a
            // second `ui.interact` on the same rect looked harmless and was
            // not: the later registration wins the pointer, so the drag widget
            // swallowed every click and right-click on the row and the list
            // stopped responding to anything but dragging.
            let response = row(
                ui,
                session.protocol.icon(),
                &title,
                &note,
                on,
                Sense::click_and_drag(),
            )
            .on_hover_text(tip);
            if response.dragged() || response.drag_started() {
                response.dnd_set_drag_payload(index);
            }
            if let Some(moved) = dropped_session(&response) {
                if moved != index {
                    let pointer_y = ui
                        .ctx()
                        .pointer_latest_pos()
                        .map_or(response.rect.center().y, |pos| pos.y);
                    let before = pointer_y < response.rect.center().y;
                    actions.reorder = Some((
                        moved,
                        if before { index } else { index + 1 },
                        session.folder.clone(),
                    ));
                }
            }
            if response.double_clicked() {
                actions.connect.push(index);
            }
            if response.secondary_clicked() {
                self.menu = Some(Target::Session(index));
            }
            response.context_menu(|ui| session_menu(ui, index, actions));
        }
    }

    /// Open the folders along `path`, so a newly created one is visible.
    pub fn expand(&mut self, path: &str) {
        let mut prefix = String::new();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            prefix = if prefix.is_empty() {
                part.to_string()
            } else {
                format!("{prefix}/{part}")
            };
            self.expanded.insert(prefix.clone());
        }
    }

    /// Carry the expanded state across a folder rename.
    ///
    /// `expanded` holds paths, so after `Old` becomes `New` every entry under
    /// the old prefix is stale and the renamed branch reads as collapsed.
    pub fn rename_path(&mut self, old: &str, new: &str) {
        let old = old.trim_matches('/');
        let new = new.trim_matches('/');
        if old.is_empty() || new.is_empty() || old == new {
            return;
        }
        let moved: Vec<String> = self
            .expanded
            .iter()
            .filter_map(|path| {
                let path = path.trim_matches('/');
                if path == old {
                    Some(new.to_string())
                } else {
                    path.strip_prefix(&format!("{old}/"))
                        .map(|rest| format!("{new}/{rest}"))
                }
            })
            .collect();
        self.expanded.retain(|path| {
            let path = path.trim_matches('/');
            !(path == old || path.starts_with(&format!("{old}/")))
        });
        self.expanded.extend(moved);
    }

    /// The row currently showing a context menu, if any.
    pub fn menu_target(&self) -> Option<&Target> {
        self.menu.as_ref()
    }
}

/// One row of the session tree.
///
/// Painted by hand so the highlight spans the whole panel: a hit target only as
/// wide as the text is maddening to aim at, and the row reads as a row.
fn row(
    ui: &mut Ui,
    glyph: &str,
    title: &str,
    note: &str,
    selected: bool,
    sense: Sense,
) -> Response {
    let v = ui.visuals();
    let (hover, accent_dim, accent, muted, text) = (
        v.widgets.hovered.weak_bg_fill,
        theme::accent_dim(ui),
        theme::accent(ui),
        theme::muted(ui),
        v.text_color(),
    );
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 25.0), sense);
    if selected {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(7), accent_dim);
    } else if response.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(7), hover);
    }
    let y = rect.center().y;
    let font = FontId::proportional(12.5);
    let mark = ui.painter().text(
        Pos2::new(rect.left() + 5.0, y),
        Align2::LEFT_CENTER,
        glyph,
        font.clone(),
        if selected { accent } else { muted },
    );
    // Both strings are measured for real, because the font is proportional and
    // a Chinese name is twice as wide per character as the address beside it.
    //
    // When the two together do not fit - which is the normal case at the
    // default 250-point panel and a Chinese name - the address wins the space
    // it needs and the name is cut. A row's job is to say which host it is, and
    // two sessions called "服务器" are told apart by 192.0.2.10, not by the
    // name. The ellipsis keeps it visible that the name is short of its full
    // text, and the hover tip still has both in full.
    let name_left = mark.right() + 6.0;
    let gap = 10.0;
    // The right edge is the *visible* one, not the allocated one. The row's
    // rect can be wider than the panel's clip rect, and painting to the rect
    // edge put the tail of the address outside the clip, which cut it in half
    // with no ellipsis - the exact symptom this code is here to avoid.
    let right = rect.right().min(ui.clip_rect().right()) - 8.0;
    let measure = |text: &str| -> f32 {
        ui.painter()
            .layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x
    };
    let available = (right - name_left).max(0.0);
    let note_width = measure(note);
    // The address takes what it needs, up to all of the row: it is the part
    // that identifies the host. Only a very long one is cut, and only to leave
    // the name enough room to be recognisable.
    let note_room = note_width.min((available - 12.0).max(0.0));
    let shown_note = if note.is_empty() {
        String::new()
    } else {
        crate::util::truncate_to_width(note, note_room, &measure)
    };
    let note_taken = if shown_note.is_empty() {
        0.0
    } else {
        measure(&shown_note) + gap
    };
    let name_room = (available - note_taken).max(0.0);
    let shown_name = crate::util::truncate_to_width(title, name_room, &measure);
    ui.painter().text(
        Pos2::new(name_left, y),
        Align2::LEFT_CENTER,
        shown_name,
        font.clone(),
        text,
    );
    if !shown_note.is_empty() {
        ui.painter().text(
            // The same edge the measurement used, or the address is truncated
            // to one width and drawn at another.
            Pos2::new(right, y),
            Align2::RIGHT_CENTER,
            shown_note,
            font,
            muted,
        );
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn session_menu(ui: &mut Ui, index: usize, actions: &mut Actions) {
    if ui.button(t!("Connect")).clicked() {
        actions.connect.push(index);
        ui.close();
    }
    if ui.button(t!("Edit session")).clicked() {
        actions.edit = Some(index);
        ui.close();
    }
    if ui.button(t!("Duplicate")).clicked() {
        actions.duplicate = Some(index);
        ui.close();
    }
    ui.separator();
    if ui.button(t!("Delete")).clicked() {
        actions.delete = Some(index);
        ui.close();
    }
}

fn folder_menu(ui: &mut Ui, path: &str, actions: &mut Actions) {
    // The same menu serves the blank panel, where `path` is empty: creating
    // there means the top level, and there is no folder to rename or delete.
    let at_root = path.is_empty();
    let new_label = if at_root {
        t!("New bookmark")
    } else {
        t!("New SSH session here")
    };
    if ui.button(new_label).clicked() {
        actions.new_session = Some((Protocol::Ssh, path.to_string()));
        ui.close();
    }
    let folder_label = if at_root {
        t!("New folder")
    } else {
        t!("New subfolder")
    };
    if ui.button(folder_label).clicked() {
        actions.new_folder = Some(path.to_string());
        ui.close();
    }
    if at_root {
        return;
    }
    ui.separator();
    if ui.button(t!("Rename folder")).clicked() {
        actions.rename_folder = Some(path.to_string());
        ui.close();
    }
    if ui.button(t!("Delete folder")).clicked() {
        actions.delete_folder = Some(path.to_string());
        ui.close();
    }
}

/// The session index dropped on this widget, if a drag ended here.
///
/// `Response::dnd_release_payload` only answers on the frame the button is
/// released and only for the widget the pointer is over, so a drop is a single
/// event rather than something that fires on every frame the pointer happens
/// to cross a folder.
fn dropped_session(response: &Response) -> Option<usize> {
    response.dnd_release_payload::<usize>().map(|index| *index)
}


#[cfg(test)]
mod tests {
    use super::*;
    fn screen() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 500.0),
            )),
            ..Default::default()
        }
    }

    /// A session row's response must sense clicks as well as drags.
    ///
    /// Drag support was bolted on with a second `ui.interact` over the row's
    /// rect. egui hands the pointer to whichever widget registered last, so a
    /// drag-only target on top of the row swallowed every click and
    /// right-click: the list looked normal and answered nothing at all. One
    /// response carrying both gestures is the fix, and this pins the property
    /// that broke rather than the pixels.
    #[test]
    fn a_session_row_senses_clicks_and_drags_in_one_response() {
        let ctx = egui::Context::default();
        let mut sense: Option<egui::Sense> = None;
        let mut output = ctx.run_ui(screen(), |ui| {
            ui.set_width(250.0);
            // The exact call a session row makes.
            let response = row(ui, "x", "prod", "10.0.0.1:22", false, egui::Sense::click_and_drag());
            sense = Some(response.sense);
        });
        output.textures_delta.clear();
        let sense = sense.expect("the row was drawn");
        assert!(sense.contains(egui::Sense::CLICK), "a session row has to take clicks");
        assert!(sense.contains(egui::Sense::DRAG), "and be draggable onto a folder");
    }
}
