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

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::vault::Key;

/// A distinct magic keeps a sealed history file from ever being mistaken for
/// the session vault, and vice versa.
const MAGIC: &[u8] = b"myterm-history-v1\0";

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
#[derive(Debug, Default, Clone)]
enum Cipher {
    #[default]
    Plain,
    Sealed(Key),
    /// The file is encrypted and the vault has not been unlocked yet. Never
    /// write in this state: that would replace ciphertext with plaintext.
    Locked,
    /// The file exists but could not be read or parsed. Preserve it; do not
    /// replace it with an empty list.
    Unavailable,
}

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
    /// How this list is stored. Not serialized: it is a property of the file
    /// and the vault, not of the command list.
    #[serde(skip)]
    cipher: Cipher,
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
        Self::load_from_with_key(dir, None)
    }

    /// Read the history, decrypting it when the vault is already unlocked.
    ///
    /// `locked` is the vault policy, not a property of the file. Without it a
    /// missing or plaintext history looked like a writable plaintext store even
    /// while the session vault was locked.
    pub(crate) fn load_from_with_key_locked(
        dir: &Path,
        key: Option<&Key>,
        locked: bool,
    ) -> Self {
        if locked && key.is_none() {
            // Do not display old plaintext history while the user has not
            // unlocked the vault. New commands stay in memory until unlock.
            return Self {
                cipher: Cipher::Locked,
                ..Self::default()
            };
        }
        let idle = match key {
            Some(key) => Cipher::Sealed(key.clone()),
            None if locked => Cipher::Locked,
            None => Cipher::Plain,
        };
        let path = dir.join(FILE);
        let data = match std::fs::read(&path) {
            Ok(data) => {
                crate::persist::note_source(path.clone(), Some(data.clone()));
                data
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                crate::persist::note_source(path.clone(), None);
                return Self {
                    cipher: idle,
                    ..Self::default()
                };
            }
            Err(_) => {
                return Self {
                    cipher: Cipher::Unavailable,
                    ..Self::default()
                };
            }
        };
        if data.starts_with(MAGIC) {
            let Some(key) = key else {
                return Self {
                    cipher: Cipher::Locked,
                    ..Self::default()
                };
            };
            return match key.open_sealed_for(MAGIC, &data) {
                Ok(plain) => Self::from_text(&plain, Cipher::Sealed(key.clone()), true),
                Err(err) => {
                    log::warn!("could not read the encrypted command history: {err}");
                    Self {
                        cipher: Cipher::Locked,
                        ..Self::default()
                    }
                }
            };
        }
        let cipher = key.cloned().map(Cipher::Sealed).unwrap_or(Cipher::Plain);
        Self::from_text(&data, cipher, false)
    }

    pub(crate) fn load_from_with_key(dir: &Path, key: Option<&Key>) -> Self {
        Self::load_from_with_key_locked(dir, key, false)
    }

    fn from_text(data: &[u8], cipher: Cipher, encrypted: bool) -> Self {
        match toml::from_slice::<Self>(data) {
            Ok(mut history) => {
                history.trim();
                history.cipher = cipher;
                history
            }
            Err(_) => {
                // Do not log the TOML diagnostic: it can quote the command
                // that failed to parse. Either way the file is preserved.
                log::warn!("could not read the command history");
                Self {
                    cipher: if encrypted {
                        Cipher::Locked
                    } else {
                        Cipher::Unavailable
                    },
                    ..Self::default()
                }
            }
        }
    }

    /// Adopt the vault key (or lose it) after an unlock, lock, or encryption
    /// change.
    ///
    /// Commands typed while the vault was locked stay in this list and are
    /// merged ahead of the file's contents; nothing is thrown away.
    pub(crate) fn sync_key(&mut self, dir: &Path, key: Option<Key>) {
        match (&self.cipher, key) {
            (Cipher::Locked | Cipher::Unavailable, Some(key)) => {
                let disk = Self::load_from_with_key_locked(dir, Some(&key), false);
                if !matches!(disk.cipher, Cipher::Sealed(_)) {
                    return;
                }
                let mut merged = disk.entries;
                for entry in std::mem::take(&mut self.entries) {
                    if !merged.contains(&entry) {
                        merged.push(entry);
                    }
                }
                self.entries = merged;
                self.trim();
                self.revision = self.revision.wrapping_add(1);
                self.cipher = Cipher::Sealed(key);
            }
            (Cipher::Plain, Some(key)) => {
                self.cipher = Cipher::Sealed(key);
                // A format migration must be written even with no new input.
                self.revision = self.revision.wrapping_add(1);
            }
            (Cipher::Sealed(current), Some(key)) if !current.same_secret(&key) => {
                self.cipher = Cipher::Sealed(key);
                self.revision = self.revision.wrapping_add(1);
            }
            (Cipher::Sealed(_), None) => {
                self.cipher = Cipher::Plain;
                self.revision = self.revision.wrapping_add(1);
            }
            _ => {}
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
        let bytes = self.bytes()?;
        if !crate::persist::submit(dir.join(FILE), bytes, "history") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "the session vault is being changed",
            ));
        }
        Ok(())
    }

    pub(crate) fn save_to(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let bytes = self.bytes()?;
        let path = dir.join(FILE);
        crate::config::atomic_write(&path, &bytes)
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        crate::persist::note_written(path, bytes.to_vec());
        Ok(())
    }

    fn bytes(&self) -> std::io::Result<Vec<u8>> {
        let text = toml::to_string(self)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        match &self.cipher {
            Cipher::Plain => Ok(text.into_bytes()),
            Cipher::Sealed(key) => key
                .seal_for(MAGIC, text.as_bytes())
                .map_err(|err| std::io::Error::other(err.to_string())),
            Cipher::Locked | Cipher::Unavailable => Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "the command history cannot be written until the session vault is unlocked or repaired",
            )),
        }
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

    /// Whether the file is protected by the session vault (or would be once
    /// the vault is unlocked). Used only for the history window's wording.
    pub fn is_encrypted(&self) -> bool {
        matches!(self.cipher, Cipher::Sealed(_) | Cipher::Locked)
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

/// Rewrite the file for a new vault state, keeping the entries.
///
/// Called while enabling or disabling encryption, before the session file
/// is replaced: a crash can then lose the new state, never the history.
pub(crate) fn rotate(
    dir: &Path,
    old: Option<&Key>,
    new: Option<&Key>,
) -> anyhow::Result<()> {
    let path = dir.join(FILE);
    let known = crate::persist::last_written(&path);
    match crate::persist::matches_known(&path) {
        Some(Ok(true)) | None => {}
        Some(Ok(false)) => {
            crate::persist::report_conflict(path.clone());
            anyhow::bail!("history.toml changed on disk; not rotating it");
        }
        Some(Err(err)) => {
            return Err(err).context("checking history.toml before rotation");
        }
    }
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if let Some(crate::persist::Expected::Bytes(expected)) = known {
        if data != expected {
            crate::persist::report_conflict(path.clone());
            anyhow::bail!("history.toml changed while it was being read");
        }
    }
    let plain = if data.starts_with(MAGIC) {
        if let Some(old) = old {
            old.open_sealed_for(MAGIC, &data)?
        } else if let Some(new) = new {
            // A previous finish or the normal autosave may already have
            // encrypted the file with the target key. It is already in the
            // requested state; do not rewrite it with a new nonce.
            if new.open_sealed_for(MAGIC, &data).is_ok() {
                return Ok(());
            }
            return Err(anyhow::anyhow!(
                "the encrypted command history is not sealed with the target key"
            ));
        } else {
            anyhow::bail!(
                "the command history is encrypted but its key is not in the session vault"
            );
        }
    } else {
        zeroize::Zeroizing::new(data)
    };
    let out = match new {
        Some(key) => key.seal_for(MAGIC, plain.as_slice())?,
        None => plain.to_vec(),
    };
    crate::config::atomic_write(&path, &out)?;
    crate::persist::note_written(path, out.clone());
    Ok(())
}

pub(crate) fn is_encrypted(dir: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(dir.join(FILE)) else {
        return false;
    };
    let mut head = [0u8; MAGIC.len()];
    file.read_exact(&mut head).is_ok() && head == MAGIC
}

pub(crate) fn path(dir: &Path) -> std::path::PathBuf {
    dir.join(FILE)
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

    #[test]
    fn a_locked_vault_keeps_history_in_memory_only() {
        let dir = tempfile::tempdir().unwrap();
        let key = Key::random().unwrap();
        let mut locked = History::load_from_with_key_locked(dir.path(), None, true);
        assert!(matches!(locked.cipher, Cipher::Locked));
        locked.push("secret command");
        assert!(
            locked.save_to(dir.path()).is_err(),
            "a locked vault wrote a plaintext history"
        );
        assert!(!dir.path().join(FILE).exists(), "a file was created while locked");

        locked.sync_key(dir.path(), Some(key.clone()));
        locked.save_to(dir.path()).unwrap();
        assert!(is_encrypted(dir.path()));
        let opened = History::load_from_with_key_locked(dir.path(), Some(&key), false);
        assert_eq!(opened.len(), 1);
        assert_eq!(
            opened.recent().next().map(String::as_str),
            Some("secret command")
        );
    }

    #[test]
    fn a_locked_vault_does_not_show_old_plaintext_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = History::default();
        old.push("old command");
        old.save_to(dir.path()).unwrap();

        let locked = History::load_from_with_key_locked(dir.path(), None, true);
        assert_eq!(locked.len(), 0, "plaintext was shown while the vault was locked");

        let key = Key::random().unwrap();
        let mut unlocked = locked;
        unlocked.sync_key(dir.path(), Some(key));
        assert_eq!(unlocked.len(), 1);
        assert_eq!(
            unlocked.recent().next().map(String::as_str),
            Some("old command")
        );
        unlocked.save_to(dir.path()).unwrap();
        assert!(is_encrypted(dir.path()));
    }

    #[test]
    fn a_broken_plaintext_history_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(&path, b"not toml [").unwrap();
        let before = std::fs::read(&path).unwrap();
        let history = History::load_from(dir.path());
        assert_eq!(history.len(), 0);
        assert!(matches!(history.cipher, Cipher::Unavailable));
        assert!(history.save_to(dir.path()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn an_encrypted_history_needs_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = Key::random().unwrap();
        let mut history = History::default();
        history.sync_key(dir.path(), Some(key.clone()));
        history.push("export TOKEN=secret-value");
        history.save_to(dir.path()).unwrap();

        let raw = std::fs::read(dir.path().join(FILE)).unwrap();
        assert!(raw.starts_with(MAGIC), "the history was written in clear text");
        assert!(
            !raw.windows(12).any(|w| w == b"secret-value"),
            "the command is readable in the file"
        );

        let mut locked = History::load_from(dir.path());
        assert_eq!(locked.len(), 0, "ciphertext was read without a key");
        assert!(matches!(locked.cipher, Cipher::Locked));
        locked.push("typed while locked");
        assert!(
            locked.save_to(dir.path()).is_err(),
            "a locked history must not be overwritten with plaintext"
        );
        assert_eq!(std::fs::read(dir.path().join(FILE)).unwrap(), raw);

        let opened = History::load_from_with_key(dir.path(), Some(&key));
        assert_eq!(opened.len(), 1);
        assert_eq!(
            opened.recent().next().map(String::as_str),
            Some("export TOKEN=secret-value")
        );
    }

    #[test]
    fn unlocking_merges_commands_typed_while_locked() {
        let dir = tempfile::tempdir().unwrap();
        let key = Key::random().unwrap();
        let mut history = History::default();
        history.sync_key(dir.path(), Some(key.clone()));
        history.push("old command");
        history.save_to(dir.path()).unwrap();

        let mut locked = History::load_from(dir.path());
        locked.push("new command");
        locked.sync_key(dir.path(), Some(key));
        let entries: Vec<_> = locked.recent().cloned().collect();
        assert_eq!(entries, vec!["new command", "old command"]);
    }

    #[test]
    fn rotation_seals_and_opens_a_plaintext_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = History::default();
        history.push("uname -a");
        history.save_to(dir.path()).unwrap();

        let key = Key::random().unwrap();
        rotate(dir.path(), None, Some(&key)).unwrap();
        assert!(is_encrypted(dir.path()));
        assert_eq!(
            History::load_from_with_key(dir.path(), Some(&key)).len(),
            1
        );
        // A finish step that arrives after the normal autosave already sealed
        // the same file must be idempotent, not demand the old key.
        rotate(dir.path(), None, Some(&key)).unwrap();
        assert_eq!(
            History::load_from_with_key(dir.path(), Some(&key)).len(),
            1
        );
        // A normal autosave after the direct rotation must not look like an
        // external change to the writer's source generation.
        let mut next = History::load_from_with_key(dir.path(), Some(&key));
        next.push("second");
        next.save_async_to(dir.path()).unwrap();
        assert!(crate::persist::flush(std::time::Duration::from_secs(10)));
        assert_eq!(
            History::load_from_with_key(dir.path(), Some(&key)).len(),
            2
        );

        rotate(dir.path(), Some(&key), None).unwrap();
        assert!(!is_encrypted(dir.path()));
        assert_eq!(History::load_from(dir.path()).len(), 2);
    }

    #[test]
    fn an_autosave_does_not_overwrite_a_restored_history_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut original = History::default();
        original.push("original");
        original.save_to(dir.path()).unwrap();
        // Loading records the source generation.
        let _ = History::load_from_with_key(dir.path(), None);
        let restored = b"restored history\n".to_vec();
        std::fs::write(dir.path().join(FILE), &restored).unwrap();
        let mut changed = History::default();
        changed.push("new command");
        changed.save_async_to(dir.path()).unwrap();
        assert!(crate::persist::flush(std::time::Duration::from_secs(10)));
        assert_eq!(std::fs::read(dir.path().join(FILE)).unwrap(), restored);
        let _ = crate::persist::take_conflicts();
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
