//! Modal dialogs: session properties, credentials, host keys, tunnels, settings.

use egui::{CornerRadius, FontId, RichText, Sense, Ui, Vec2};

use crate::config::{Config, Protocol, Session, Tunnel, TunnelKind, WorkspaceMapping};
use crate::i18n::{tr, Lang};
use crate::ssh::client::{Challenge, HostKeyInfo, Reply, Trust};
use crate::ssh::transfer::{Phase, Queue};
use crate::{t, tl};
use crate::ui::theme;
use crate::util::{human_rate, human_size};

/// Result of the session properties dialog.
#[derive(Debug, PartialEq)]
pub enum EditorOutcome {
    Keep,
    Save(Session),
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorTab {
    Session,
    Tunnel,
    Advanced,
    Workspace,
}

/// The session properties window: create a new session or edit a saved one.
pub struct SessionEditor {
    pub session: Session,
    pub title: String,
    tab: EditorTab,
    show_password: bool,
    /// Mirrors "Save password"; the value is cleared on save when false.
    pub store_password: bool,
    /// What the checkbox said when the editor opened.
    ///
    /// The global setting only seeds a bookmark that has never been asked; a
    /// bookmark that already holds a password keeps it, and editing its name
    /// must not clear it just because "save passwords" is switched off
    /// globally. Only an explicit untick clears it.
    store_password_initial: bool,
    /// A private-key picker running on a worker thread.
    ///
    /// The dialog blocks the thread that asks; asking here froze the whole
    /// window - the editor included - until the user answered.
    key_dialog: Option<crate::ui::file_dialog::Pending>,
    /// A folder picker for one directory-mapping row, and which row.
    folder_dialog: Option<(usize, crate::ui::file_dialog::Pending)>,
}

impl SessionEditor {
    pub fn new(session: Session, title: impl Into<String>) -> Self {
        Self {
            session,
            title: title.into(),
            tab: EditorTab::Session,
            show_password: false,
            store_password: true,
            store_password_initial: true,
            key_dialog: None,
            folder_dialog: None,
        }
    }

    /// Seed the "Save password" box from `Config::store_passwords`.
    pub fn with_store_passwords(mut self, store: bool) -> Self {
        // The bookmark's own choice wins when it has one; the global setting
        // only seeds a bookmark that has never been asked.
        self.store_password = if self.session.save_password {
            store
        } else {
            false
        };
        self.store_password_initial = self.store_password;
        self
    }

    /// Draw the dialog.
    pub fn show(&mut self, ui: &mut Ui) -> EditorOutcome {
        let mut close = false;
        let mut save = false;
        let mut open = true;
        let shown = egui::Window::new(&self.title)
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(Vec2::new(520.0, 420.0))
            .default_pos(crate::ui::center_pos(ui.ctx()))
            .title_frame(theme::title_frame(ui))
            .show(ui.ctx(), |ui| {
                // A segmented control for the session form.
                let pages = [
                    (t!("Session"), EditorTab::Session),
                    (t!("Tunnel"), EditorTab::Tunnel),
                    (t!("Advanced SSH settings"), EditorTab::Advanced),
                    (t!("Reverse workspace"), EditorTab::Workspace),
                ];
                let current = pages
                    .iter()
                    .position(|(_, page)| *page == self.tab)
                    .unwrap_or(0);
                let labels: Vec<&str> = pages.iter().map(|(label, _)| *label).collect();
                if let Some(index) = theme::segmented(ui, &labels, current) {
                    self.tab = pages[index].1;
                }
                ui.add_space(4.0);

                egui::ScrollArea::vertical()
                    .auto_shrink([false, true])
                    .max_height(520.0)
                    .show(ui, |ui| match self.tab {
                        EditorTab::Session => self.session_tab(ui),
                        EditorTab::Tunnel => self.tunnel_tab(ui),
                        EditorTab::Advanced => self.advanced_tab(ui),
                        EditorTab::Workspace => self.workspace_tab(ui),
                    });

                theme::hairline(ui);
                ui.horizontal_wrapped(|ui| {
                    if theme::primary(ui, t!("OK")).clicked() {
                        save = true;
                        close = true;
                    }
                    if ui.button(tl!("Cancel")).clicked() {
                        close = true;
                    }
                });
            });
        match &shown {
            Some(r) if !close && open => {
                theme::raise_window_once(ui.ctx(), "session-editor", r.response.layer_id)
            }
            _ => theme::forget_window(ui.ctx(), "session-editor"),
        }
        if shown.is_some_and(|r| theme::escape_closes(ui, r.response.layer_id)) {
            close = true;
        }
        if save {
            self.session.save_password = self.store_password;
            // Cleared only when the user unticked it here. Unticking is a
            // decision; the checkbox merely being off because the global
            // setting is off is not, and clearing on that wiped the password of
            // a bookmark the user only renamed.
            if self.store_password_initial && !self.store_password {
                self.session.password.clear();
            }
            EditorOutcome::Save(self.session.clone())
        } else if close || !open {
            EditorOutcome::Cancel
        } else {
            EditorOutcome::Keep
        }
    }

    fn session_tab(&mut self, ui: &mut Ui) {
        let s = &mut self.session;
        egui::Grid::new("session-basic")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .striped(true)
            .show(ui, |ui| {
                ui.label(t!("Session name"));
                ui.add_sized([300.0, theme::field_height(ui)], theme::field(&mut s.name));
                ui.end_row();

                ui.label(t!("Protocol"));
                // Every kind a bookmark can be, so one "New bookmark" dialog
                // covers the lot: the protocol is a property of the bookmark,
                // not something to pick from the menu first.
                let kinds = [
                    Protocol::Ssh,
                    Protocol::Sftp,
                    Protocol::Scp,
                    Protocol::Local,
                ];
                let names: Vec<&str> = kinds.iter().map(|kind| tr(kind.label())).collect();
                let current = kinds
                    .iter()
                    .position(|kind| *kind == s.protocol)
                    .unwrap_or(0);
                if let Some(index) = theme::segmented(ui, &names, current) {
                    s.protocol = kinds[index];
                }
                ui.end_row();

                let remote = s.protocol.is_remote();
                ui.label(t!("Remote host"));
                ui.add_enabled_ui(remote, |ui| {
                    ui.add_sized(
                        [300.0, theme::field_height(ui)],
                        theme::field(&mut s.host).hint_text(t!("example.com")),
                    );
                });
                ui.end_row();

                ui.label(t!("Port"));
                ui.add_enabled_ui(remote, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut s.port)
                            .speed(1)
                            .range(1..=u16::MAX),
                    );
                });
                ui.end_row();

                ui.label(t!("Username"));
                ui.add_enabled_ui(remote, |ui| {
                    ui.add_sized(
                        [300.0, theme::field_height(ui)],
                        theme::field(&mut s.username),
                    );
                });
                ui.end_row();

                ui.label(t!("Password"));
                ui.add_enabled_ui(remote, |ui| {
                    ui.horizontal(|ui| {
                        let field = if self.show_password {
                            theme::field(&mut *s.password)
                        } else {
                            theme::field(&mut *s.password).password(true)
                        };
                        ui.add_sized(
                            [238.0, theme::field_height(ui)],
                            field.hint_text(t!("leave empty to be asked on connect")),
                        );
                        ui.toggle_value(&mut self.show_password, t!("\u{1f441}"))
                            .on_hover_text(t!("Show / hide the password"));
                    });
                });
                ui.end_row();

                ui.label(t!("Save password"));
                ui.add_enabled_ui(remote, |ui| {
                    ui.checkbox(&mut self.store_password, t!("Keep it in the session list"));
                });
                ui.end_row();

                ui.label(t!("Folder"));
                ui.add_sized(
                    [300.0, theme::field_height(ui)],
                    theme::field(&mut s.folder).hint_text(t!("Optional")),
                );
                ui.end_row();

                // A local bookmark has no host to ask for, and the one thing it
                // does want - which shell - has no other field to live in.
                if s.protocol == Protocol::Local {
                    ui.label(t!("Shell"));
                    ui.add_sized(
                        [300.0, theme::field_height(ui)],
                        theme::field(&mut s.local_shell).hint_text(t!("$SHELL")),
                    );
                    ui.end_row();
                }

