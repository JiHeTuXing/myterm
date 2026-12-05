//! Which key combination runs which command.
//!
//! The defaults live here as data rather than as a `match` on keys, so the
//! settings window can list them, and a user override is the same shape as a
//! default: a binding is a name, a chord and a command. A `match` can only be
//! changed by editing the source, which is exactly what a user who wants
//! `Ctrl+Shift+K` for something cannot do.
//!
//! A chord is written the way a person says it - `Ctrl+Shift+D`, `Alt+Down`,
//! `F11` - and parsed back into the modifiers and key egui reports. Keeping the
//! human form as the stored form means a config file stays readable and a
//! binding survives a new egui release that renames a key variant.

use std::collections::BTreeMap;

use egui::{Key, Modifiers};
use serde::{Deserialize, Serialize};

/// A command a key can run. These are the actions that were hardcoded before
/// shortcuts became editable; the tab-strip shortcuts (`Alt+1`) stay fixed
/// because they are positional rather than commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Command {
    NewTab,
    NewSession,
    CloseTab,
    CloseView,
    SplitRight,
    SplitDown,
    Broadcast,
    Find,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    NextView,
    PrevView,
    ToggleBrowser,
    ToggleSidebar,
    Copy,
    Paste,
    NextTab,
    PrevTab,
    Reconnect,
    Settings,
    Transfers,
    Fullscreen,
    FocusMode,
    SendBar,
    /// Open the command history window.
    History,
    About,
}

impl Command {
    /// Every command, in the order the settings window lists them.
    pub const ALL: [Command; 27] = [
        Command::NewTab,
        Command::NewSession,
        Command::CloseTab,
        Command::CloseView,
        Command::SplitRight,
        Command::SplitDown,
        Command::Broadcast,
        Command::Find,
        Command::ZoomIn,
        Command::ZoomOut,
        Command::ZoomReset,
        Command::NextView,
        Command::PrevView,
        Command::ToggleBrowser,
        Command::ToggleSidebar,
        Command::Copy,
        Command::Paste,
        Command::NextTab,
        Command::PrevTab,
        Command::Reconnect,
        Command::Settings,
        Command::Transfers,
        Command::Fullscreen,
        Command::FocusMode,
        Command::SendBar,
        Command::History,
        Command::About,
    ];

