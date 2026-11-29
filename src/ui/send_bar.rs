//! The send-command bar along the bottom: type a command once and run it in
//! several tabs at once.
//!
//! The reason this exists rather than only keyboard input is fan-out: a user
//! running the same command on a rack of hosts types it once here, picks which
//! tabs get it, and watches each window answer. Typing into a split view (the
//! broadcast toggle) covers one tab's views; this covers tabs.
//!
//! What is sent is the command followed by Enter, exactly as if it had been
//! typed into that shell, so the shell's own echo, exit status and history
//! behave the same.

use egui::{CornerRadius, Margin, RichText, Ui};

use crate::{t, tl};
use crate::ui::theme;

/// How long to wait after sending a command before the next one, so a burst of
/// commands does not arrive interleaved down one connection.
const DEFAULT_DELAY_MS: u64 = 300;

/// Which tabs a command goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Target {
    /// Only the tab on screen.
    #[default]
    Active,
    /// Every live tab.
    AllLive,
}

impl Target {
    fn label(self) -> &'static str {
        match self {
            Target::Active => t!("Current tab"),
            Target::AllLive => t!("All connected tabs"),
        }
    }
}

/// The bar's state, kept by the app so the text survives a redraw.
pub struct SendBar {
    /// One command per line; blank lines are skipped.
    pub text: String,
    pub target: Target,
    /// Milliseconds between commands sent to the same shell.
    pub delay_ms: u64,
    /// A command was submitted this frame: the app delivers it.
    pub submitted: bool,
    /// Where the caret should go once the bar opens.
    pub focus: bool,
    /// Whether the field held the caret last frame, so a send only restores
    /// focus it already had.
    pub had_focus: bool,
}

impl Default for SendBar {
    fn default() -> Self {
        Self {
            text: String::new(),
            target: Target::default(),
            delay_ms: DEFAULT_DELAY_MS,
            submitted: false,
            focus: false,
            had_focus: false,
        }
    }
}

/// A command that has been queued for a set of shells.
pub struct Pending {
    /// The line to run.
    pub command: String,
    /// One handle per view that should receive it.
    pub backends: Vec<std::sync::Arc<std::sync::Mutex<Option<crate::ssh::Backend>>>>,
    /// Wait this long before the next queued command.
    ///
    /// Carried per entry rather than read from the bar when it is due: the bar
    /// can be closed while the queue is still draining, and the delay is the
    /// reason the queue exists.
    pub delay: std::time::Duration,
}

impl SendBar {
    /// The commands to send, in order, without the blanks.
    pub fn commands(&self) -> Vec<String> {
        self.text
            .lines()
            .map(|line| line.trim_end())
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Draw the bar. Returns true when it should close.
    pub fn ui(&mut self, ui: &mut Ui) -> bool {
        let mut close = false;
        let surface = ui.visuals().window_fill;
        let border = theme::border(ui);
        let muted = theme::muted(ui);
        egui::Frame::new()
            .fill(surface)
            .stroke((1.0, border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tl!("Send to terminals"))
                            .size(11.5)
                            .strong()
                            .color(theme::accent(ui)),
                    );
                    ui.separator();
                    // The target picker: which tabs receive the command.
                    egui::ComboBox::from_id_salt("send-target")
                        .selected_text(self.target.label())
                        .width(150.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.target,
                                Target::Active,
                                Target::Active.label(),
                            );
                            ui.selectable_value(
                                &mut self.target,
                                Target::AllLive,
                                Target::AllLive.label(),
                            );
                        });
                    ui.label(RichText::new(tl!("Delay")).size(11.0).color(muted));
                    ui.add(
                        egui::DragValue::new(&mut self.delay_ms)
                            .speed(10.0)
                            .range(0..=10_000)
                            .suffix(" ms"),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::ghost(ui, "\u{2715}")
                            .on_hover_text(t!("Close"))
                            .clicked()
                        {
                            close = true;
                        }
                        let count = self.commands().len();
                        let label = t!("Send\tCtrl+Enter");
                        let enabled = count > 0 && self.delay_ms < 60_000;
                        if ui
                            .add_enabled(enabled, egui::Button::new(label))
                            .on_hover_text(t!("Run every line in its own shell"))
                            .clicked()
                        {
                            self.submitted = true;
                        }
                        if count > 1 {
                            ui.label(
                                RichText::new(tl!("{0} commands", count))
                                    .size(11.0)
                                    .color(muted),
                            );
                        }
                    });
                });
                ui.add_space(3.0);
                let field = ui.add_sized(
                    [ui.available_width(), 54.0],
                    egui::TextEdit::multiline(&mut self.text)
                        .hint_text(t!("One command per line; Enter sends, Shift+Enter breaks the line"))
                        .desired_rows(2)
                        // Enter belongs to the bar, not to the field: with the
                        // default binding it inserts a newline before the code
                        // below ever sees the key, so every send would leave a
                        // stray blank line behind. Shift+Enter still breaks the
                        // line, which is what the hint promises.
                        .return_key(egui::KeyboardShortcut::new(
                            egui::Modifiers::SHIFT,
                            egui::Key::Enter,
                        ))
                        .code_editor(),
                );
                // Enter sends; Shift+Enter is a newline, like every chat box.
                // `repeat` is excluded on purpose: egui counts an autorepeat as
                // a press, and holding Enter would otherwise enqueue the whole
                // batch again on every repeat frame, flooding every shell.
                let enter = ui.input(|i| {
                    i.events.iter().any(|event| {
                        matches!(
                            event,
                            egui::Event::Key {
                                key: egui::Key::Enter,
                                pressed: true,
                                repeat: false,
                                ..
                            }
                        )
                    })
                });
                let shifted = ui.input(|i| i.modifiers.shift);
                if field.has_focus() && enter && !shifted && !self.commands().is_empty() {
                    self.submitted = true;
                    // Swallow the newline Enter would otherwise insert.
                    ui.input_mut(|i| {
                        i.events.retain(|event| {
                            !matches!(event, egui::Event::Key { key: egui::Key::Enter, pressed: true, .. })
                        });
                    });
                }
                self.had_focus = field.has_focus();
                if self.focus {
                    field.request_focus();
                    self.focus = false;
                }
            });
        close
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_lines_are_not_commands() {
        let bar = SendBar {
            text: "  ls -l  \n\n\necho hi\n   \n".into(),
            ..Default::default()
        };
        // Leading spaces are kept: an indented paste or a here-document body
        // is not the same command without them. Only the trailing space a line
        // picks up from the editor is dropped.
        assert_eq!(
            bar.commands(),
            vec!["  ls -l".to_string(), "echo hi".to_string()]
        );
        let empty = SendBar::default();
        assert!(empty.commands().is_empty(), "an empty bar sends nothing");
    }

    /// The default target is the tab the user is looking at: sending to every
    /// connected host has to be a choice, not an accident.
    #[test]
    fn the_default_target_is_the_tab_on_screen() {
        assert_eq!(SendBar::default().target, Target::Active);
    }
}