                if s.protocol == Protocol::Scp {
                    ui.label(t!("SCP direction"));
                    ui.horizontal(|ui| {
                        ui.selectable_value(
                            &mut s.scp_direction,
                            crate::config::ScpDirection::Download,
                            "Download",
                        );
                        ui.selectable_value(
                            &mut s.scp_direction,
                            crate::config::ScpDirection::Upload,
                            "Upload",
                        );
                    });
                    ui.end_row();
                    ui.label(t!("Remote path"));
                    ui.add_sized(
                        [300.0, theme::field_height(ui)],
                        theme::field(&mut s.remote_path),
                    );
                    ui.end_row();
                    ui.label(t!("Local path"));
                    ui.add_sized(
                        [300.0, theme::field_height(ui)],
                        theme::field(&mut s.local_path),
                    );
                    ui.end_row();
                }

                if s.protocol == Protocol::Sftp {
                    ui.label(t!("Remote path"));
                    ui.add_sized(
                        [300.0, theme::field_height(ui)],
                        theme::field(&mut s.remote_path),
                    );
                    ui.end_row();
                }
            });
    }

    fn tunnel_tab(&mut self, ui: &mut Ui) {
        let s = &mut self.session;
        ui.checkbox(
            &mut s.auto_tunnels,
            t!("Open the tunnels when the session starts"),
        );
        ui.separator();

        let mut remove: Option<usize> = None;
        // One card per tunnel, its describing line on the full body width.
        //
        // The grid this replaced laid the summary out as *a cell*, and `Grid`
        // has no spanning: a cell in a non-last column is capped at that
        // column's width, so the summary truncated inside the "Type" column and
        // the delete button right-aligned mid-row - and when the label filled
        // that narrow cell the button got no pixels at all and could not be
        // clicked. Laid out directly, the row has the body's width to share.
        for (index, tunnel) in s.tunnels.iter_mut().enumerate() {
            theme::card_with(ui, 8).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for kind in [TunnelKind::Local, TunnelKind::Remote, TunnelKind::Dynamic] {
                        if ui
                            .selectable_label(tunnel.kind == kind, tr(kind.label()))
                            .clicked()
                        {
                            tunnel.kind = kind;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(t!("Listen"));
                    ui.add(
                        egui::DragValue::new(&mut tunnel.listen_port)
                            .speed(1)
                            .range(1..=u16::MAX),
                    );
                    let host_enabled = tunnel.kind != TunnelKind::Dynamic;
                    ui.add_enabled_ui(host_enabled, |ui| {
                        ui.label(t!("to"));
                        let width = (ui.available_width() - 90.0).clamp(80.0, 220.0);
                        ui.add_sized(
                            [width, theme::field_height(ui)],
                            theme::field(&mut tunnel.remote_host),
                        );
                        ui.add(
                            egui::DragValue::new(&mut tunnel.remote_port)
                                .speed(1)
                                .range(1..=u16::MAX),
                        );
                    });
                });
                // The summary and the delete button, on the card's own width:
                // the button is placed first in a right-to-left row so it keeps
                // its size and the label takes what is left.
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button(tl!("\u{1f5d}")).clicked() {
                            remove = Some(index);
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(tunnel.describe())
                                        .size(11.0)
                                        .color(theme::muted(ui)),
                                )
                                .truncate(),
                            )
                            .on_hover_text(tunnel.describe());
                        });
                    });
                });
            });
        }
        if let Some(index) = remove {
            s.tunnels.remove(index);
        }
        if ui.button(tl!("+ Add a tunnel")).clicked() {
            s.tunnels.push(Tunnel::default());
        }
        ui.separator();
        ui.label(t!("Local (L): listen here, forward to the remote target.\nRemote (R): listen on the server, forward back here.\nDynamic (D): SOCKS5 proxy on the local port."));
    }

    fn workspace_tab(&mut self, ui: &mut Ui) {
        // A folder picker asked for by one row's Browse button. Recorded here
        // and started after the borrow ends; the answer is applied on a later
        // frame. Asking on this thread froze the window until it was answered.
        let mut browse_row: Option<usize> = None;
        let remote = self.session.protocol.is_remote();
        let workspace = &mut self.session.workspace;
        ui.add_enabled_ui(remote, |ui| {
            ui.checkbox(&mut workspace.enabled, t!("Share a local directory with the server"));
            ui.add_enabled_ui(workspace.enabled, |ui| {
                ui.checkbox(&mut workspace.mount, t!("Mount directories on the server"));
                ui.weak(t!("Requires sshfs and FUSE on the Linux server, and SSH remote forwarding."));
                // Keep the old single-root fields usable while presenting the
                // new multi-directory mapping editor.
                if workspace.mappings.is_empty() && !workspace.root.trim().is_empty() {
                    workspace.mappings.push(WorkspaceMapping {
                        local_path: workspace.root.clone(),
                        remote_path: "/workspace".into(),
                    });
                }
                ui.label(t!("Directory mappings (client → server)"));
                let mut remove = None;
                for (index, mapping) in workspace.mappings.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add_sized([180.0, theme::field_height(ui)], theme::field(&mut mapping.local_path));
                        if ui.button(tl!("Browse")).clicked() {
                            browse_row = Some(index);
                        }
                        ui.label("→");
                        ui.add_sized([150.0, theme::field_height(ui)], theme::field(&mut mapping.remote_path).hint_text("/workspace/app"));
                        if ui.button(tl!("Remove")).clicked() { remove = Some(index); }
                    });
                }
                if let Some(index) = remove { workspace.mappings.remove(index); }
                if ui.button(tl!("+ Add directory mapping")).clicked() {
                    workspace.mappings.push(WorkspaceMapping {
                        local_path: String::new(),
                        remote_path: format!("/workspace/{}", workspace.mappings.len() + 1),
                    });
                }
                ui.add_space(8.0);
                ui.checkbox(&mut workspace.writable, t!("Allow file modifications"));
                ui.checkbox(&mut workspace.allow_exec, t!("Allow programs to run on this computer"));
                ui.weak(t!("Programs run with your account permissions and may access files outside this directory."));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(t!("Server port (0 = automatic)"));
                    ui.add(egui::DragValue::new(&mut workspace.remote_port).range(0..=u16::MAX));
                });
            });
            ui.separator();
            ui.label(t!("After connecting, copy the server setup command above the terminal to access files, run programs and inspect logs."));
        });
        if let Some(row) = browse_row {
            self.folder_dialog = Some((
                row,
                crate::ui::file_dialog::Pending::start(
                    crate::ui::file_dialog::Request::PickFolder {
                        title: t!("Choose the client folder").to_string(),
                    },
                ),
            ));
        }
        if let Some((row, mut pending)) = self.folder_dialog.take() {
            match pending.poll() {
                Some(crate::ui::file_dialog::Answer::Folder(path)) => {
                    if let Some(mapping) = self.session.workspace.mappings.get_mut(row) {
                        mapping.local_path = path.to_string_lossy().into_owned();
                    }
                }
                None => self.folder_dialog = Some((row, pending)),
                Some(_) => {}
            }
        }
    }

    fn advanced_tab(&mut self, ui: &mut Ui) {
        let mut browse_key = false;
        let s = &mut self.session;
        egui::Grid::new("advanced")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .striped(true)
            .show(ui, |ui| {
                ui.label(t!("Private key (.pem / id_*)"));
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [230.0, theme::field_height(ui)],
                        theme::field(&mut s.private_key),
                    );
                    if ui.button(tl!("Browse")).clicked() {
                        // Asked on a worker thread: the portal blocks whoever
                        // asks, which froze this window until the user
                        // answered. The request is recorded here and started
                        // once the borrow of the session ends.
                        browse_key = true;
                    }
                });
                ui.end_row();

                ui.label(t!("Authentication"));
                ui.checkbox(&mut s.use_agent, t!("Use ssh-agent / Pageant"));
                ui.end_row();

                ui.label(t!("Terminal type (TERM)"));
                ui.add_sized([230.0, theme::field_height(ui)], theme::field(&mut s.term));
                ui.end_row();

                ui.label(t!("Window size"));
                ui.horizontal(|ui| {
                    ui.add(
                        egui::DragValue::new(&mut s.cols)
                            .speed(1)
                            .range(20..=500)
                            .suffix(" cols"),
                    );
                    ui.add(
                        egui::DragValue::new(&mut s.rows)
                            .speed(1)
                            .range(4..=200)
                            .suffix(" rows"),
                    );
                });
                ui.end_row();

                ui.label(t!("Keepalive (seconds, 0 = off)"));
                ui.add(
                    egui::DragValue::new(&mut s.keepalive)
                        .speed(1)
                        .range(0..=600),
                );
                ui.end_row();

                ui.label(t!("Run command instead of shell"));
                ui.add_sized(
                    [230.0, theme::field_height(ui)],
                    theme::field(&mut s.startup_command),
                );
                ui.end_row();

                ui.label(t!("Execute script on start"));
                ui.add_sized(
                    [230.0, theme::field_height(ui)],
                    theme::field(&mut s.startup_script),
                );
                ui.end_row();

                ui.label(t!("SFTP browser"));
                ui.checkbox(
                    &mut s.sftp_panel,
                    t!("Open the file browser with this session"),
                );
                ui.end_row();
            });
        if browse_key {
            // The picker runs on a worker thread; the answer is applied on a
            // later frame, so this window keeps painting while it is open.
            self.key_dialog = Some(crate::ui::file_dialog::Pending::start(
                crate::ui::file_dialog::Request::PickFile {
                    title: t!("Select a private key").to_string(),
                    filter: ("Private keys", &["pem", "key", "ppk", "id_*"]),
                },
            ));
        }
        if let Some(mut pending) = self.key_dialog.take() {
            match pending.poll() {
                Some(crate::ui::file_dialog::Answer::File(path)) => {
                    self.session.private_key = path.to_string_lossy().into_owned();
                }
                None => self.key_dialog = Some(pending),
                Some(_) => {}
            }
        }
    }
}

