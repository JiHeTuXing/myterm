//! Command history, shared by every session.
//!
//! A terminal already has history, but it belongs to the shell on the far end:
//! it arrives one connection at a time, it needs a shell that supports it, and
//! it cannot be shown while the line is still being typed. This keeps its own
//! copy of what the user typed, in a file next to the settings, so the
//! suggestion list and the history window have something to read.
//!
//! What is stored is the line as typed, and nothing else: no output, no session
//! name, no host. A command can still carry a secret the user pasted into it,
//! so the file is written with the same owner-only permissions as the layout.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// How many lines to keep. Older ones fall off the front.
///
/// A page of history is worth more than a thousand entries nobody scrolls to,
/// and an unbounded file would grow for as long as the user keeps using the
/// program.
const CAPACITY: usize = 500;

/// The longest line worth remembering, in characters.
///
/// A pasted certificate or a here-document body is not a command the user will
/// type again, and it would push everything else out of the file.
const LONGEST: usize = 2000;

/// What to show in the suggestion list at once.
pub const SUGGESTIONS: usize = 5;

/// The command lines the user has run, oldest first.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    /// Oldest first, so the newest entries are the ones nearest the end.
    entries: Vec<String>,
    /// Bumped whenever the list changes, so the autosave can tell an idle
    /// window from a busy one. Not written to disk: it only has to be
    /// comparable within one run.
    #[serde(skip)]
    revision: u64,
}

impl History {
    /// Read the history, or an empty one when there is nothing usable.
    ///
    /// Every failure is an empty history: a corrupt file must never stop the
    /// program from opening, and losing this costs the user nothing but typing.
    pub fn load() -> Self {
        Self::load_from(&crate::config::store_dir())
    }

    pub(crate) fn load_from(dir: &Path) -> Self {
        let Ok(data) = std::fs::read(dir.join(FILE)) else {
            return Self::default();
        };
        match toml::from_slice::<Self>(&data) {
            Ok(mut history) => {
                history.trim();
                history
            }
            Err(err) => {
                log::warn!("could not read the command history: {err}");
                Self::default()
            }
        }
    }

    /// Write the history, or say why it could not be written.
    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&crate::config::store_dir())
    }

    /// Queue the history for the background writer.
    ///
    /// The revision is still tracked by the caller; this only removes the
    /// `sync_all` from the UI thread.
    pub fn save_async(&self) -> std::io::Result<()> {
        self.save_async_to(&crate::config::store_dir())
    }

    pub(crate) fn save_async_to(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let text = toml::to_string(self)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        crate::persist::submit(dir.join(FILE), text.into_bytes(), "history");
        Ok(())
    }

    pub(crate) fn save_to(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let text = toml::to_string(self)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        crate::config::atomic_write(&dir.join(FILE), text.as_bytes())
            .map_err(|err| std::io::Error::other(err.to_string()))
    }

    /// Remember one line.
    ///
    /// Repeating a command - the most common thing anyone does at a prompt -
    /// moves it to the end rather than adding a duplicate, so the list stays a
    /// list of commands instead of a log of keystrokes. Blank lines and
    /// pasted giants are dropped.
    pub fn push(&mut self, line: &str) {
        // A leading space means "do not record this" to most shells, and the
        // same courtesy is worth keeping here: it is how a user keeps a
        // password out of a history file. Checked before trimming, since
        // trimming is what would remove the very mark that asks for privacy.
        if line.starts_with(char::is_whitespace) {
            return;
        }
        let line = line.trim();
        if line.is_empty() || line.chars().count() > LONGEST {
            return;
        }
        self.entries.retain(|old| old != line);
        self.entries.push(line.to_string());
        if self.entries.len() > CAPACITY {
            let excess = self.entries.len() - CAPACITY;
            self.entries.drain(..excess);
        }
        self.revision = self.revision.wrapping_add(1);
    }

    /// The lines that match `prefix`, newest first.
    ///
    /// A prefix match comes first because that is what completion means, but a
    /// substring match is kept behind it: typing `log` should still find
    /// `tail -f /var/log/syslog`. Duplicates cannot occur - the list holds each
    /// command once - so the two groups are simply concatenated.
    pub fn matches(&self, prefix: &str, limit: usize) -> Vec<String> {
        let needle = prefix.trim();
        if needle.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut starts = Vec::new();
        let mut contains = Vec::new();
        for entry in self.entries.iter().rev() {
            if entry == needle {
                continue;
            }
            if entry.starts_with(needle) {
                starts.push(entry.clone());
            } else if entry.contains(needle) {
                contains.push(entry.clone());
            }
            if starts.len() >= limit {
                break;
            }
        }
        let room = limit.saturating_sub(starts.len());
        starts.extend(contains.into_iter().take(room));
        starts
    }

    /// Every line, newest first, for the history window.
    pub fn recent(&self) -> impl DoubleEndedIterator<Item = &String> {
        self.entries.iter().rev()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// A number that changes whenever the list does.
    ///
    /// The autosave compares it with the value it last wrote, so an idle window
    /// stops rewriting - and fsyncing - a file nothing has touched.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn clear(&mut self) {
        if !self.entries.is_empty() {
            self.revision = self.revision.wrapping_add(1);
        }
        self.entries.clear();
    }

    /// Drop the oldest entries if a file from a newer build had more.
    fn trim(&mut self) {
        if self.entries.len() > CAPACITY {
            let excess = self.entries.len() - CAPACITY;
            self.entries.drain(..excess);
        }
    }
}

