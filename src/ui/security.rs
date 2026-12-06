//! Session vault prompts; passwords stay out of serializable application settings.
use std::sync::mpsc;

use egui::{Context, RichText, Ui};
use zeroize::{Zeroize, Zeroizing};

use super::theme;
use crate::{config::Store, t, tl};

#[derive(PartialEq)]
enum Page {
    Offer,
    Unlock,
    Manage,
}

enum Job {
    Unlock {
        rx: mpsc::Receiver<anyhow::Result<crate::config::UnlockedSessions>>,
    },
    Encrypt {
        rx: mpsc::Receiver<anyhow::Result<crate::config::EncryptionPrepared>>,
        /// The submitted password, kept so a partial success can make it the
        /// current password without trusting the still-editable form.
        new_password: Option<Zeroizing<String>>,
        target_encrypted: bool,
    },
}

pub struct SecurityDialog {
    page: Page,
    current: Zeroizing<String>,
    password: Zeroizing<String>,
    confirm: Zeroizing<String>,
    encrypt: bool,
    error: String,
    /// A KDF or disk preparation running off the UI thread.
    job: Option<Job>,
    /// Keeps old-format snapshots out of the writer while a vault change runs.
    hold: Option<crate::persist::Hold>,
    /// The vault was replaced but a later history/config step failed; retrying
    /// an apparently unchanged form still has work to do.
    finish_pending: bool,
}

impl SecurityDialog {
    fn new(page: Page, store: &Store) -> Self {
        Self {
            page,
            current: Zeroizing::new(String::new()),
            password: Zeroizing::new(String::new()),
            confirm: Zeroizing::new(String::new()),
            encrypt: store.sessions_encrypted(),
            error: String::new(),
            job: None,
            hold: None,
            finish_pending: false,
        }
    }

    pub fn initial(store: &Store) -> Option<Self> {
        if store.sessions_locked() {
            Some(Self::new(Page::Unlock, store))
        } else if store.needs_encryption_prompt() {
            Some(Self::offer(store))
        } else {
            None
        }
    }

    pub(crate) fn offer(store: &Store) -> Self {
        Self::new(Page::Offer, store)
    }

    pub fn manage(store: &Store) -> Self {
        Self::new(
            if store.sessions_locked() {
                Page::Unlock
            } else {
                Page::Manage
            },
            store,
        )
    }

    /// Whether an encryption job is running and the UI must not submit old
    /// session/history snapshots.
    pub fn blocks_persistence(&self) -> bool {
        matches!(self.job, Some(Job::Encrypt { .. }))
    }