/// Ask the user to approve a server key.
pub fn host_key_dialog(ui: &mut Ui, info: &HostKeyInfo) -> Option<Trust> {
    let mut decision = None;
    let mut open = true;
    egui::Window::new(if info.is_conflict() {
        "Security warning"
    } else {
        "Unknown host key"
    })
    .open(&mut open)
    .collapsible(false)
    .resizable(false)
    .default_pos(crate::ui::center_pos(ui.ctx()))
    .title_frame(theme::title_frame(ui))
    .show(ui.ctx(), |ui| {
        ui.set_width(430.0);
        let (_, _, bad, muted) = theme::tones(ui);
        if info.is_conflict() {
            ui.label(
                RichText::new(tl!("The host key changed since the last connection."))
                    .strong()
                    .color(bad),
            );
            ui.label(t!("This can mean a man-in-the-middle attack. Only accept the new key if you\nexpect the server to have been reinstalled."));
            ui.monospace(format!("old: {}", info.recorded.as_deref().unwrap_or("?")));
        } else {
            ui.label(t!("The server's identity has not been verified yet."));
        }
        ui.add_space(8.0);
        egui::Frame::canvas(ui.style())
            .inner_margin(10)
            .corner_radius(CornerRadius::same(8))
            .show(ui, |ui| {
                egui::Grid::new("hostkey").num_columns(2).show(ui, |ui| {
                    ui.label(RichText::new(tl!("Host")).size(11.5).color(muted));
                    ui.monospace(format!("{}:{}", info.host, info.port));
                    ui.end_row();
                    ui.label(RichText::new(tl!("Key type")).size(11.5).color(muted));
                    ui.monospace(&info.algorithm);
                    ui.end_row();
                });
                // The fingerprint gets the full width of the card, not the
                // second grid column.
                //
                // A SHA-256 fingerprint is 53 characters, about 371 px at the
                // default monospace size. The second column of a two-column
                // grid is the body minus the label, so it came out around
                // 330 px and the value was still cut - with an ellipsis and a
                // tooltip, in the one dialog whose whole purpose is comparing
                // the string by eye against what the server prints. Below the
                // grid there is room for it on one line.
                ui.label(RichText::new(tl!("Fingerprint")).size(11.5).color(muted));
                ui.add(
                    egui::Label::new(
                        RichText::new(&info.fingerprint).monospace().size(11.0),
                    )
                    .wrap(),
                )
                .on_hover_text(&info.fingerprint);
            });
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if theme::primary(ui, t!("Accept and store")).clicked() {
                decision = Some(Trust::Always);
            }
            if ui.button(tl!("Accept once")).clicked() {
                decision = Some(Trust::Once);
            }
            if ui.button(tl!("Reject")).clicked() {
                decision = Some(Trust::Never);
            }
        });
    });
    if decision.is_none() && !open {
        return Some(Trust::Never);
    }
    decision
}

/// Ask for a password, a key passphrase, or 2FA answers.
pub fn challenge_dialog(
    ui: &mut Ui,
    challenge: &Challenge,
    buffer: &mut ChallengeBuffer,
) -> Option<Reply> {
    let mut answer = None;
    let mut open = true;
    // Which field should answer an Enter. Set while the body is drawn; the
    // button row below reads it.
    let mut field_id: Option<egui::Id> = None;
    let title = match challenge {
        Challenge::Password { host, .. } => t!("Password for {0}", host),
        Challenge::Passphrase { key, .. } => t!("Passphrase for {0}", key.display()),
        Challenge::KeyboardInteractive { host, .. } => t!("Two-factor authentication - {0}", host),
        Challenge::HostKey(_) => t!("Host key").to_string(),
        Challenge::HostKeyNotSaved { .. } => t!("Host key could not be saved").to_string(),
    };
    let (_, _, bad, _) = theme::tones(ui);
    egui::Window::new(title)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_pos(crate::ui::center_pos(ui.ctx()))
        .title_frame(theme::title_frame(ui))
        .show(ui.ctx(), |ui| {
            ui.set_width(380.0);
            match challenge {
                Challenge::Password {
                    host,
                    username,
                    port,
                    incorrect,
                } => {
                    // The port is part of the identity: the same host on 22 and
                    // 2222 are two sessions, and the prompt says which.
                    ui.label(if *port == 22 {
                        format!("{username}@{host}")
                    } else {
                        format!("{username}@{host}:{port}")
                    });
                    if *incorrect {
                        ui.label(RichText::new(tl!("Access denied, try again.")).color(bad));
                    }
                    field_id = Some(field(ui, &mut buffer.secret, false).id);
                }
                Challenge::Passphrase { key, incorrect } => {
                    ui.label(t!("The private key {0} is encrypted.", key.display()));
                    if *incorrect {
                        ui.label(RichText::new(tl!("Wrong passphrase.")).color(bad));
                    }
                    field_id = Some(field(ui, &mut buffer.secret, false).id);
                }
                Challenge::KeyboardInteractive {
                    name,
                    instructions,
                    prompts,
                    ..
                } => {
                    if !name.is_empty() {
                        ui.strong(name);
                    }
                    if !instructions.is_empty() {
                        ui.label(instructions);
                    }
                    while buffer.responses.len() < prompts.len() {
                        buffer.responses.push(String::new());
                    }
                    for (index, prompt) in prompts.iter().enumerate() {
                        // The prompt is server-supplied text, so its length is
                        // not ours to assume: a normal PAM sentence beside a
                        // 220 px field measured 605 px in a 380 px dialog. It
                        // sits on its own line, which also reads better for a
                        // two-factor question.
                        ui.add(egui::Label::new(RichText::new(&prompt.text).size(12.0)).wrap());
                        let response = field(ui, &mut buffer.responses[index], prompt.echo);
                        // The last field takes the Enter: a one-field prompt is
                        // the common case and an Enter there has to submit.
                        field_id = Some(response.id);
                    }
                }
                Challenge::HostKey(_) => {}
                Challenge::HostKeyNotSaved { host, port } => {
                    ui.label(
                        t!(
                            "The host key for {0} was accepted for this connection only. The known-hosts file could not be written, so the next connection will ask again.",
                            if *port == 22 {
                                host.clone()
                            } else {
                                format!("{host}:{port}")
                            }
                        ),
                    );
                }
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                // Enter is scoped to the secret field, not read from the frame.
                //
                // Read globally it fired even when the keyboard had moved to
                // Cancel: the dialog answered OK on the very Enter that
                // activated Cancel, and on the "try again" path the field still
                // held the *previous wrong* secret, so cancelling re-submitted
                // it.
                let entered_in_field =
                    field_id.is_some_and(|id| ui.memory(|m| m.has_focus(id)))
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if theme::primary(ui, t!("OK")).clicked() || entered_in_field {
                    answer = Some(match challenge {
                        Challenge::KeyboardInteractive { .. } => {
                            Reply::Responses(buffer.responses.clone())
                        }
                        Challenge::HostKeyNotSaved { .. } => Reply::Cancel,
                        _ => Reply::Secret(buffer.secret.clone()),
                    });
                }
                if !matches!(challenge, Challenge::HostKeyNotSaved { .. })
                    && ui.button(tl!("Cancel")).clicked()
                {
                    answer = Some(Reply::Cancel);
                }
            });
        });
    if answer.is_none() && !open {
        return Some(Reply::Cancel);
    }
    answer
}

fn field(ui: &mut Ui, value: &mut String, echo: bool) -> egui::Response {
    let mut edit = theme::field(value).desired_width(220.0);
    if !echo {
        edit = edit.password(true);
    }
    let response = ui.add(edit);
    // Grabbing focus on *every* frame reselects the whole value, so each
    // keystroke would replace what was typed before it.
    if !response.has_focus() {
        response.request_focus();
    }
    response
}