    /// The stable name written to the config file.
    ///
    /// Not the display label: a translated label would change with the
    /// language, and the file has to mean the same thing either way.
    pub fn id(self) -> &'static str {
        match self {
            Command::NewTab => "new-tab",
            Command::NewSession => "new-session",
            Command::CloseTab => "close-tab",
            Command::CloseView => "close-view",
            Command::SplitRight => "split-right",
            Command::SplitDown => "split-down",
            Command::Broadcast => "broadcast",
            Command::Find => "find",
            Command::ZoomIn => "zoom-in",
            Command::ZoomOut => "zoom-out",
            Command::ZoomReset => "zoom-reset",
            Command::NextView => "next-view",
            Command::PrevView => "prev-view",
            Command::ToggleBrowser => "toggle-browser",
            Command::ToggleSidebar => "toggle-sidebar",
            Command::Copy => "copy",
            Command::Paste => "paste",
            Command::NextTab => "next-tab",
            Command::PrevTab => "prev-tab",
            Command::Reconnect => "reconnect",
            Command::Settings => "settings",
            Command::Transfers => "transfers",
            Command::Fullscreen => "fullscreen",
            Command::FocusMode => "focus-mode",
            Command::SendBar => "send-bar",
            Command::History => "history",
            Command::About => "about",
        }
    }

    pub fn from_id(id: &str) -> Option<Command> {
        Command::ALL.into_iter().find(|command| command.id() == id)
    }

    /// The English label, which is also the translation key.
    pub fn label(self) -> &'static str {
        match self {
            Command::NewTab => "New SSH tab",
            Command::NewSession => "New session...",
            Command::CloseTab => "Close tab",
            Command::CloseView => "Close view",
            Command::SplitRight => "Split right",
            Command::SplitDown => "Split down",
            Command::Broadcast => "Broadcast input",
            Command::Find => "Find in terminal",
            Command::ZoomIn => "Zoom in",
            Command::ZoomOut => "Zoom out",
            Command::ZoomReset => "Reset zoom",
            Command::NextView => "Next view",
            Command::PrevView => "Previous view",
            Command::ToggleBrowser => "Toggle SFTP browser",
            Command::ToggleSidebar => "Toggle sidebar",
            Command::Copy => "Copy",
            Command::Paste => "Paste",
            Command::NextTab => "Next tab",
            Command::PrevTab => "Previous tab",
            Command::Reconnect => "Reconnect",
            Command::Settings => "Settings",
            Command::Transfers => "Transfer queue",
            Command::Fullscreen => "Fullscreen",
            Command::FocusMode => "Focus mode",
            Command::SendBar => "Send to terminals",
            Command::History => "Command history",
            Command::About => "About myterm",
        }
    }

    /// The chord this command starts with.
    ///
    /// Everything is `Ctrl+Shift` or `Alt` based on purpose: a shell binds most
    /// bare `Ctrl` chords, so those must reach the remote side untouched. Only
    /// `F11` is unmodified, because no shell wants it.
    pub fn default_chord(self) -> &'static str {
        match self {
            Command::NewTab => "Ctrl+Shift+T",
            Command::NewSession => "Ctrl+Shift+N",
            Command::CloseTab => "Ctrl+Shift+W",
            Command::CloseView => "Ctrl+Shift+X",
            Command::SplitRight => "Ctrl+Shift+D",
            Command::SplitDown => "Ctrl+Shift+E",
            Command::Broadcast => "Ctrl+Shift+I",
            Command::Find => "Ctrl+Shift+G",
            Command::ZoomIn => "Ctrl+Alt+=",
            Command::ZoomOut => "Ctrl+Alt+-",
            Command::ZoomReset => "Ctrl+Alt+0",
            Command::NextView => "Alt+Down",
            Command::PrevView => "Alt+Up",
            Command::ToggleBrowser => "Ctrl+Shift+B",
            Command::ToggleSidebar => "Ctrl+Shift+H",
            Command::Copy => "Ctrl+Shift+C",
            Command::Paste => "Ctrl+Shift+V",
            // `Alt+[` and `Alt+]` walk the strip; `Alt+1`..`Alt+0` jump straight
            // to a tab, and those stay positional in `match_shortcut` because
            // the number *is* the tab.
            Command::NextTab => "Alt+]",
            Command::PrevTab => "Alt+[",
            Command::Reconnect => "Ctrl+Shift+R",
            Command::Settings => "Ctrl+Shift+S",
            Command::Transfers => "Ctrl+Shift+U",
            Command::Fullscreen => "F11",
            Command::FocusMode => "Ctrl+Shift+F",
            Command::SendBar => "Ctrl+Shift+Enter",
            Command::History => "Ctrl+Shift+Y",
            Command::About => "Ctrl+Shift+A",
        }
    }
}

/// One key combination, in the form a person writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Chord(pub String);

impl Chord {
    /// Parse `Ctrl+Shift+D` into the modifiers and key egui reports.
    ///
    /// Returns `None` for anything this build cannot express, so a typo in the
    /// config file leaves the command unbound instead of binding something
    /// surprising.
    pub fn parse(&self) -> Option<(Modifiers, Key)> {
        let mut modifiers = Modifiers::NONE;
        let mut key = None;
        for part in self.0.split('+') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers.ctrl = true,
                "shift" => modifiers.shift = true,
                "alt" | "option" => modifiers.alt = true,
                "cmd" | "command" | "super" | "win" => modifiers.command = true,
                other => {
                    let parsed = key_from_name(other)?;
                    // The second key in one chord is a typo, not a chord.
                    if key.replace(parsed).is_some() {
                        return None;
                    }
                }
            }
        }
        // A bare key with no modifier would swallow the shell's input, and the
        // one exception (`F11`) is written as itself and recognised below.
        let key = key?;
        if !modifiers.any() && !is_function_key(key) {
            return None;
        }
        Some((modifiers, key))
    }

    /// True when this is a chord egui would report for `key` and `modifiers`.
    pub fn matches(&self, key: Key, modifiers: Modifiers) -> bool {
        self.parse()
            .is_some_and(|(want, wanted)| wanted == key && same_modifiers(want, modifiers))
    }

    /// The chord a keypress describes, for the settings window's recorder.
    ///
    /// Returns `None` for anything the dispatcher would refuse to run, so the
    /// settings list can never promise a combination that does nothing.
    pub fn from_press(key: Key, modifiers: Modifiers) -> Option<Self> {
        if !modifiers.any() && !is_function_key(key) {
            return None;
        }
        // A sole `Ctrl` chord belongs to the shell. Refusing it here keeps the
        // recorder's promise and the dispatcher's guard in step.
        if modifiers.ctrl && !modifiers.shift && !modifiers.alt && !is_function_key(key) {
            return None;
        }
        let mut parts = Vec::new();
        if modifiers.ctrl {
            parts.push("Ctrl");
        }
        if modifiers.shift {
            parts.push("Shift");
        }
        if modifiers.alt {
            parts.push("Alt");
        }
        // egui sets `command` alongside `ctrl` on Windows and Linux. Recording
        // "Cmd" for that would store a modifier that means nothing where it was
        // recorded, so only a real Super/Mac Cmd is written down.
        if modifiers.command && !modifiers.ctrl {
            parts.push("Cmd");
        }
        parts.push(key_name(key)?);
        Some(Chord(parts.join("+")))
    }
}