    /// Returns true when dismissed. The first-save offer keeps plaintext off disk until answered.
    pub fn show(&mut self, ctx: &Context, store: &mut Store) -> bool {
        let mut done = self.poll_job(store);
        if self.job.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        let frame = egui::Frame::popup(&ctx.global_style())
            .inner_margin(28)
            .corner_radius(16);
        egui::Modal::new(egui::Id::new("session-security")).frame(frame).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 88.0).clamp(260.0, 580.0));
            ui.spacing_mut().item_spacing = egui::vec2(12.0, 12.0);
            ui.spacing_mut().button_padding = egui::vec2(22.0, 10.0);
            ui.spacing_mut().interact_size.y = 38.0;
            ui.label(RichText::new(tl!("Session file encryption")).size(25.0).strong());
            ui.label(RichText::new(if self.page == Page::Unlock {
                t!("Unlock your saved sessions")
            } else { t!("Protect your sessions and connection passwords") }).color(theme::tones(ui).3));
            ui.add_space(6.0);
            theme::hairline(ui);
            egui::ScrollArea::vertical()
                .id_salt("security-body")
                .auto_shrink([false, true])
                .max_height((ctx.content_rect().height() - 260.0).max(100.0))
                .show(ui, |ui| {
            ui.set_min_height((ctx.content_rect().height() - 300.0).clamp(100.0, 290.0));
            let frozen = self.job.is_some();
            ui.add_enabled_ui(!frozen, |ui| {
            match self.page {
                Page::Offer => {
                    encryption_switch(ui, &mut self.encrypt);
                    ui.label(t!("Protect sessions.toml with a password? Existing sessions will be encrypted immediately."));
                    security_note(ui);
                }
                Page::Unlock => {
                    ui.label(t!("Enter the password to read sessions.toml."));
                    password_field(ui, t!("Password"), &mut self.current);
                    ui.label(t!("Without unlocking, new sessions are temporary and will not be saved."));
                }
                Page::Manage => {
                    encryption_switch(ui, &mut self.encrypt);
                    if store.sessions_encrypted() {
                        password_field(ui, t!("Current password"), &mut self.current);
                    }
                    if self.encrypt {
                        password_field(ui, if store.sessions_encrypted() { t!("New password") } else { t!("Set password") }, &mut self.password);
                        password_field(ui, t!("Confirm password"), &mut self.confirm);
                        if store.sessions_encrypted() {
                            ui.label(RichText::new(tl!("Leave the new password empty to keep the current password.")).small().color(theme::tones(ui).3));
                        }
                    } else {
                        ui.label(t!("Encryption is off. Sessions will be saved without a file password after applying."));
                    }
                    security_note(ui);
                }
            }
            });
            if !self.error.is_empty() {
                let error = match self.error.as_str() {
                    "Incorrect password or damaged session file" => t!("Incorrect password or damaged session file"),
                    "Password cannot be empty" => t!("Password cannot be empty"),
                    _ => &self.error,
                };
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            });
            ui.add_space(6.0);
            theme::hairline(ui);
            ui.horizontal_wrapped(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.job.is_some() {
                        ui.spinner();
                        ui.label(t!("Working..."));
                        return;
                    }
                    let primary = match self.page {
                        Page::Offer if self.encrypt => t!("Set password"),
                        Page::Offer => t!("Keep unencrypted"),
                        Page::Unlock => t!("Unlock"),
                        Page::Manage => t!("Apply"),
                    };
                    if theme::primary(ui, primary).clicked() {
                        match self.page {
                            Page::Offer if self.encrypt => { self.page = Page::Manage; self.error.clear(); }
                            Page::Offer => match store.decline_encryption() {
                                Ok(()) => done = true,
                                Err(err) => self.error = err.to_string(),
                            },
                            Page::Unlock => self.start_unlock(store),
                            Page::Manage => match self.start_apply(store) {
                                Ok(finished) => done = finished,
                                Err(err) => self.error = err.to_string(),
                            },
                        }
                    }
                    if self.page != Page::Offer && ui.button(if self.page == Page::Unlock {
                        t!("Continue without unlocking")
                    } else { t!("Cancel") }).clicked() {
                        if self.page == Page::Manage && store.session_encryption_undecided() {
                            self.page = Page::Offer;
                            self.error.clear();
                        } else { done = true; }
                    }
                });
            });
        });
        done
    }

    fn poll_job(&mut self, store: &mut Store) -> bool {
        let Some(job) = self.job.take() else {
            return false;
        };
        match job {
            Job::Unlock { rx } => match rx.try_recv() {
                Ok(Ok(data)) => match store.apply_unlock(data) {
                    Ok(()) => true,
                    Err(_) => {
                        self.error =
                            t!("The session file changed while it was being opened. Try again.")
                                .into();
                        false
                    }
                },
                Ok(Err(_)) => {
                    self.error = t!("Incorrect password or damaged session file").into();
                    false
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.job = Some(Job::Unlock { rx });
                    false
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = t!("Incorrect password or damaged session file").into();
                    false
                }
            },
            Job::Encrypt {
                rx,
                new_password,
                target_encrypted,
            } => match rx.try_recv() {
                Ok(Ok(prepared)) => {
                    let result = store.apply_encryption(prepared);
                    // Once the session file has been replaced, the submitted
                    // password/target is what is effective. A later history or
                    // config failure must not make a retry use the editable
                    // form values or skip the remaining work.
                    if store.encryption_committed() {
                        self.encrypt = target_encrypted;
                        if target_encrypted {
                            if let Some(password) = new_password.as_ref() {
                                self.current = Zeroizing::new(password.to_string());
                            }
                        } else {
                            self.current.zeroize();
                        }
                    }
                    self.hold = None;
                    match result {
                        Ok(()) => {
                            self.finish_pending = false;
                            self.error.clear();
                            self.password.zeroize();
                            self.confirm.zeroize();
                            true
                        }
                        Err(err) => {
                            self.finish_pending = store.encryption_committed();
                            self.error = if store.sessions_conflicted() {
                                t!("The session file changed. Restart myterm to reload it before changing encryption.").into()
                            } else {
                                err.to_string()
                            };
                            false
                        }
                    }
                }
                Ok(Err(err)) => {
                    self.hold = None;
                    self.error = err.to_string();
                    false
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.job = Some(Job::Encrypt {
                        rx,
                        new_password,
                        target_encrypted,
                    });
                    false
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.hold = None;
                    self.error = t!("The encryption task ended unexpectedly").into();
                    false
                }
            },
        }
    }

    fn start_unlock(&mut self, store: &Store) {
        let path = store.sessions_file().to_path_buf();
        let password = Zeroizing::new(self.current.to_string());
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("myterm-unlock".into())
            .spawn(move || {
                let result = Store::unlock_file(&path, &password);
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => self.job = Some(Job::Unlock { rx }),
            Err(err) => {
                self.error = format!("{}: {err}", t!("Could not start the encryption task"));
            }
        }
    }

    fn start_apply(&mut self, store: &mut Store) -> anyhow::Result<bool> {
        anyhow::ensure!(
            !store.sessions_conflicted(),
            t!("The session file changed. Restart myterm to reload it before changing encryption.")
        );
        let change = self.encrypt != store.sessions_encrypted()
            || (self.encrypt && !self.password.is_empty());
        if !change {
            self.error.clear();
            if store.encryption_pending() {
                store.finish_encryption_pending()?;
                self.finish_pending = false;
                return Ok(true);
            }
            if self.finish_pending {
                store.save_async()?;
                self.finish_pending = false;
                return Ok(true);
            }
            if store.needs_encryption_prompt() {
                store.decline_encryption()?;
            }
            return Ok(true);
        }
        if self.encrypt {
            anyhow::ensure!(!self.password.is_empty(), t!("Password cannot be empty"));
            anyhow::ensure!(*self.password == *self.confirm, t!("Passwords do not match"));
        }
        self.error.clear();
        let path = store.sessions_file().to_path_buf();
        let history = crate::history::path(store.directory());
        let encrypted = store.sessions_encrypted();
        let baseline = store.session_baseline();
        let target_encrypted = self.encrypt;
        let current = Zeroizing::new(self.current.to_string());
        let new_password = self
            .encrypt
            .then(|| Zeroizing::new(self.password.to_string()));
        // The submitted password is moved into the job as well as the worker.
        let submitted = new_password
            .as_ref()
            .map(|value| Zeroizing::new(value.to_string()));
        store.begin_encryption();
        let hold = crate::persist::hold(vec![path.clone(), history]);
        let (tx, rx) = mpsc::channel();
        let worker_password = new_password
            .as_ref()
            .map(|value| Zeroizing::new(value.to_string()));
        let spawned = std::thread::Builder::new()
            .name("myterm-vault".into())
            .spawn(move || {
                let result = Store::prepare_encryption(
                    &path,
                    encrypted,
                    &current,
                    worker_password.as_ref().map(|value| value.as_str()),
                    baseline,
                );
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                self.hold = Some(hold);
                self.job = Some(Job::Encrypt {
                    rx,
                    new_password: submitted,
                    target_encrypted,
                });
                Ok(false)
            }
            Err(err) => {
                drop(hold);
                anyhow::bail!("{}: {err}", t!("Could not start the encryption task"));
            }
        }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn unlock(&mut self, store: &mut Store) -> bool {
        match store.unlock(&self.current) {
            Ok(()) => true,
            Err(_) => {
                self.error = t!("Incorrect password or damaged session file").into();
                false
            }
        }
    }

    #[cfg(test)]
    fn apply(&mut self, store: &mut Store) -> anyhow::Result<()> {
        let change = self.encrypt != store.sessions_encrypted()
            || (self.encrypt && !self.password.is_empty());
        if change {
            if self.encrypt {
                anyhow::ensure!(!self.password.is_empty(), t!("Password cannot be empty"));
                anyhow::ensure!(
                    *self.password == *self.confirm,
                    t!("Passwords do not match")
                );
            }
            let result = store.set_encryption(
                &self.current,
                self.encrypt.then_some(self.password.as_str()),
            );
            // If the session file was already replaced, the new password is
            // effective even when a later history/config step returned an
            // error. Keep the dialog's current password in sync so a retry
            // does not authenticate with the old one.
            if self.encrypt && store.encryption_committed() {
                self.current = Zeroizing::new(self.password.to_string());
            }
            result?;
            self.password.zeroize();
            self.confirm.zeroize();
        } else if store.needs_encryption_prompt() {
            store.decline_encryption()?;
        }
        Ok(())
    }
}

fn password_field(ui: &mut Ui, label: &str, value: &mut String) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 7.0;
        ui.label(RichText::new(label).strong());
        ui.add_sized(
            [ui.available_width(), 42.0],
            theme::field(value).password(true),
        );
    });
}