/// Answers collected for the current challenge.
#[derive(Default)]
pub struct ChallengeBuffer {
    pub secret: String,
    pub responses: Vec<String>,
}

/// The keyboard-shortcut list: one row per command, with a button that records
/// the next chord pressed.
///
/// Recording rather than typing a chord is the whole point: a person knows the
/// combination by pressing it, and a text box would invite typos that silently
/// unbind a command. `Esc` while recording drops the edit.
fn shortcuts_section(ui: &mut Ui, config: &mut Config) -> bool {
    use crate::shortcuts::{Bindings, Chord, Command};

    let mut changed = false;
    let muted = theme::muted(ui);
    let (_, warn, _, _) = theme::tones(ui);
    let warning = ui
        .ctx()
        .memory(|mem| mem.data.get_temp::<String>(egui::Id::new("shortcut-warning")));
    // The command currently waiting for a key press, if any.
    let recording_id = ui
        .ctx()
        .memory(|mem| mem.data.get_temp::<String>(egui::Id::new("shortcut-recording")));
    let mut set_recording: Option<String> = None;

    let bindings = Bindings::resolve(&config.shortcuts);
    egui::Grid::new("settings-shortcuts")
        .num_columns(2)
        .spacing([14.0, 5.0])
        .striped(true)
        .show(ui, |ui| {
            for command in Command::ALL {
                ui.label(crate::i18n::tr(command.label()));
                let recording = recording_id.as_deref() == Some(command.id());
                let chord = bindings
                    .chord(command)
                    .map(|chord| chord.0.clone())
                    .unwrap_or_else(|| t!("Unbound").to_string());
                let label = if recording {
                    t!("Press a key...").to_string()
                } else {
                    chord
                };
                if ui
                    .add(egui::Button::new(label).min_size(Vec2::new(150.0, 0.0)))
                    .on_hover_text(t!("Click, then press the new combination"))
                    .clicked()
                {
                    set_recording = Some(command.id().to_string());
                }
                ui.end_row();
            }
        });

    if let Some(id) = set_recording.clone() {
        ui.ctx()
            .memory_mut(|mem| mem.data.insert_temp(egui::Id::new("shortcut-recording"), id));
    }
    if let Some(warning) = warning {
        ui.colored_label(warn, warning);
    }

    // While recording, the next key that forms a chord becomes this command's;
    // Escape cancels.
    if let Some(id) = recording_id {
        if let Some(command) = Command::from_id(&id) {
            let pressed = ui.ctx().input(|input| {
                input.events.iter().find_map(|event| match event {
                    egui::Event::Key {
                        key,
                        physical_key: _,
                        pressed: true,
                        modifiers,
                        ..
                    } => Some((*key, *modifiers)),
                    _ => None,
                })
            });
            if let Some((key, modifiers)) = pressed {
                if key == egui::Key::Escape && !modifiers.any() {
                    set_recording = Some(String::new());
                } else if let Some(chord) = Chord::from_press(key, modifiers) {
                    let clash = bindings
                        .commands_bound_to(&chord.0)
                        .into_iter()
                        .find(|other| *other != command);
                    match clash {
                        Some(other) => {
                            // Take it from the command that had it, but say so:
                            // silently clearing a key the user had bound is how
                            // "I bound it and nothing happens" started.
                            config.shortcuts.insert(other.id().to_string(), String::new());
                            config
                                .shortcuts
                                .insert(command.id().to_string(), chord.0.clone());
                            ui.ctx().memory_mut(|mem| {
                                mem.data.insert_temp(
                                    egui::Id::new("shortcut-warning"),
                                    t!(
                                        "{0} was unbound because {1} now uses it",
                                        crate::i18n::tr(other.label()),
                                        chord.0.clone()
                                    )
                                    .to_string(),
                                )
                            });
                            changed = true;
                            set_recording = Some(String::new());
                        }
                        None => {
                            config
                                .shortcuts
                                .insert(command.id().to_string(), chord.0.clone());
                            changed = true;
                            set_recording = Some(String::new());
                        }
                    }
                }
            }
        } else {
            set_recording = Some(String::new());
        }
    }
    if let Some(id) = set_recording {
        if id.is_empty() {
            ui.ctx()
                .memory_mut(|mem| mem.data.remove::<String>(egui::Id::new("shortcut-recording")));
        } else {
            ui.ctx()
                .memory_mut(|mem| mem.data.insert_temp(egui::Id::new("shortcut-recording"), id));
        }
    }

    ui.add_space(4.0);
    ui.label(
        RichText::new(tl!(
            "A bare Ctrl key belongs to the shell, so only Ctrl+Shift, Alt and function keys can be bound."
        ))
        .size(11.0)
        .color(muted),
    );
    if ui.button(tl!("Reset all shortcuts")).clicked() {
        config.shortcuts.clear();
        changed = true;
    }
    changed
}

/// The settings window. Returns whether anything changed; `open` is cleared
/// when the user closes it.
pub fn settings_dialog(
    ui: &mut Ui,
    config: &mut Config,
    open: &mut bool,
    encrypted: bool,
    encryption_manageable: bool,
    security: &mut bool,
    // Set when the lock password dialog should open.
    lock_prompt: &mut bool,
) -> bool {
    *open = true;
    let mut changed = false;
    let (_, warn, _, muted) = theme::tones(ui);
    // Which page is showing. Kept on the context so it survives the window
    // closing and reopening within a session, and so the picker does not reset
    // to the first page every frame.
    let page_id = egui::Id::new("settings-page");
    let mut page = ui.ctx().memory(|mem| mem.data.get_temp::<usize>(page_id)).unwrap_or(0);
    // Escape is the chord recorder's cancel key. Captured before the frame so
    // the recorder can claim it without the same press also closing the window.
    let recording = ui
        .ctx()
        .memory(|mem| mem.data.get_temp::<String>(egui::Id::new("shortcut-recording")))
        .is_some();
    let shown = egui::Window::new(tl!("Settings"))
        .open(open)
        .collapsible(false)
        .resizable(true)
        .default_size(Vec2::new(430.0, 500.0))
        // No `anchor`. An anchored window is re-placed at that anchor every
        // frame, so dragging the title bar moved it for one frame and then it
        // snapped back - the window looked stuck. Placed by the user after the
        // first frame, egui remembers where they put it.
        .default_pos(ui.ctx().content_rect().center() - Vec2::new(215.0, 250.0))
        .title_frame(theme::title_frame(ui))
        .show(ui.ctx(), |ui| {
            // Three pages rather than one long scroll: the settings a person
            // changes repeatedly (language, look) sat above thirty lines about
            // keepalive timers and lock timeouts, and the file grew every time
            // something new was configurable.
            let pages = [t!("General"), t!("Configuration"), t!("Shortcuts")];
            if let Some(picked) = theme::segmented(ui, &pages, page) {
                page = picked;
            }
            ui.add_space(8.0);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| match page {
                    1 => {
                        changed |= config_page(
                            ui,
                            config,
                            encrypted,
                            encryption_manageable,
                            security,
                            lock_prompt,
                            muted,
                            warn,
                        );
                    }
                    2 => {
                        theme::section(ui, tl!("Keyboard shortcuts"));
                        changed |= shortcuts_section(ui, config);
                    }
                    _ => {
                        changed |= general_page(ui, config, muted);
                    }
                });
        });
    match &shown {
        Some(r) if *open => {
            theme::raise_window_once(ui.ctx(), "settings", r.response.layer_id)
        }
        _ => theme::forget_window(ui.ctx(), "settings"),
    }
    if !recording && shown.is_some_and(|r| theme::escape_closes(ui, r.response.layer_id)) {
        *open = false;
        theme::forget_window(ui.ctx(), "settings");
    }
    ui.ctx().memory_mut(|mem| mem.data.insert_temp(page_id, page));
    changed
}