/// egui also sets `command` on some platforms when `ctrl` is held; a binding
/// that names only `Ctrl` must not miss its press for that reason.
fn same_modifiers(want: Modifiers, got: Modifiers) -> bool {
    want.ctrl == got.ctrl
        && want.shift == got.shift
        && want.alt == got.alt
        && (want.command == got.command || (want.ctrl && !want.command))
}

fn is_function_key(key: Key) -> bool {
    matches!(
        key,
        Key::F1 | Key::F2
            | Key::F3
            | Key::F4
            | Key::F5
            | Key::F6
            | Key::F7
            | Key::F8
            | Key::F9
            | Key::F10
            | Key::F11
            | Key::F12
            | Key::F13
            | Key::F14
            | Key::F15
            | Key::F16
            | Key::F17
            | Key::F18
            | Key::F19
            | Key::F20
    )
}

/// The name a chord uses for a key, and the name the config file stores.
fn key_name(key: Key) -> Option<&'static str> {
    use Key as K;
    Some(match key {
        K::A => "A",
        K::B => "B",
        K::C => "C",
        K::D => "D",
        K::E => "E",
        K::F => "F",
        K::G => "G",
        K::H => "H",
        K::I => "I",
        K::J => "J",
        K::K => "K",
        K::L => "L",
        K::M => "M",
        K::N => "N",
        K::O => "O",
        K::P => "P",
        K::Q => "Q",
        K::R => "R",
        K::S => "S",
        K::T => "T",
        K::U => "U",
        K::V => "V",
        K::W => "W",
        K::X => "X",
        K::Y => "Y",
        K::Z => "Z",
        K::Num0 => "0",
        K::Num1 => "1",
        K::Num2 => "2",
        K::Num3 => "3",
        K::Num4 => "4",
        K::Num5 => "5",
        K::Num6 => "6",
        K::Num7 => "7",
        K::Num8 => "8",
        K::Num9 => "9",
        K::Plus => "Plus",
        K::Equals => "=",
        K::Minus => "-",
        K::Tab => "Tab",
        K::ArrowUp => "Up",
        K::ArrowDown => "Down",
        K::ArrowLeft => "Left",
        K::ArrowRight => "Right",
        K::Home => "Home",
        K::End => "End",
        K::PageUp => "PageUp",
        K::PageDown => "PageDown",
        K::OpenBracket => "[",
        K::CloseBracket => "]",
        K::Insert => "Insert",
        K::Delete => "Delete",
        K::Enter => "Enter",
        K::Space => "Space",
        K::Escape => "Escape",
        K::F1 => "F1",
        K::F2 => "F2",
        K::F3 => "F3",
        K::F4 => "F4",
        K::F5 => "F5",
        K::F6 => "F6",
        K::F7 => "F7",
        K::F8 => "F8",
        K::F9 => "F9",
        K::F10 => "F10",
        K::F11 => "F11",
        K::F12 => "F12",
        K::F13 => "F13",
        K::F14 => "F14",
        K::F15 => "F15",
        K::F16 => "F16",
        K::F17 => "F17",
        K::F18 => "F18",
        K::F19 => "F19",
        K::F20 => "F20",
        _ => return None,
    })
}