fn security_note(ui: &mut Ui) {
    ui.add_space(4.0);
    ui.label(
        RichText::new(tl!("A forgotten password cannot be recovered."))
            .small()
            .color(theme::tones(ui).3),
    );
    ui.label(
        RichText::new(tl!(
            "Command history is stored separately and is encrypted only while session encryption is enabled."
        ))
        .small()
        .color(theme::tones(ui).3),
    );
}

fn encryption_switch(ui: &mut Ui, enabled: &mut bool) {
    theme::card_with(ui, 16).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    RichText::new(tl!("Enable session encryption"))
                        .size(16.0)
                        .strong(),
                );
                ui.label(
                    RichText::new(if *enabled {
                        t!("Enabled")
                    } else {
                        t!("Disabled")
                    })
                    .small()
                    .color(if *enabled {
                        theme::accent(ui)
                    } else {
                        theme::tones(ui).3
                    }),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (rect, mut response) =
                    ui.allocate_exact_size(egui::vec2(50.0, 28.0), egui::Sense::click());
                if response.clicked() {
                    *enabled = !*enabled;
                    response.mark_changed();
                }
                response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Checkbox,
                        ui.is_enabled(),
                        *enabled,
                        t!("Enable session encryption"),
                    )
                });
                let progress = ui.ctx().animate_bool(response.id, *enabled);
                let track = if *enabled {
                    theme::accent(ui)
                } else {
                    ui.visuals().widgets.inactive.bg_fill
                };
                ui.painter().rect(
                    rect,
                    14,
                    track,
                    ui.style().interact(&response).bg_stroke,
                    egui::StrokeKind::Inside,
                );
                let center = egui::pos2(
                    egui::lerp((rect.left() + 14.0)..=(rect.right() - 14.0), progress),
                    rect.center().y,
                );
                ui.painter().circle_filled(
                    center,
                    10.0,
                    if *enabled {
                        theme::on_accent(ui)
                    } else {
                        ui.visuals().text_color()
                    },
                );
                response.on_hover_cursor(egui::CursorIcon::PointingHand);
            });
        });
    });
    if !*enabled {
        ui.label(
            RichText::new(tl!("Without password encryption, saved server passwords are stored in plain text in sessions.toml and may be exposed to anyone who can read the file."))
                .color(theme::tones(ui).1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_success_keeps_the_submitted_password_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        let mut session = crate::config::Session::new(crate::config::Protocol::Ssh);
        session.name = "vault-test".into();
        store.sessions.push(session);
        // Leave the first-run prompt unanswered: the encrypted session file
        // is committed before the prompt flag reaches config.toml.
        // Make the history rotation fail *after* the encrypted session file
        // has been committed.
        std::fs::create_dir(dir.path().join("history.toml")).unwrap();

        let mut dialog = SecurityDialog::manage(&store);
        dialog.encrypt = true;
        dialog.password = "submitted-secret".to_string().into();
        dialog.confirm = "submitted-secret".to_string().into();
        assert!(!dialog.start_apply(&mut store).unwrap());
        assert!(
            !crate::persist::submit(
                store.sessions_file().to_path_buf(),
                b"stale".to_vec(),
                "test"
            ),
            "an old-format snapshot was accepted during the vault change"
        );
        for _ in 0..6000 {
            if !matches!(dialog.job, Some(Job::Encrypt { .. })) {
                break;
            }
            dialog.poll_job(&mut store);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(dialog.job.is_none(), "the encryption job did not finish");
        assert!(dialog.hold.is_none(), "the write hold was not released");
        assert!(!dialog.error.is_empty(), "the history failure was not reported");
        assert!(store.encryption_committed(), "the vault was not committed");
        assert_eq!(
            dialog.current.as_str(),
            "submitted-secret",
            "a retry would use the wrong current password"
        );
        assert!(dialog.encrypt);

        // Clear the new-password fields: the UI says that means "keep the
        // current password". The retry must still finish the pending history
        // and config steps instead of closing as if everything succeeded.
        assert!(
            !store.sessions_conflicted(),
            "the first attempt wrongly marked the source as changed"
        );
        assert!(
            store.encryption_pending(),
            "the first attempt left no pending history/config work"
        );
        std::fs::remove_dir(dir.path().join("history.toml")).unwrap();
        let mut plain = crate::history::History::default();
        plain.push("echo history");
        plain.save_to(dir.path()).unwrap();
        dialog.password.zeroize();
        dialog.confirm.zeroize();
        // The finish step is synchronous and closes the dialog on success.
        assert!(dialog.start_apply(&mut store).unwrap());
        assert!(dialog.job.is_none(), "the finish step stayed asynchronous");
        assert!(dialog.error.is_empty(), "the finish step failed: {}", dialog.error);
        assert!(dialog.hold.is_none());
        assert!(
            crate::history::is_encrypted(dir.path()),
            "the pending history migration was skipped"
        );
        let config_text =
            std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(
            config_text.contains("session_encryption_prompted = true"),
            "the pending config flag was skipped"
        );
        let mut reopened = Store::load_from(dir.path(), false);
        assert!(reopened.sessions_locked());
        reopened.unlock("submitted-secret").unwrap();
        assert_eq!(reopened.sessions[0].name, "vault-test");
    }

    #[test]
    fn security_pages_render_and_validate_password_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        let mut dialog = SecurityDialog::manage(&store);
        dialog.encrypt = true;
        assert!(dialog.apply(&mut store).is_err());
        *dialog.password = "sample-password".into();
        *dialog.confirm = "different-password".into();
        assert!(dialog.apply(&mut store).is_err());
        assert!(!dir.path().join("sessions.toml").exists());
        for page in [Page::Offer, Page::Unlock, Page::Manage] {
            let ctx = Context::default();
            let mut dialog = SecurityDialog::new(page, &store);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(760.0, 600.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                assert!(!dialog.show(ui.ctx(), &mut store));
            });
            output.textures_delta.clear();
        }
        *dialog.confirm = "sample-password".into();
        dialog.apply(&mut store).unwrap();
        assert!(store.sessions_encrypted());
        assert!(dialog.password.is_empty());
        assert!(dialog.confirm.is_empty());
    }
}