/// The first settings page: language and look.
///
/// The things a person changes on the day they install the program, and then
/// rarely again. Everything with a number in it lives on the next page.
fn general_page(ui: &mut Ui, config: &mut Config, muted: egui::Color32) -> bool {
    let mut changed = false;
    theme::section(ui, tl!("Language"));
    let chosen = Lang::parse(&config.language);
    let labels = [
        t!("System default (auto)"),
        Lang::En.native_name(),
        Lang::Zh.native_name(),
    ];
    let current = match chosen {
        None => 0,
        Some(Lang::En) => 1,
        Some(Lang::Zh) => 2,
    };
    if let Some(index) = theme::segmented(ui, &labels, current) {
        config.language = ["auto", "en", "zh"][index].into();
        changed = true;
    }

    theme::section(ui, tl!("Look"));
    // Four complete looks. Each carries its own terminal palette, so there is
    // nothing here to mis-match.
    const LOOKS: [crate::config::Theme; 4] = [
        crate::config::Theme::Modern,
        crate::config::Theme::Plain,
        crate::config::Theme::Retro,
        crate::config::Theme::Paper,
    ];
    let current = LOOKS
        .iter()
        .position(|look| *look == config.theme)
        .unwrap_or(0);
    let names: Vec<&str> = LOOKS
        .iter()
        .map(|look| crate::i18n::tr(look.label()))
        .collect();
    if let Some(index) = theme::segmented(ui, &names, current) {
        let picked = LOOKS[index];
        if picked != config.theme {
            // The palette follows the look. Leaving it behind meant switching
            // from Paper to Retro kept the light scheme, which then silently
            // fell back to Retro's own - the stored config saying one thing and
            // the window showing another.
            config.theme = picked;
            config.palette = picked.default_palette().to_string();
            changed = true;
        }
    }
    ui.label(
        RichText::new(tl!(
            "Modern is the default. Plain is neutral grey, Retro is amber on warm black, Paper is light."
        ))
        .size(11.0)
        .color(muted),
    );

    // Where the open-tab strip lives. A row of tabs costs a line of terminal
    // height on every window; a column costs width instead, and suits a tall
    // or narrow window.
    ui.add_space(10.0);
    ui.label(RichText::new(tl!("Tab bar")).size(11.5).color(muted));
    let positions = [tl!("Top"), tl!("Side")];
    let labels: Vec<&str> = positions.iter().map(String::as_str).collect();
    let current = match config.tab_bar_position {
        crate::config::TabBarPosition::Top => 0,
        crate::config::TabBarPosition::Side => 1,
    };
    if let Some(index) = theme::segmented(ui, &labels, current) {
        let picked = if index == 1 {
            crate::config::TabBarPosition::Side
        } else {
            crate::config::TabBarPosition::Top
        };
        if picked != config.tab_bar_position {
            config.tab_bar_position = picked;
            changed = true;
        }
    }
    ui.label(
        RichText::new(tl!(
            "Side puts the open tabs in a column beside the session list, which trades width for a line of terminal height."
        ))
        .size(11.0)
        .color(muted),
    );
    // Which edge, but only when there is a column to put somewhere. Its own
    // setting: the session list it used to follow can be hidden, and then the
    // only switch that moved the strip went away with it.
    // The session list's edge, for the same reason: its own switch lives in
    // the list, and hiding the list took it away.
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label(t!("Session list side"));
        let sides = [tl!("Left"), tl!("Right")];
        let labels: Vec<&str> = sides.iter().map(String::as_str).collect();
        let current = usize::from(config.sidebar_on_right);
        if let Some(index) = theme::segmented(ui, &labels, current) {
            let right = index == 1;
            if right != config.sidebar_on_right {
                config.sidebar_on_right = right;
                changed = true;
            }
        }
    });
    if config.tab_bar_position == crate::config::TabBarPosition::Side {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(t!("Strip side"));
            let sides = [tl!("Left"), tl!("Right")];
            let labels: Vec<&str> = sides.iter().map(String::as_str).collect();
            let current = usize::from(config.tab_side_on_right);
            if let Some(index) = theme::segmented(ui, &labels, current) {
                let right = index == 1;
                if right != config.tab_side_on_right {
                    config.tab_side_on_right = right;
                    changed = true;
                }
            }
        });
        changed |= ui
            .checkbox(
                &mut config.tab_side_auto_collapse,
                t!("Collapse the side tab bar to icons until hovered"),
            )
            .changed();
        if config.tab_side_auto_collapse {
            ui.horizontal(|ui| {
                ui.label(t!("Expanded width"));
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut config.tab_side_width)
                            .range(120.0..=320.0)
                            .speed(2.0),
                    )
                    .changed();
            });
        }
    }

    // The palette list is *within* a look now. The old list offered dark and
    // light schemes side by side and let a user pick one that could not be
    // drawn - and then silently swapped it for the theme's own, so "Modern +
    // myterm Light" looked like a control that did nothing. Only schemes that
    // belong to the current look are listed.
    ui.add_space(6.0);
    ui.label(RichText::new(tl!("Colour scheme")).size(11.5).color(muted));
    let effective_palette = config.palette();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 9.0;
        for name in crate::config::Palette::names() {
            let preset = crate::config::Palette::preset(name);
            // Listed only when it belongs to this look's brightness: a light
            // scheme under a dark theme was the "nothing happens" bug.
            if !preset.suits(config.theme) {
                continue;
            }
            let chosen = preset == effective_palette;
            let response = palette_swatch(ui, name, &preset, chosen);
            if response.clicked() {
                config.palette = name.to_string();
                changed = true;
            }
        }
    });
    changed
}

