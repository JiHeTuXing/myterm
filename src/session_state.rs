//! What was on screen when the program last closed.
//!
//! The sessions file holds what the user *saved*; this holds what they were
//! *looking at* - which tabs were open, how each was split, and which view had
//! the keyboard. It lives in its own file so a corrupt layout can never take
//! the user's saved sessions down with it, and so the file can be deleted to
//! get a clean start.
//!
//! Tabs are restored, connections are not. Coming back to eight tabs must not
//! mean eight SSH handshakes behind a splash screen, and a machine that has
//! been asleep for a week should not silently try to reach hosts that moved.
//! A restored tab draws its session's name and a button, and connects when the
//! user asks.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::{store_dir, Session};

/// The layout of the window when it last closed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowState {
    /// One entry per open tab, in strip order.
    pub tabs: Vec<TabState>,
    /// Which tab had the keyboard.
    pub active: usize,
}

/// One tab: its session and the views it was split into.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TabState {
    /// The session to reopen. Stored whole rather than by name, so a tab whose
    /// session was never saved (a `--host` launch, a temporary one) still comes
    /// back.
    pub session: Session,
    /// One entry per view. `None` for a tab that was never split.
    pub panes: Vec<PaneState>,
    /// Index into `panes` that had the keyboard.
    pub focused: usize,
    /// The name the user gave the tab, if any.
    pub title: Option<String>,
    /// Whether the SFTP dock was showing.
    pub show_browser: bool,
    /// Whether the session list was showing for this tab.
    ///
    /// A per-tab preference rather than a global one: hiding the list for one
    /// session is not a decision about the next, which is what the tab's own
    /// flag existed for in memory. It was not persisted, so every restart fell
    /// back to the global setting.
    pub show_sidebar: bool,
}

impl Default for TabState {
    fn default() -> Self {
        Self {
            session: Session::default(),
            panes: Vec::new(),
            focused: 0,
            title: None,
            show_browser: false,
            show_sidebar: true,
        }
    }
}

/// One view of a split tab.
///
/// Nothing about a view outlives the program: a fresh shell on the way back in
/// gets a fresh screen. What is kept is the tree's shape - how many views, and
/// which way each one was split - because a restored layout that re-arranges
/// itself is worse than no restore at all. The share a dragged divider left
/// behind is not kept: a divider is easy to move again, and a stale one is a
/// source of confusion.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneState {
    /// Whether this view was added below the previous one rather than beside
    /// it. Only meaningful for the second view onwards.
    pub stacked: bool,
    /// The daemon-owned local session this view was attached to.
    ///
    /// Empty for an SSH view and for layouts written before the daemon
    /// existed; the next save fills it in. Keeping it here is what lets a
    /// recovery-started window find the shell that outlived the frozen one.
    #[serde(default)]
    pub daemon_id: String,
}

impl WindowState {
    /// Read the layout, or `None` when there is nothing usable on disk.
    ///
    /// Every failure is a fresh start: a half-written file or one from an
    /// older build must never stop the program from opening.
    pub fn load() -> Option<Self> {
        Self::load_from(&store_dir())
    }

    pub(crate) fn load_from(dir: &Path) -> Option<Self> {
        let data = std::fs::read(dir.join(FILE)).ok()?;
        match toml::from_slice::<WindowState>(&data) {
            Ok(mut state) => {
                for tab in &mut state.tabs {
                    tab.session.adopt_legacy_keepalive();
                }
                Some(state)
            }
            Err(err) => {
                log::warn!("could not read the window layout: {err}");
                None
            }
        }
    }

    /// Write the layout, or say why it could not be written.
    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&store_dir())
    }

    /// Remove the layout file.
    ///
    /// For a file that turned out to hold nothing usable: its contents cannot
    /// be restored, and the save path deliberately refuses to overwrite an
    /// empty layout, so leaving it would keep it on disk forever.
    pub fn discard() -> std::io::Result<()> {
        match std::fs::remove_file(store_dir().join(FILE)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn save_to(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(FILE);
        let text = toml::to_string_pretty(self)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        // The same atomic 0600 write the sessions file uses: a session copied
        // here still names a host, a user and a key path (the password is
        // stripped before it gets this far), and a crash mid-write must leave
        // the previous layout rather than half a file.
        let bytes = text.into_bytes();
        crate::config::atomic_write(&path, &bytes)
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        crate::persist::note_written(path, bytes);
        Ok(())
    }

    /// Queue the layout for the background writer.
    pub(crate) fn save_to_async(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let text = toml::to_string_pretty(self)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        if !crate::persist::submit(dir.join(FILE), text.into_bytes(), "window layout") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "the session vault is being changed",
            ));
        }
        Ok(())
    }

    /// Drop the layout, which is what "start clean" means.
    pub fn clear() {
        let path = store_dir().join(FILE);
        let _ = std::fs::remove_file(&path);
        crate::persist::note_source(path, None);
    }
}