fn key_from_name(name: &str) -> Option<Key> {
    use Key as K;
    Some(match name.to_ascii_lowercase().as_str() {
        "a" => K::A,
        "b" => K::B,
        "c" => K::C,
        "d" => K::D,
        "e" => K::E,
        "f" => K::F,
        "g" => K::G,
        "h" => K::H,
        "i" => K::I,
        "j" => K::J,
        "k" => K::K,
        "l" => K::L,
        "m" => K::M,
        "n" => K::N,
        "o" => K::O,
        "p" => K::P,
        "q" => K::Q,
        "r" => K::R,
        "s" => K::S,
        "t" => K::T,
        "u" => K::U,
        "v" => K::V,
        "w" => K::W,
        "x" => K::X,
        "y" => K::Y,
        "z" => K::Z,
        "0" => K::Num0,
        "1" => K::Num1,
        "2" => K::Num2,
        "3" => K::Num3,
        "4" => K::Num4,
        "5" => K::Num5,
        "6" => K::Num6,
        "7" => K::Num7,
        "8" => K::Num8,
        "9" => K::Num9,
        // `=` and the numpad `+` are different keys to egui, so they get
        // different names: recording one must play back the same one.
        "=" | "equals" => K::Equals,
        "+" | "plus" => K::Plus,
        "-" | "minus" => K::Minus,
        "tab" => K::Tab,
        "up" | "arrowup" => K::ArrowUp,
        "down" | "arrowdown" => K::ArrowDown,
        "left" | "arrowleft" => K::ArrowLeft,
        "right" | "arrowright" => K::ArrowRight,
        "home" => K::Home,
        "end" => K::End,
        "pageup" => K::PageUp,
        "pagedown" => K::PageDown,
        "[" | "openbracket" => K::OpenBracket,
        "]" | "closebracket" => K::CloseBracket,
        "insert" | "ins" => K::Insert,
        "delete" | "del" => K::Delete,
        "enter" | "return" => K::Enter,
        "space" => K::Space,
        "escape" | "esc" => K::Escape,
        "f1" => K::F1,
        "f2" => K::F2,
        "f3" => K::F3,
        "f4" => K::F4,
        "f5" => K::F5,
        "f6" => K::F6,
        "f7" => K::F7,
        "f8" => K::F8,
        "f9" => K::F9,
        "f10" => K::F10,
        "f11" => K::F11,
        "f12" => K::F12,
        "f13" => K::F13,
        "f14" => K::F14,
        "f15" => K::F15,
        "f16" => K::F16,
        "f17" => K::F17,
        "f18" => K::F18,
        "f19" => K::F19,
        "f20" => K::F20,
        _ => return None,
    })
}

/// Every command's chord, with the user's overrides applied.
#[derive(Debug, Clone, Default)]
pub struct Bindings {
    chords: BTreeMap<Command, Chord>,
}

impl Bindings {
    /// The defaults, plus whatever the config file overrode.
    ///
    /// `overrides` maps a command id to a chord, or to the empty string to
    /// unbind it. An unknown id or an unparseable chord is ignored: a config
    /// file that has drifted must not leave the program without a way to open
    /// its own settings.
    pub fn resolve(overrides: &BTreeMap<String, String>) -> Self {
        let mut chords: BTreeMap<Command, Chord> = Command::ALL
            .into_iter()
            .map(|command| (command, Chord(command.default_chord().to_string())))
            .collect();
        for (id, chord) in overrides {
            let Some(command) = Command::from_id(id) else {
                log::warn!("unknown shortcut {id:?} in the config file");
                continue;
            };
            let chord = Chord(chord.trim().to_string());
            if chord.0.is_empty() || chord.parse().is_some() {
                chords.insert(command, chord);
            } else {
                log::warn!("{} is not a key combination; {id} keeps its default", chord.0);
            }
        }
        Self { chords }
    }

    pub fn chord(&self, command: Command) -> Option<&Chord> {
        self.chords.get(&command).filter(|chord| !chord.0.is_empty())
    }

    /// The command a keypress runs, if any.
    pub fn command_for(&self, key: Key, modifiers: Modifiers) -> Option<Command> {
        // A bare `Ctrl` chord belongs to the shell, whatever the bindings say:
        // this is the promise that makes the terminal usable.
        if modifiers.ctrl && !modifiers.shift && !modifiers.alt && key != Key::Tab {
            return None;
        }
        self.chords
            .iter()
            .find(|(_, chord)| chord.matches(key, modifiers))
            .map(|(command, _)| *command)
    }

    /// Commands bound to the same chord as `command`, itself excluded.
    pub fn clashes(&self, command: Command) -> Vec<Command> {
        let Some(mine) = self.chord(command) else {
            return Vec::new();
        };
        self.chords
            .iter()
            .filter(|(other, chord)| **other != command && *chord == mine)
            .map(|(other, _)| *other)
            .collect()
    }