/// The second settings page: the numbers.
fn config_page(
    ui: &mut Ui,
    config: &mut Config,
    encrypted: bool,
    encryption_manageable: bool,
    security: &mut bool,
    lock_prompt: &mut bool,
    muted: egui::Color32,
    warn: egui::Color32,
) -> bool {
    let mut changed = false;
    theme::section(ui, tl!("Terminal"));
    egui::Grid::new("settings-terminal")
        .num_columns(2)
        .spacing([14.0, 7.0])
        .show(ui, |ui| {
            ui.label(t!("Font size"));
            changed |= ui
                .add(
                    egui::DragValue::new(&mut config.font_size)
                        .speed(0.2)
                        .range(8.0..=32.0)
                        .suffix(" px"),
                )
                .on_hover_text(t!("Terminal font size"))
                .changed();
            ui.end_row();

            ui.label(t!("Line spacing"));
            changed |= ui
                .add(
                    egui::DragValue::new(&mut config.line_spacing)
                        .speed(0.05)
                        .range(0.8..=2.5),
                )
                .changed();
            ui.end_row();

            ui.label(t!("Scrollback lines"));
            changed |= ui
                .add(
                    egui::DragValue::new(&mut config.scrollback)
                        .speed(50)
                        .range(0..=200_000),
                )
                .changed();
            ui.end_row();

            let estimate_rows =
                crate::terminal::effective_scrollback(config.scrollback, config.default_cols);
            let estimate_mb = estimate_rows
                .saturating_mul(usize::from(config.default_cols.max(1)))
                .saturating_mul(std::mem::size_of::<vt100::Cell>())
                / (1024 * 1024);
            ui.label(
                egui::RichText::new(t!(
                    "Approximately {0} MB per view at the default width",
                    estimate_mb
                ))
                .size(11.0)
                .color(theme::muted(ui)),
            );
            ui.end_row();
        });
    ui.add_space(2.0);
    changed |= ui
        .checkbox(&mut config.cursor_blink, t!("Blinking cursor"))
        .changed();
    changed |= ui
        .checkbox(&mut config.copy_on_select, t!("Copy on select"))
        .changed();
    changed |= ui
        .checkbox(
            &mut config.right_click_paste,
            t!("Right-click pastes (Shift+right-click opens the menu)"),
        )
        .changed();
    changed |= ui
        .checkbox(
            &mut config.history_suggest,
            t!("Suggest commands from history as you type"),
        )
        .on_hover_text(t!(
            "Commands are recorded either way; this only turns the list off."
        ))
        .changed();

    theme::section(ui, tl!("Default session"));
    egui::Grid::new("settings-default")
        .num_columns(2)
        .show(ui, |ui| {
            ui.label(t!("Username"));
            changed |= ui
                .add_sized(
                    [220.0, theme::field_height(ui)],
                    theme::field(&mut config.default_username),
                )
                .changed();
            ui.end_row();
            ui.label(t!("Port"));
            changed |= ui
                .add(
                    egui::DragValue::new(&mut config.default_port)
                        .speed(1)
                        .range(1..=u16::MAX),
                )
                .changed();
            ui.end_row();
            ui.label(t!("TERM"));
            changed |= ui
                .add_sized(
                    [220.0, theme::field_height(ui)],
                    theme::field(&mut config.default_term),
                )
                .changed();
            ui.end_row();
            ui.label(t!("Keepalive"));
            ui.horizontal(|ui| {
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut config.default_keepalive)
                            .speed(5.0)
                            .range(0..=3600)
                            .suffix(" s"),
                    )
                    .on_hover_text(t!(
                        "Seconds between probes. 0 turns keepalive off entirely."
                    ))
                    .changed();
                ui.label(RichText::new(tl!("0 disables")).size(10.5).color(muted));
            });
            ui.end_row();
            ui.label(t!("Drop after"));
            ui.horizontal(|ui| {
                // The switch that answers "why does it still disconnect": with
                // this on, unanswered probes never end the session, however
                // long the far end stays quiet.
                let mut forever = config.default_keepalive_max == 0;
                if ui.checkbox(&mut forever, t!("never")).changed() {
                    config.default_keepalive_max = if forever { 0 } else { 20 };
                    changed = true;
                }
                if !forever {
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut config.default_keepalive_max)
                                .range(1..=1000),
                        )
                        .on_hover_text(t!(
                            "How many probes may go unanswered before the session is closed."
                        ))
                        .changed();
                }
            });
            ui.end_row();
        });

    theme::section(ui, tl!("Window"));
    // The one switch that can keep a wedged input method from taking the
    // window with it. Takes effect on the next launch, which is the only time
    // winit reads XMODIFIERS.
    changed |= ui
        .checkbox(
            &mut config.use_input_method,
            t!("Use the desktop input method (takes effect after a restart)"),
        )
        .on_hover_text(t!(
            "Turn this off if myterm freezes while a Chinese input method is running. Keyboard input keeps working; the input method does not."
        ))
        .changed();

    // The status bar has no other switch: without this, turning it off (a
    // hand-edited config, or a build that once exposed it) left the only way
    // back in the file itself.
    changed |= ui
        .checkbox(&mut config.show_statusbar, t!("Show the status bar"))
        .changed();

    theme::section(ui, tl!("Behaviour"));
    changed |= ui
        .checkbox(
            &mut config.open_sftp_panel,
            t!("Open the SFTP browser with new sessions"),
        )
        .changed();
    changed |= ui
        .checkbox(
            &mut config.sftp_follow_cwd,
            t!("Start the file browser in follow-the-terminal mode"),
        )
        .changed();
    changed |= ui
        .checkbox(
            &mut config.show_server_monitor,
            t!("Show live server stats in the status bar"),
        )
        .changed();
    changed |= ui
        .checkbox(&mut config.confirm_close, t!("Ask before closing a live tab"))
        .changed();
    changed |= ui
        .checkbox(
            &mut config.store_passwords,
            t!("Save passwords in sessions.toml"),
        )
        .changed();
    changed |= ui
        .checkbox(&mut config.restore_tabs, t!("Reopen tabs on the next launch"))
        .on_hover_text(t!(
            "Restored tabs wait for you to connect; nothing is dialled on its own."
        ))
        .changed();

    theme::section(ui, tl!("File list columns"));
    ui.horizontal(|ui| {
        ui.label(t!("Name width"));
        changed |= ui
            .add(
                egui::DragValue::new(&mut config.browser_name_width)
                    .range(80.0..=600.0)
                    .speed(2.0),
            )
            .on_hover_text(t!("The column can also be widened by dragging its edge in the file list."))
            .changed();
        ui.add_space(10.0);
        ui.label(t!("Size width"));
        changed |= ui
            .add(
                egui::DragValue::new(&mut config.browser_size_width)
                    .range(50.0..=200.0)
                    .speed(1.0),
            )
            .changed();
        if ui.button(tl!("Reset")).clicked() {
            config.browser_name_width = 260.0;
            config.browser_size_width = 78.0;
            config.set_browser_columns(&[
                crate::config::BrowserColumn::Name,
                crate::config::BrowserColumn::Size,
                crate::config::BrowserColumn::Modified,
            ]);
            changed = true;
        }
    });
    ui.add_space(4.0);
    let selected = config.browser_column_kinds();
    ui.label(
        RichText::new(t!(
            "Name is always shown. Other columns can be added; columns that do not fit are hidden with a note."
        ))
        .size(10.5)
        .color(muted),
    );
    ui.horizontal_wrapped(|ui| {
        for column in crate::config::BrowserColumn::ALL {
            let mut on = selected.contains(&column);
            let name = column == crate::config::BrowserColumn::Name;
            let response = ui.add_enabled(
                !name,
                egui::Checkbox::new(&mut on, crate::i18n::tr(column.label())),
            );
            if response.changed() {
                let mut next = selected.clone();
                if on {
                    if !next.contains(&column) {
                        next.push(column);
                    }
                } else {
                    next.retain(|existing| *existing != column);
                }
                config.set_browser_columns(&next);
                changed = true;
            }
        }
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(t!("File browser side"));
        let sides = [tl!("Left"), tl!("Right")];
        let labels: Vec<&str> = sides.iter().map(String::as_str).collect();
        let current = usize::from(!config.sftp_on_left);
        if let Some(index) = theme::segmented(ui, &labels, current) {
            let left = index == 0;
            if config.sftp_on_left != left {
                config.sftp_on_left = left;
                changed = true;
            }
        }
    });

    theme::section(ui, tl!("Screen lock"));
    ui.horizontal(|ui| {
        ui.label(t!("Lock after"));
        let mut minutes = config.lock_after_minutes;
        let mut off = minutes == 0;
        if ui.checkbox(&mut off, t!("Off")).changed() {
            minutes = if off { 0 } else { 10 };
            changed = true;
        }
        if !off {
            // Chosen from a list rather than typed: these are the intervals
            // people actually mean, and a stray zero here would mean "never"
            // by accident.
            let options = [1u64, 5, 10, 15, 30, 60, 120];
            egui::ComboBox::from_id_salt("lock-after")
                .selected_text(t!("{0} min", minutes))
                .show_ui(ui, |ui| {
                    for option in options {
                        if ui
                            .selectable_label(minutes == option, t!("{0} min", option))
                            .clicked()
                        {
                            minutes = option;
                            changed = true;
                        }
                    }
                });
        }
        if minutes != config.lock_after_minutes {
            config.lock_after_minutes = minutes;
            changed = true;
        }
    });
    ui.label(
        RichText::new(tl!(
            "Locking hides the screen only: sessions, transfers and connections keep running."
        ))
        .size(10.5)
        .color(muted),
    );
    // Changing the password is a two-field job: a mistyped lock password with no
    // way to check it would seal the screen, so setting one gets its own dialog
    // with a confirmation.
    let set = !config.lock_password_hash.is_empty();
    ui.horizontal(|ui| {
        ui.label(t!("Lock password"));
        ui.label(
            RichText::new(if set { t!("set") } else { t!("not set") })
                .size(10.5)
                .color(if set { theme::tones(ui).0 } else { muted }),
        );
        let label = if set {
            t!("Change...")
        } else {
            t!("Set...")
        };
        if ui.button(label).clicked() {
            *lock_prompt = true;
            // The window's own body is tagged `Collapsible`, and `ui.close()`
            // finds that first: it would fold the settings away and leave the
            // title bar. Asking for the window closes the whole thing.
            ui.close_kind(egui::UiKind::Window);
        }
    });

    theme::section(ui, tl!("Session file encryption"));
    ui.label(if encrypted {
        t!("Session file is encrypted")
    } else {
        t!("Session file is not encrypted")
    });
    if ui
        .add_enabled(
            encryption_manageable,
            egui::Button::new(tl!("Manage encryption and password")),
        )
        .on_disabled_hover_text(tl!("This window is read-only"))
        .clicked()
    {
        *security = true;
    }
    if config.store_passwords && !encrypted {
        ui.label(
            RichText::new(tl!("Passwords are stored in clear text in sessions.toml."))
                .size(11.5)
                .color(warn),
        );
    }
    changed
}