const FILE: &str = "window.toml";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Protocol;

    /// A split keeps the direction it was made in.
    ///
    /// `PaneState` used to be empty - only the count of views was stored - and
    /// the restore always passed `stacked: false`, so a top-and-bottom split
    /// came back side by side on every restart.
    #[test]
    fn a_stacked_split_stays_stacked_through_a_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let state = WindowState {
            active: 0,
            tabs: vec![TabState {
                session: Session::new(Protocol::Ssh),
                panes: vec![
                    PaneState::default(),
                    PaneState {
                        stacked: false,
                        ..Default::default()
                    },
                    PaneState {
                        stacked: true,
                        ..Default::default()
                    },
                ],
                focused: 2,
                title: None,
                show_browser: false,
                show_sidebar: false,
            }],
        };
        state.save_to(dir.path()).unwrap();
        let back = WindowState::load_from(dir.path()).unwrap();
        let panes = &back.tabs[0].panes;
        assert!(!panes[1].stacked, "the second view was split beside");
        assert!(panes[2].stacked, "the third was split below");
        assert!(
            !back.tabs[0].show_sidebar,
            "a tab's own sidebar preference survives"
        );
    }

    /// A restored tab carries the old interval setting with it. `keepalive =
    /// 0` used to mean "off"; it must clear a positive probe limit rather than
    /// let the new fixed 60-second timer turn it into a disconnect policy.
    #[test]
    fn an_old_layout_zero_keepalive_clears_the_probe_limit() {
        let dir = tempfile::tempdir().unwrap();
        let text = r#"
active = 0

[[tabs]]
show_browser = false
show_sidebar = true

[tabs.session]
name = "old"
host = "192.0.2.1"
keepalive = 0
keepalive_max = 20
"#;
        std::fs::write(dir.path().join(FILE), text).unwrap();
        let state = WindowState::load_from(dir.path()).expect("the old layout loads");
        assert_eq!(state.tabs[0].session.keepalive_max(), 0);
    }

    #[test]
    fn a_layout_survives_a_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::new(Protocol::Ssh);
        session.name = "prod".into();
        session.host = "10.0.0.9".into();
        session.username = "deploy".into();
        let state = WindowState {
            active: 1,
            tabs: vec![
                TabState {
                    session: session.clone(),
                    panes: vec![PaneState::default(), PaneState::default()],
                    focused: 1,
                    title: Some("logs".into()),
                    show_browser: true,
                    show_sidebar: true,
                },
                TabState::default(),
            ],
        };
        state.save_to(dir.path()).unwrap();
        let back = WindowState::load_from(dir.path()).unwrap();
        assert_eq!(back.active, 1);
        assert_eq!(back.tabs.len(), 2);
        assert_eq!(back.tabs[0].session.host, "10.0.0.9");
        assert_eq!(back.tabs[0].session.name, "prod");
        assert_eq!(back.tabs[0].panes.len(), 2);
        assert_eq!(back.tabs[0].focused, 1);
        assert_eq!(back.tabs[0].title.as_deref(), Some("logs"));
        assert!(back.tabs[0].show_browser);
    }

    /// A file from an older build, or one that was cut off, must not stop the
    /// program: the layout is a convenience, not a requirement.
    #[test]
    fn an_unreadable_layout_is_a_fresh_start() {
        let dir = tempfile::tempdir().unwrap();
        assert!(WindowState::load_from(dir.path()).is_none(), "no file");
        std::fs::write(dir.path().join(FILE), b"tabs = [ { this is not toml").unwrap();
        assert!(WindowState::load_from(dir.path()).is_none(), "garbage");
        // An unknown key is not an error: a newer build may have written it.
        std::fs::write(dir.path().join(FILE), b"something_new = 3\nactive = 0\n").unwrap();
        let state = WindowState::load_from(dir.path()).expect("unknown keys are tolerated");
        assert!(state.tabs.is_empty());
    }

    /// The layout is written through the same atomic, owner-only path as the
    /// sessions file: a crash mid-write leaves the previous layout rather than
    /// half a file, and no temporary file is left behind.
    #[test]
    fn saving_leaves_no_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        let state = WindowState {
            active: 0,
            tabs: vec![TabState::default()],
        };
        state.save_to(dir.path()).unwrap();
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec![FILE.to_string()], "a temp file was left behind");
    }
}