    /// Every command currently bound to `chord`, including one whose old
    /// binding differs. The old `clashes` asked what shared the *current*
    /// binding of the command being edited, so rebinding an unbound command
    /// (or moving one to a new chord) never saw the real conflict.
    pub fn commands_bound_to(&self, chord: &str) -> Vec<Command> {
        self.chords
            .iter()
            .filter(|(_, bound)| bound.0 == chord)
            .map(|(command, _)| *command)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_chord_parses() {
        for command in Command::ALL {
            let chord = Chord(command.default_chord().to_string());
            assert!(
                chord.parse().is_some(),
                "{} default {:?} does not parse",
                command.id(),
                command.default_chord()
            );
        }
    }

    #[test]
    fn every_default_is_unique() {
        let bindings = Bindings::resolve(&BTreeMap::new());
        for command in Command::ALL {
            assert!(
                bindings.clashes(command).is_empty(),
                "{} shares a chord with {:?}",
                command.id(),
                bindings.clashes(command)
            );
        }
    }

    #[test]
    fn a_new_chord_finds_the_command_that_already_owns_it() {
        let bindings = Bindings::resolve(&BTreeMap::new());
        assert_eq!(
            bindings.commands_bound_to("Ctrl+Shift+D"),
            vec![Command::SplitRight]
        );
        assert!(bindings.commands_bound_to("Ctrl+Alt+Q").is_empty());
    }

    #[test]
    fn a_chord_parses_both_ways() {
        let (modifiers, key) = Chord("Ctrl+Shift+D".into()).parse().unwrap();
        assert!(modifiers.ctrl && modifiers.shift && !modifiers.alt);
        assert_eq!(key, Key::D);
        assert_eq!(
            Chord::from_press(Key::D, modifiers).unwrap().0,
            "Ctrl+Shift+D"
        );
        // Case and spaces are forgiven.
        assert!(Chord(" ctrl + shift + d ".into()).matches(Key::D, modifiers));
        assert_eq!(Chord("f11".into()).parse().unwrap().1, Key::F11);
        assert_eq!(Chord("Ctrl+Alt+=".into()).parse().unwrap().1, Key::Equals);
    }

    #[test]
    fn a_chord_that_would_eat_the_shell_is_refused() {
        // A bare key, and a bare `Ctrl` letter, must not become a binding.
        assert!(Chord("D".into()).parse().is_none());
        assert!(Chord("Ctrl+D".into()).parse().is_some(), "parsing is not the guard");
        // ...the guard is in `command_for`, which never answers for one.
        let bindings = Bindings::resolve(&BTreeMap::new());
        assert_eq!(
            bindings.command_for(Key::D, Modifiers { ctrl: true, ..Modifiers::NONE }),
            None,
            "a bare Ctrl chord must reach the shell"
        );
        // Two keys in one chord is a typo, not a chord.
        assert!(Chord("Ctrl+A+B".into()).parse().is_none());
        // F11 has no modifier and is the one exception.
        assert!(Chord("F11".into()).parse().is_some());
    }

    #[test]
    fn an_override_wins_and_a_bad_one_is_ignored() {
        let mut overrides = BTreeMap::new();
        overrides.insert("split-right".to_string(), "Ctrl+Shift+K".to_string());
        overrides.insert("find".to_string(), "not a chord".to_string());
        overrides.insert("close-tab".to_string(), String::new());
        overrides.insert("nonsense".to_string(), "Ctrl+Q".to_string());
        let bindings = Bindings::resolve(&overrides);
        assert_eq!(
            bindings.chord(Command::SplitRight).map(|c| c.0.as_str()),
            Some("Ctrl+Shift+K")
        );
        assert_eq!(
            bindings.chord(Command::Find).map(|c| c.0.as_str()),
            Some(Command::Find.default_chord()),
            "a broken chord keeps the default"
        );
        assert!(bindings.chord(Command::CloseTab).is_none(), "empty unbinds");
    }

    #[test]
    fn a_press_finds_its_command() {
        let bindings = Bindings::resolve(&BTreeMap::new());
        assert_eq!(
            bindings.command_for(
                Key::D,
                Modifiers { ctrl: true, shift: true, ..Modifiers::NONE }
            ),
            Some(Command::SplitRight)
        );
        assert_eq!(
            bindings.command_for(Key::ArrowDown, Modifiers { alt: true, ..Modifiers::NONE }),
            Some(Command::NextView)
        );
        assert_eq!(bindings.command_for(Key::D, Modifiers::NONE), None);
    }
}