/// The transfer queue window.
pub fn transfers_dialog(ui: &mut Ui, queue: &Queue) -> bool {
    let mut open = true;
    let shown = egui::Window::new(tl!("Transfers"))
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        // Width is pinned, not defaulted. `default_size` is only a hint on the
        // first frame: the scroll area below asks for all the room it can get,
        // and with `auto_shrink([false, false])` it got the whole screen, so
        // the window opened edge to edge and the rows stretched with it.
        .default_width(520.0)
        .min_width(420.0)
        .max_width(760.0)
        .default_height(300.0)
        .title_frame(theme::title_frame(ui))
        .show(ui.ctx(), |ui| {
            ui.set_width(488.0);
            let jobs = queue.jobs();
            if jobs.is_empty() {
                ui.label(t!("No transfers."));
            }
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let (good, _, bad, _) = theme::tones(ui);
                    let (accent, muted) = (theme::accent(ui), theme::muted(ui));
                    for job in jobs {
                        let state = job.snapshot();
                        theme::card_with(ui, 10).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(job.direction.arrow())
                                        .size(13.0)
                                        .color(accent),
                                );
                                ui.label(RichText::new(tl!("\u{2192}")).size(12.0).color(muted));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        // The button is placed first in a
                                        // right-to-left row, so it keeps its
                                        // width and the paths get what is left.
                                        if !job.is_finished() && ui.small_button(t!("Cancel")).clicked()
                                        {
                                            job.cancel();
                                        }
                                        // The paths are free text - a deep log
                                        // path or a long `~`-expanded pair runs
                                        // past the pinned width, and an
                                        // unbounded label there pushed the
                                        // whole card wider. Each takes half of
                                        // what is left, in the arrow's own
                                        // direction: source first, then target.
                                        // A single `truncate()` label is greedy -
                                        // it claims the whole remaining width,
                                        // so drawing the two in sequence left
                                        // the second one zero pixels wide and
                                        // invisible.
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                let half = (ui.available_width() / 2.0).max(0.0);
                                                ui.add_sized(
                                                    [half, ui.spacing().interact_size.y],
                                                    egui::Label::new(
                                                        RichText::new(&job.source)
                                                            .size(12.0)
                                                            .strong(),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(&job.source);
                                                ui.add_sized(
                                                    [half, ui.spacing().interact_size.y],
                                                    egui::Label::new(
                                                        RichText::new(&job.target)
                                                            .size(12.0)
                                                            .color(muted),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(&job.target);
                                            },
                                        );
                                    },
                                );
                            });
                            // Same on top of the bar as everywhere else: the
                            // fill is a tint, the label keeps its own colour.
                            let tone = match state.phase {
                                Phase::Done => good,
                                Phase::Failed(_) => bad,
                                Phase::Cancelled => muted,
                                _ => accent,
                            };
                            theme::meter(
                                ui,
                                state.percent() / 100.0,
                                ui.available_width(),
                                t!("{0} - {1}", state.phase.label(), state.current),
                                tone,
                            );
                            ui.label(
                                RichText::new(format!(
                                    "{} / {} - {}",
                                    human_size(state.done),
                                    human_size(state.total),
                                    human_rate(state.rate())
                                ))
                                .size(11.0)
                                .color(muted),
                            );
                        });
                        ui.add_space(6.0);
                    }
                });
            if ui.button(tl!("Clear finished")).clicked() {
                queue.clear_finished();
            }
        });
    match &shown {
        Some(r) if open => {
            theme::raise_window_once(ui.ctx(), "transfers", r.response.layer_id)
        }
        _ => theme::forget_window(ui.ctx(), "transfers"),
    }
    if shown.is_some_and(|r| theme::escape_closes(ui, r.response.layer_id)) {
        open = false;
        theme::forget_window(ui.ctx(), "transfers");
    }
    !open
}

/// Set, change or clear the screen-lock password.
///
/// Two fields, because a lock password that was mistyped once would seal the
/// window with no way back in. Returns `Some(saved)` when it should close,
/// where `saved` says whether the configuration changed.
pub fn lock_password_dialog(
    ui: &mut Ui,
    config: &mut Config,
    typed: &mut String,
    repeated: &mut String,
    had_password: bool,
) -> Option<bool> {
    let mut outcome = None;
    let mut close = false;
    let shown = egui::Modal::new(egui::Id::new("lock-password")).show(ui.ctx(), |ui| {
        ui.set_width(360.0);
        ui.label(
            RichText::new(tl!("Screen lock password"))
                .size(14.0)
                .strong(),
        );
        ui.label(
            RichText::new(tl!(
                "Asked for when the window has been idle. It locks the screen, not the sessions."
            ))
            .size(11.0)
            .color(theme::muted(ui)),
        );
        ui.add_space(10.0);
        ui.add_sized(
            [ui.available_width(), theme::field_height(ui)],
            theme::field(typed)
                .password(true)
                .hint_text(t!("new password")),
        );
        ui.add_space(4.0);
        ui.add_sized(
            [ui.available_width(), theme::field_height(ui)],
            theme::field(repeated)
                .password(true)
                .hint_text(t!("repeat it")),
        );
        if !repeated.is_empty() && typed != repeated {
            ui.label(
                RichText::new(tl!("The two do not match"))
                    .size(10.5)
                    .color(theme::tones(ui).2),
            );
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let ready = !typed.is_empty() && typed == repeated;
            if ui.add_enabled(ready, egui::Button::new(t!("Save"))).clicked() {
                let (salt, hash) = crate::config::lock_credentials(typed);
                config.lock_password_salt = salt;
                config.lock_password_hash = hash;
                outcome = Some(true);
                close = true;
            }
            if had_password && ui.button(tl!("Remove lock")).clicked() {
                config.lock_password_hash.clear();
                config.lock_password_salt.clear();
                config.lock_after_minutes = 0;
                outcome = Some(true);
                close = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(tl!("Cancel")).clicked() {
                    close = true;
                }
            });
        });
    });
    // Escape and a click on the backdrop both cancel; typed values are not
    // committed. `should_close` only consumes the key when this is the top
    // modal and no combo box is open above it.
    if shown.should_close() {
        close = true;
    }
    if close {
        typed.clear();
        repeated.clear();
        return Some(outcome.unwrap_or(false));
    }
    None
}

/// The About window.
///
/// Built from three stacked cards rather than one undifferentiated column: who
/// this is, the facts worth copying, and what can be done from here. The plain
/// column it replaced ran a licence, a copyright line, a button, a URL and a
/// settings path together at the same weight, so none of them stood out.
pub fn about_dialog(ui: &mut Ui) -> bool {
    let mut open = true;
    let shown = egui::Window::new(tl!("About myterm"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_pos(crate::ui::center_pos(ui.ctx()))
        .title_frame(theme::title_frame(ui))
        .show(ui.ctx(), |ui| {
            let (muted, text) = (theme::muted(ui), ui.visuals().text_color());
            ui.set_width(400.0);

            // Who this is.
            ui.horizontal(|ui| {
                theme::logo(ui, 52.0);
                ui.add_space(14.0);
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(crate::config::APP_NAME).size(22.0).strong().color(text));
                        ui.add_space(6.0);
                        theme::badge(
                            ui,
                            &format!("v{}", crate::config::APP_VERSION),
                            theme::on_accent(ui),
                            theme::accent(ui),
                        );
                    });
                    ui.label(
                        RichText::new(tl!("SSH / SFTP client"))
                            .size(12.0)
                            .color(muted),
                    );
                });
            });

            ui.add_space(16.0);

            // The facts, as a two-column table so the labels and values line up
            // instead of each line finding its own left edge.
            theme::card_with(ui, 12).show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::Grid::new("about-facts")
                    .num_columns(2)
                    .spacing([18.0, 7.0])
                    .show(ui, |ui| {
                        let mut row = |label: &str, value: String, mono: bool| {
                            ui.label(RichText::new(label).size(11.5).color(muted));
                            let shown = if mono {
                                RichText::new(value).monospace().size(11.0)
                            } else {
                                RichText::new(value).size(11.5)
                            };
                            ui.label(shown.color(text));
                            ui.end_row();
                        };
                        row(
                            &t!("License"),
                            "Apache License 2.0".to_string(),
                            false,
                        );
                        row(
                            &t!("Copyright"),
                            format!("\u{a9} 2026 {}", crate::config::APP_AUTHOR),
                            false,
                        );
                        row(
                            &t!("Build"),
                            if crate::config::APP_BUILD == "local" {
                                "local".to_string()
                            } else {
                                format!("build {}", crate::config::APP_BUILD)
                            },
                            true,
                        );
                        row(
                            &t!("Commit"),
                            crate::config::APP_COMMIT
                                .get(..7)
                                .unwrap_or(crate::config::APP_COMMIT)
                                .to_string(),
                            true,
                        );
                        row(
                            &t!("Settings"),
                            crate::config::store_dir_display(),
                            true,
                        );
                    });
            });

            ui.add_space(14.0);

            // What can be done from here.
            ui.horizontal(|ui| {
                if theme::primary(ui, t!("Open the repository"))
                    .on_hover_text(crate::config::REPOSITORY_URL)
                    .clicked()
                {
                    ui.ctx()
                        .open_url(egui::OpenUrl::same_tab(crate::config::REPOSITORY_URL));
                }
                if ui.button(tl!("Copy version")).clicked() {
                    ui.ctx().copy_text(format!(
                        "{} {} ({})",
                        crate::config::APP_NAME,
                        crate::config::app_build_label(),
                        std::env::consts::OS,
                    ));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::ghost(ui, t!("Close")).clicked() {
                        // Not `ui.close()`: the body is a `Collapsible`, and
                        // that is what it would fold.
                        ui.close_kind(egui::UiKind::Window);
                    }
                });
            });
        });
    match &shown {
        Some(r) if open => theme::raise_window_once(ui.ctx(), "about", r.response.layer_id),
        _ => theme::forget_window(ui.ctx(), "about"),
    }
    if shown.is_some_and(|r| theme::escape_closes(ui, r.response.layer_id)) {
        open = false;
        theme::forget_window(ui.ctx(), "about");
    }
    !open
}