const FILE: &str = "history.toml";

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that has been run before moves to the front rather than
    /// appearing twice, and a line starting with a space is not recorded at
    /// all - that is how a user keeps a secret out of the file.
    #[test]
    fn a_repeated_command_moves_instead_of_duplicating() {
        let mut history = History::default();
        history.push("ls -l");
        history.push("cd /tmp");
        history.push("ls -l");
        assert_eq!(history.len(), 2);
        assert_eq!(
            history.recent().next().map(String::as_str),
            Some("ls -l"),
            "the repeat should be the newest entry"
        );

        history.push("  ");
        assert_eq!(history.len(), 2, "a blank line is not a command");
        history.push(" echo secret");
        assert_eq!(history.len(), 2, "a leading space keeps it out of the file");
    }

    /// The list is bounded, and what falls off is the oldest end.
    #[test]
    fn the_oldest_entries_fall_off() {
        let mut history = History::default();
        for index in 0..CAPACITY + 20 {
            history.push(&format!("cmd{index}"));
        }
        assert_eq!(history.len(), CAPACITY);
        assert_eq!(history.recent().next().unwrap(), "cmd519");
        assert!(
            !history.recent().any(|entry| entry == "cmd0"),
            "the first entry should have been dropped"
        );
    }

    /// Prefix matches come first and a substring match still counts.
    #[test]
    fn a_prefix_beats_a_substring_and_the_newest_comes_first() {
        let mut history = History::default();
        history.push("tail -f /var/log/syslog");
        history.push("ls -l");
        history.push("lsblk");
        let found = history.matches("ls", 5);
        assert_eq!(found[0], "lsblk", "newest prefix match first");
        assert_eq!(found[1], "ls -l");
        assert!(
            !found.iter().any(|line| line.contains("tail")),
            "a substring match must not outrank a prefix match"
        );

        // With room left over, the substring match fills it.
        let found = history.matches("log", 5);
        assert_eq!(found, vec!["tail -f /var/log/syslog".to_string()]);

        assert!(history.matches("", 5).is_empty(), "no needle, no list");
        assert!(history.matches("nothing-like-this", 5).is_empty());
        // The current line is never its own suggestion.
        assert!(history.matches("lsblk", 5).is_empty());
    }

    /// The limit is respected even when many entries match.
    #[test]
    fn the_list_stops_at_the_limit() {
        let mut history = History::default();
        for index in 0..20 {
            history.push(&format!("git status {index}"));
        }
        assert_eq!(history.matches("git", 5).len(), 5);
    }

    #[test]
    fn a_history_survives_a_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = History::default();
        history.push("uname -a");
        history.push("df -h");
        history.save_to(dir.path()).unwrap();

        let back = History::load_from(dir.path());
        assert_eq!(back.len(), 2);
        assert_eq!(back.recent().next().unwrap(), "df -h");
    }

    #[test]
    fn a_missing_or_broken_file_is_an_empty_history() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(History::load_from(dir.path()).len(), 0, "no file");
        std::fs::write(dir.path().join(FILE), b"this is not toml [").unwrap();
        assert_eq!(History::load_from(dir.path()).len(), 0, "garbage");
    }

    /// Clearing leaves nothing behind on the next read either.
    #[test]
    fn clearing_empties_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = History::default();
        history.push("ls");
        history.save_to(dir.path()).unwrap();
        history.clear();
        history.save_to(dir.path()).unwrap();
        assert_eq!(History::load_from(dir.path()).len(), 0);
    }
}