/// A clickable preview of one terminal colour scheme.
fn palette_swatch(
    ui: &mut Ui,
    name: &str,
    preset: &crate::config::Palette,
    selected: bool,
) -> egui::Response {
    let (accent, hairline, muted) = (theme::accent(ui), theme::border(ui), theme::muted(ui));
    let (rect, response) = ui.allocate_exact_size(Vec2::new(96.0, 64.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, ui.is_enabled(), selected, name)
    });
    if ui.is_rect_visible(rect) {
        let radius = ui.visuals().widgets.inactive.corner_radius;
        let edge = if selected || response.has_focus() {
            accent
        } else if response.hovered() {
            ui.visuals().widgets.hovered.bg_stroke.color
        } else {
            hairline
        };
        let width = if selected || response.has_focus() { 2.0 } else { 1.0 };
        let fill = if selected { theme::accent_dim(ui) } else { ui.visuals().window_fill };
        let painter = ui.painter();
        painter.rect(rect, radius, fill, (width, edge), egui::StrokeKind::Inside);
        if response.has_focus() {
            painter.rect_stroke(rect.shrink(3.0), radius, (1.0, accent), egui::StrokeKind::Inside);
        }

        let swatch = egui::Rect::from_min_max(rect.min + egui::vec2(5.0, 5.0), rect.max - egui::vec2(5.0, 19.0));
        let rgb = |[r, g, b]: [u8; 3]| egui::Color32::from_rgb(r, g, b);
        painter.rect(swatch, CornerRadius::same(3), rgb(preset.background), (1.0, hairline), egui::StrokeKind::Inside);
        let foreground = rgb(preset.foreground);
        let sample = painter.text(
            swatch.min + egui::vec2(6.0, 3.0),
            egui::Align2::LEFT_TOP,
            "$ ls",
            FontId::monospace(11.0),
            foreground,
        );
        painter.rect_filled(
            egui::Rect::from_min_size(sample.right_top() + egui::vec2(4.0, 2.0), egui::vec2(2.0, 9.0)),
            CornerRadius::ZERO,
            rgb(preset.cursor),
        );
        let inner = swatch.shrink(6.0);
        let w = (inner.width() - 5.0 * 2.0) / 6.0;
        for (i, color) in preset.ansi[1..=6].iter().enumerate() {
            let pos = egui::pos2(inner.min.x + i as f32 * (w + 2.0), inner.max.y - 7.0);
            painter.rect_filled(
                egui::Rect::from_min_size(pos, egui::vec2(w, 7.0)),
                CornerRadius::same(2),
                rgb(*color),
            );
        }
        painter.text(
            egui::pos2(rect.center().x, rect.max.y - 3.0),
            egui::Align2::CENTER_BOTTOM,
            name,
            FontId::proportional(11.0),
            if selected { ui.visuals().text_color() } else { muted },
        );
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A screen to lay the dialogs out on: there is no window here to ask.

    /// A screen to lay the dialogs out on: there is no window here to ask.

    /// A screen to lay the dialogs out on: there is no window here to ask.
    fn input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            ..Default::default()
        }
    }

    // egui gives a single line field 2 px above and below the text, which is
    // what made the properties form look pinched. The app fields have to be
    // clearly roomier than that, at whatever size the text is.
    #[test]
    fn a_field_gives_its_text_room() {
        let ctx = egui::Context::default();
        let mut plain = String::from("198.51.100.234");
        let mut padded = String::from("198.51.100.234");
        let mut both = (0.0, 0.0);
        let mut output = ctx.run_ui(input(), |ui| {
            let plain = ui
                .add_sized([300.0, 0.0], egui::TextEdit::singleline(&mut plain))
                .rect
                .height();
            let padded = ui
                .add_sized([300.0, theme::field_height(ui)], theme::field(&mut padded))
                .rect
                .height();
            both = (plain, padded);
        });
        // There is no renderer here to apply the font texture to.
        output.textures_delta.clear();
        let (plain, padded) = both;
        assert!(
            padded >= plain + 6.0,
            "an app field is {padded:.1} tall against egui's {plain:.1}"
        );
    }

    /// A close issued from inside the settings body must close the window, not
    /// fold the body away. egui tags a window's content as `Collapsible`, and
    /// `Ui::close()` finds that tag first, so the naive call left the title bar
    /// behind with nothing under it.
    #[test]
    fn closing_the_settings_window_from_inside_closes_the_window() {
        let ctx = egui::Context::default();
        let mut config = Config::default();
        let mut open = true;
        let mut security = false;
        let mut lock_prompt = false;
        // One frame to lay the window out, then a frame that closes it from
        // inside the scroll area the way the "Set..." button does.
        for frame in 0..2 {
            let mut output = ctx.run_ui(input(), |ui| {
                if frame == 0 {
                    settings_dialog(
                        ui,
                        &mut config,
                        &mut open,
                        false,
                        true,
                        &mut security,
                        &mut lock_prompt,
                    );
                    return;
                }
                // The same window, but the close comes from the body.
                let mut inner = true;
                egui::Window::new(tl!("Settings"))
                    .open(&mut inner)
                    .collapsible(false)
                    .show(ui.ctx(), |ui| {
                        egui::CollapsingHeader::new("body")
                            .default_open(true)
                            .show(ui, |ui| {
                                ui.close_kind(egui::UiKind::Window);
                            });
                    });
                assert!(!inner, "the window ignored a close asked for by name");
            });
            output.textures_delta.clear();
        }
        assert!(open, "the first frame must leave the window open");
    }

    /// Escape must close Settings, like every other non-modal window. While a
    /// shortcut chord is being recorded the same key cancels the recording and
    /// must not also shut the window.
    #[test]
    fn escape_closes_settings_unless_a_shortcut_is_recording() {
        fn escape() -> egui::Event {
            egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }
        }

        let ctx = egui::Context::default();
        let mut config = Config::default();
        let mut open = true;
        let mut security = false;
        let mut lock_prompt = false;
        // Lay the window out first: on its first frame it is not yet the
        // top-most layer Escape should reach.
        let mut output = ctx.run_ui(input(), |ui| {
            settings_dialog(
                ui,
                &mut config,
                &mut open,
                false,
                        true,
                &mut security,
                &mut lock_prompt,
            );
        });
        output.textures_delta.clear();
        assert!(open, "the first frame closed the window");

        let mut raw = input();
        raw.events.push(escape());
        let mut output = ctx.run_ui(raw, |ui| {
            settings_dialog(
                ui,
                &mut config,
                &mut open,
                false,
                        true,
                &mut security,
                &mut lock_prompt,
            );
        });
        output.textures_delta.clear();
        assert!(!open, "Escape did not close Settings");

        // A fresh window, with a chord recorder waiting for the same key.
        let mut open = true;
        let mut output = ctx.run_ui(input(), |ui| {
            settings_dialog(
                ui,
                &mut config,
                &mut open,
                false,
                        true,
                &mut security,
                &mut lock_prompt,
            );
        });
        output.textures_delta.clear();
        ctx.memory_mut(|mem| {
            mem.data
                .insert_temp(egui::Id::new("shortcut-recording"), "copy".to_string())
        });
        let mut raw = input();
        raw.events.push(escape());
        let mut output = ctx.run_ui(raw, |ui| {
            settings_dialog(
                ui,
                &mut config,
                &mut open,
                false,
                        true,
                &mut security,
                &mut lock_prompt,
            );
        });
        output.textures_delta.clear();
        assert!(open, "Escape closed Settings while recording a shortcut");
    }

    #[test]
    fn every_page_of_the_properties_dialog_lays_out() {        for tab in [
            EditorTab::Session,
            EditorTab::Tunnel,
            EditorTab::Advanced,
            EditorTab::Workspace,
        ] {
            let ctx = egui::Context::default();
            let mut editor = SessionEditor::new(Session::default(), "properties");
            editor.tab = tab;
            let mut outcome = EditorOutcome::Keep;
            let mut output = ctx.run_ui(input(), |ui| {
                outcome = editor.show(ui);
            });
            output.textures_delta.clear();
            assert_eq!(outcome, EditorOutcome::Keep, "{tab:?} shut itself");
        }
    }
}
