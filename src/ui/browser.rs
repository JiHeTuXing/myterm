//! The dual-pane file browser: remote SFTP on the left, local disk on the right.
//!
//! This is the browser that docks next to a terminal, plus a local pane so
//! uploads and downloads are one click (or one drag) away.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use egui::{Color32, CursorIcon, Pos2, Rect, RichText, Sense, Ui, Vec2};
use egui_extras::{Column, TableBuilder, TableRow};
use tokio::sync::mpsc;

use crate::i18n::tr;
use crate::ssh::client::Connection;
use crate::ssh::sftp::{self, Entry, Kind};
use crate::ssh::transfer::{Direction, Job, Phase, Progress, Queue};
use crate::{t, tl};
use crate::ui::properties::{self, Info, Properties};
use crate::ui::{fill_rect, theme};
use crate::util::{human_rate, human_size, human_time, remote_join};

/// How long a finished transfer stays on the progress strip.
const KEEP_FINISHED: std::time::Duration = std::time::Duration::from_secs(2);

/// How far back Back/Forward remembers. A browser left open for a day would
/// otherwise collect every folder it ever showed, and nothing ever reads past
/// the handful of steps a person actually walks.
const HISTORY_CAP: usize = 256;

/// One row of the local pane.
#[derive(Debug, Clone)]
pub struct LocalEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
}

/// What the inline name dialog is asking for.
#[derive(Clone)]
enum Prompt {
    /// Create a folder, in whichever pane the menu was opened from.
    NewFolder { local: bool },
    /// Rename `path` (remote or local).
    Rename { path: String, local: bool },
}

/// The rows the delete button was pressed on, kept until the user says so.
///
/// A list: Ctrl+click picks several files, and deleting them one at a time
/// with a confirmation each would be the worst possible way to empty a folder.
#[derive(Clone)]
enum PendingDelete {
    Remote(Vec<Entry>),
    Local(Vec<LocalEntry>),
}

enum Loaded {
    Remote {
        path: String,
        result: Result<Vec<Entry>, String>,
    },
    /// A local folder read on a worker thread.
    ///
    /// `read_dir` plus a `metadata` per entry is synchronous filesystem work,
    /// and a folder of a few thousand files on a slow disk took long enough on
    /// the UI thread to look like a freeze. The remote pane has always been
    /// read off-thread; the local one now is too.
    Local {
        path: PathBuf,
        entries: Vec<LocalEntry>,
    },
    /// A delete, a rename or a folder created out of sight: read it again.
    Changed,
}

/// One transfer started from this browser, and the moment it stopped.
#[derive(Clone)]
struct Tracked {
    job: Job,
    finished: Option<Instant>,
}

/// Which pane a narrow dock shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Remote,
    Local,
}

/// State of one browser instance (one per tab or docked panel).
pub struct Browser {
    pub path: String,
    /// The height the whole dock had at the top of the frame.
    ///
    /// Measured before the toolbar and the path boxes take their share, so the
    /// file tables can be bounded to what is left. Reading `available_height`
    /// inside the pane answers "as tall as the rows want", which is how the
    /// tables ended up taller than the dock and unable to scroll.
    dock_height: f32,
    pub entries: Vec<Entry>,
    /// The remote rows the user has picked, by index into `entries`.
    ///
    /// A set rather than one index: Ctrl+click adds a row and Shift+click
    /// takes a run, which is how every file manager on the desktop works and
    /// the only way to upload or download several files at once.
    pub selected: HashSet<usize>,
    /// The row a Shift+click measures from, and where the last plain click
    /// landed. Kept even while the set is empty, because a Shift+click after
    /// deselecting still has to know where the run starts.
    anchor: Option<usize>,
    pub local_path: PathBuf,
    pub local: Vec<LocalEntry>,
    pub selected_local: HashSet<usize>,
    anchor_local: Option<usize>,
    pub loading: bool,
    pub error: Option<String>,
    pub filter: String,
    pub path_buffer: String,
    /// Local text of the local pane path box.
    pub local_buffer: String,
    /// Remote folders visited so far, and the position we are standing on.
    ///
    /// Bounded: a session that browses for an hour touches thousands of
    /// folders, and the trail is only there for Back/Forward. Old entries fall
    /// off the front once the list is longer than [`HISTORY_CAP`].
    history: Vec<String>,
    history_pos: usize,
    /// Local folders visited so far, and the position we are standing on.
    local_history: Vec<PathBuf>,
    local_history_pos: usize,
    /// The first remote listing has been requested.
    booted: bool,
    /// The local pane has been read once.
    local_booted: bool,
    /// Focus state of the two path boxes on the previous frame. While one of
    /// them holds the caret its text belongs to the user, not to the pane.
    path_focused: bool,
    local_focused: bool,
    prompt: Option<(Prompt, String)>,
    pane: Pane,
    /// Transfers started from here: the pane shows their progress, then
    /// re-reads the folder they changed.
    jobs: Vec<Tracked>,
    /// The properties window, while one is open.
    props: Option<Properties>,
    /// A delete waiting for its confirmation.
    pending_delete: Option<PendingDelete>,
    /// Something changed out of sight; each pane asks once.
    dirty_remote: bool,
    dirty_local: bool,
    /// The remote pane mirrors the terminal's working directory while on.
    pub follow_cwd: bool,
    /// Set when the user turned follow mode on or off.
    ///
    /// The switch is a setting, not a per-pane flag: turning it on in one tab
    /// means the next tab that opens follows too, and the choice survives a
    /// restart. The browser has no store to write, so it says what happened and
    /// the application records it.
    pub follow_changed: bool,
    /// The last directory follow mode walked to.
    ///
    /// The app re-offers the shell's directory every frame; without this the
    /// pane would ask the server for the same listing again and again, and a
    /// user who browsed somewhere by hand while the shell sat still would be
    /// dragged back on the next frame.
    followed: Option<String>,
    /// The shell integration hint stays dismissed for this browser.
    /// Set when the user asked for the dock on the other side; the app
    /// reads and clears it each frame.
    pub swap_side: bool,
    /// Set by the toolbar's own switch; the app reads and clears it.
    pub hide_requested: bool,
    rx: mpsc::UnboundedReceiver<Loaded>,
    tx: mpsc::UnboundedSender<Loaded>,
}

impl Default for Browser {
    fn default() -> Self {
        Self::new()
    }
}

impl Browser {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            path: "/".into(),
            dock_height: 400.0,
            entries: Vec::new(),
            selected: HashSet::new(),
            anchor: None,
            local_path: download_dir(),
            local: Vec::new(),
            selected_local: HashSet::new(),
            anchor_local: None,
            loading: false,
            error: None,
            filter: String::new(),
            path_buffer: String::new(),
            local_buffer: String::new(),
            history: Vec::new(),
            history_pos: 0,
            local_history: Vec::new(),
            local_history_pos: 0,
            booted: false,
            local_booted: false,
            path_focused: false,
            local_focused: false,
            prompt: None,
            pane: Pane::Remote,
            jobs: Vec::new(),
            props: None,
            pending_delete: None,
            dirty_remote: false,
            dirty_local: false,
            follow_cwd: false,
            follow_changed: false,
            followed: None,
            swap_side: false,
            hide_requested: false,
            rx,
            tx,
        }
    }

    /// The toolbar toggle: on while the remote pane mirrors the terminal.
    ///
    /// An icon rather than a word. Every other control in this row is a glyph,
    /// and a text button in the middle of them stood out as though it were the
    /// only thing worth pressing.
    fn follow_button(&mut self, ui: &mut Ui) {
        let glyph = "\u{1f4cd}";
        let response = if self.follow_cwd {
            theme::primary(ui, egui::RichText::new(glyph).size(13.0))
        } else {
            theme::ghost(ui, glyph)
        };
        let state = if self.follow_cwd {
            t!("Following the terminal's directory - click to stop")
        } else {
            t!("Follow the terminal's directory")
        };
        if response.on_hover_text(state).clicked() {
            self.follow_cwd = !self.follow_cwd;
            self.follow_changed = true;
            // Turning it on should go to the shell's directory now, even if
            // that is where it was told to go before the switch was turned off.
            self.followed = None;
        }
    }

    /// Navigate to `path` without touching the history the user walks with
    /// Back/Forward; used by the follow-terminal mode.
    ///
    /// Following is not navigation: `cd` several times in a shell and the walk
    /// would otherwise fill with folders the user never opened, so Back would
    /// step through a trail nobody asked for. The list still holds the places
    /// the user went by hand, and Back returns to them from wherever the shell
    /// has dragged the pane.
    pub fn follow(&mut self, conn: &Connection, path: impl Into<String>) {
        let path = path.into();
        if path == self.path || self.followed.as_deref() == Some(path.as_str()) {
            return;
        }
        self.followed = Some(path.clone());
        self.load(conn, path);
    }

    /// Ask the server for `path`; results arrive on a later frame.
    fn load(&mut self, conn: &Connection, path: impl Into<String>) {
        let path = path.into();
        self.path_buffer = path.clone();
        self.loading = true;
        // The rows on screen belong to the folder being left. Dropping them
        // means a slow listing shows an empty pane with a spinner instead of
        // the old folder's files sitting under the new path, which looks like
        // a navigation that silently did nothing.
        self.entries.clear();
        self.error = None;
        self.selected.clear();
        self.anchor = None;
        let tx = self.tx.clone();
        let conn = conn.clone();
        tokio::spawn(async move {
            let result = async {
                let sftp = conn.sftp().await.map_err(|e| format!("{e:#}"))?;
                let resolved = sftp::canonicalize(&sftp, &path)
                    .await
                    .unwrap_or(path.clone());
                sftp::list(&sftp, &resolved)
                    .await
                    .map(|entries| (resolved, entries))
                    .map_err(|e| format!("{e:#}"))
            }
            .await;
            let _ = tx.send(match result {
                Ok((resolved, entries)) => Loaded::Remote {
                    path: resolved,
                    result: Ok(entries),
                },
                Err(err) => Loaded::Remote {
                    path,
                    result: Err(err),
                },
            });
        });
    }

    /// Go to `path`, remembering where we came from so Back works.
    pub fn navigate(&mut self, conn: &Connection, path: impl Into<String>) {
        let path = path.into();
        if self.history.is_empty() {
            self.history.push(self.path.clone());
            self.history_pos = 0;
        }
        if self.history.get(self.history_pos).map(String::as_str) != Some(path.as_str()) {
            self.history.truncate(self.history_pos + 1);
            self.history.push(path.clone());
            // Drop from the front, and keep the position pointing at the same
            // entry: removing the oldest shifts every index down by the same
            // amount, so a position that is no longer reachable would lose
            // Forward entirely.
            let overflow = self.history.len().saturating_sub(HISTORY_CAP);
            if overflow > 0 {
                self.history.drain(..overflow);
                self.history_pos = self.history_pos.saturating_sub(overflow);
            }
            self.history_pos = self.history.len() - 1;
        }
        self.load(conn, path);
    }

    /// Walk the remote history; `-1` is Back, `1` is Forward.
    pub fn step_history(&mut self, conn: &Connection, delta: isize) {
        let Some(next) = self.history_pos.checked_add_signed(delta) else {
            return;
        };
        if next >= self.history.len() {
            return;
        }
        self.history_pos = next;
        let path = self.history[next].clone();
        self.load(conn, path);
    }

    /// Open a local folder, remembering where we came from so Back works.
    fn open_local(&mut self, dir: PathBuf) {
        if self.local_history.is_empty() {
            self.local_history.push(self.local_path.clone());
            self.local_history_pos = 0;
        }
        if self
            .local_history
            .get(self.local_history_pos)
            .map(PathBuf::as_path)
            != Some(dir.as_path())
        {
            self.local_history.truncate(self.local_history_pos + 1);
            self.local_history.push(dir.clone());
            let overflow = self.local_history.len().saturating_sub(HISTORY_CAP);
            if overflow > 0 {
                self.local_history.drain(..overflow);
                self.local_history_pos = self.local_history_pos.saturating_sub(overflow);
            }
            self.local_history_pos = self.local_history.len() - 1;
        }
        self.local_path = dir;
        self.refresh_local();
    }

    /// Walk the local history; `-1` is Back, `1` is Forward.
    fn step_local(&mut self, delta: isize) {
        let Some(next) = self.local_history_pos.checked_add_signed(delta) else {
            return;
        };
        if next >= self.local_history.len() {
            return;
        }
        self.local_history_pos = next;
        self.local_path = self.local_history[next].clone();
        self.refresh_local();
    }

    /// Re-read the local pane.
    ///
    /// The read happens on a worker thread: `read_dir` plus a `metadata` per
    /// entry is synchronous filesystem work, and a big folder on a slow disk
    /// blocked the UI thread long enough to look like a freeze. The answer
    /// arrives as a [`Loaded::Local`] and is applied by `poll`.
    ///
    /// The selection is cleared immediately rather than when the answer lands:
    /// the rows it named belong to the listing that is being replaced, and a
    /// delete pressed in the meantime must not act on them.
    pub fn refresh_local(&mut self) {
        self.selected_local.clear();
        self.anchor_local = None;
        self.local_booted = true;
        self.local_buffer = self.local_path.to_string_lossy().into_owned();
        let path = self.local_path.clone();
        let tx = self.tx.clone();
        // The UI thread must never block on a filesystem, and `std::fs` has no
        // async form, so a plain thread does the walk. It is short-lived and
        // sends one message, so the cost is a thread per folder change - which
        // is a human-speed event.
        let spawned = std::thread::Builder::new()
            .name("myterm-local-dir".into())
            .spawn(move || {
                let entries = read_dir(&path);
                let _ = tx.send(Loaded::Local { path, entries });
            });
        if let Err(err) = spawned {
            log::warn!("could not read the local folder: {err}");
        }
    }

    /// Read the local folder right now, on this thread.
    ///
    /// Only for a caller that cannot wait for a frame: the folder listing that
    /// is being walked has just changed on disk and the answer is needed to
    /// build a prompt. Everything else goes through [`Self::refresh_local`].
    #[cfg(test)]
    fn refresh_local_now(&mut self) {
        self.local = read_dir(&self.local_path);
        self.selected_local.clear();
        self.anchor_local = None;
        self.local_booted = true;
        self.local_buffer = self.local_path.to_string_lossy().into_owned();
    }

    fn poll(&mut self) {
        while let Ok(loaded) = self.rx.try_recv() {
            match loaded {
                Loaded::Remote { path, result } => {
                    self.loading = false;
                    match result {
                        Ok(entries) => {
                            self.path = path.clone();
                            self.path_buffer = path;
                            self.entries = entries;
                            self.error = None;
                        }
                        Err(err) => self.error = Some(err),
                    }
                }
                Loaded::Local { path, entries } => {
                    // A listing for a folder the user has already left is
                    // stale: showing it would put one folder's files under
                    // another folder's path. The newest request wins because
                    // the answer names the path it read.
                    if path == self.local_path {
                        self.local = entries;
                    }
                }
                Loaded::Changed => self.dirty_remote = true,
            }
        }
    }

    /// Retire the transfers that are over, and mark whatever they changed.
    fn poll_jobs(&mut self) {
        for tracked in &mut self.jobs {
            if tracked.finished.is_some() || !tracked.job.is_finished() {
                continue;
            }
            let state = tracked.job.snapshot();
            tracked.finished = Some(Instant::now());
            if tracked.job.direction == Direction::Upload {
                self.dirty_remote = true;
            } else {
                self.dirty_local = true;
            }
            if let Phase::Failed(err) = state.phase {
                self.error = Some(if tracked.job.direction == Direction::Upload {
                    t!("upload failed: {0}", err)
                } else {
                    t!("download failed: {0}", err)
                });
            }
        }
        self.jobs.retain(|tracked| {
            tracked
                .finished
                .is_none_or(|at| at.elapsed() < KEEP_FINISHED)
        });
    }

    /// Watch one transfer: the strip shows it, and the pane re-reads itself.
    fn track(&mut self, job: Job) {
        self.jobs.push(Tracked {
            job,
            finished: None,
        });
    }

    /// Whether a transfer started here is still running.
    ///
    /// The application asks this every frame: a finished upload only re-reads
    /// the folder when `poll_jobs` runs, and that runs when the browser is
    /// drawn. Without a repaint requested while a transfer is in flight, the
    /// last frame could come before the job finished, and the new file stayed
    /// invisible until the user clicked something - the reported "I uploaded
    /// and saw no change".
    pub fn has_active_jobs(&self) -> bool {
        self.jobs.iter().any(|tracked| !tracked.job.is_finished())
    }

    /// Upload one dropped path into the directory the remote pane shows.
    ///
    /// Public so the application can act on a drop that arrived while the
    /// panel was hidden: a file dragged onto the window is a request to copy
    /// it, and dropping it silently because the browser happened to be closed
    /// is the kind of thing that makes a program feel broken.
    pub fn upload_dropped(&mut self, conn: &Connection, queue: &Queue, path: PathBuf) {
        self.upload_path(conn, queue, path);
    }

    fn upload_path(&mut self, conn: &Connection, queue: &Queue, path: PathBuf) {
        let into = self.path.clone();
        if path.is_dir() {
            for job in queue.upload_files(conn.clone(), path, into, true) {
                self.track(job);
            }
        } else {
            self.track(queue.upload(conn.clone(), path, into, false));
        }
    }

    /// Re-read both panes - the toolbar button and the blank-area menu share it.
    fn refresh(&mut self, conn: Option<&Connection>) {
        if let Some(conn) = conn {
            self.load(conn, self.path.clone());
        }
        self.refresh_local();
    }

    /// The picked remote rows, in the order they are listed.
    ///
    /// A set has no order of its own, and a download of five files that
    /// arrives in a different order every time reads as a bug. Sorting by the
    /// listing index keeps the queue in the order the user sees.
    fn selected_remote_entries(&self) -> Vec<Entry> {
        let mut picked: Vec<usize> = self.selected.iter().copied().collect();
        picked.sort_unstable();
        picked
            .into_iter()
            .filter_map(|index| self.entries.get(index).cloned())
            .collect()
    }

    /// The remote row a one-at-a-time action should use.
    ///
    /// Rename and Properties describe a single row; with several picked it is
    /// the anchor - the one the user touched last - so the action matches what
    /// the pointer was on.
    fn anchor_remote_entry(&self) -> Option<Entry> {
        let index = self
            .anchor
            .filter(|index| self.selected.contains(index))
            .or_else(|| self.selected.iter().min().copied())?;
        self.entries.get(index).cloned()
    }

    fn selected_local_entries(&self) -> Vec<LocalEntry> {
        let mut picked: Vec<usize> = self.selected_local.iter().copied().collect();
        picked.sort_unstable();
        picked
            .into_iter()
            .filter_map(|index| self.local.get(index).cloned())
            .collect()
    }

    fn anchor_local_entry(&self) -> Option<LocalEntry> {
        let index = self
            .anchor_local
            .filter(|index| self.selected_local.contains(index))
            .or_else(|| self.selected_local.iter().min().copied())?;
        self.local.get(index).cloned()
    }

    /// Download every picked remote row into the folder the local pane shows.
    fn download_here(&mut self, conn: Option<&Connection>, queue: &Queue) {
        let picked = self.selected_remote_entries();
        let Some(conn) = conn else {
            return;
        };
        let into = self.local_path.clone();
        for entry in picked {
            let job = queue.download(
                conn.clone(),
                entry.path,
                into.clone(),
                entry.kind == Kind::Directory,
            );
            self.track(job);
        }
    }

    /// The blank-area "Upload file": pick local files, then send them here.
    fn pick_upload(&mut self, conn: Option<&Connection>, queue: &Queue) {
        let Some(conn) = conn else {
            return;
        };
        let Some(paths) = rfd::FileDialog::new()
            .set_title(t!("Select files to upload"))
            .set_directory(self.local_path.clone())
            .pick_files()
        else {
            return;
        };
        for path in paths {
            self.upload_path(conn, queue, path);
        }
    }

    /// The context-menu Download: ask where the copy should go first.
    ///
    /// A folder is chosen as a folder so the tree keeps its shape; a file gets
    /// a save dialog, so its name can change on the way in.
    fn download_somewhere(&mut self, conn: Option<&Connection>, queue: &Queue, entry: &Entry) {
        let Some(conn) = conn else {
            return;
        };
        let dialog = rfd::FileDialog::new()
            .set_title(t!("Choose where to save {0}", entry.name.clone()))
            .set_directory(self.local_path.clone());
        let target = if entry.kind == Kind::Directory {
            dialog.pick_folder().map(|dir| (dir, true))
        } else {
            dialog
                .set_file_name(entry.name.clone())
                .save_file()
                .map(|file| (file, false))
        };
        let Some((target, folder)) = target else {
            return;
        };
        let path = entry.path.clone();
        let job = if folder {
            queue.download(conn.clone(), path, target, true)
        } else {
            queue.download_to_file(conn.clone(), path, target)
        };
        self.track(job);
    }

    /// A slim progress row for every transfer started from this browser.
    fn transfer_bar(&mut self, ui: &mut Ui) {
        if self.jobs.is_empty() {
            return;
        }
        let (good, _, bad, _) = theme::tones(ui);
        let (accent, muted) = (theme::accent(ui), theme::muted(ui));
        let live: Vec<(Job, Progress)> = self
            .jobs
            .iter()
            .map(|tracked| (tracked.job.clone(), tracked.job.snapshot()))
            .collect();
        egui::ScrollArea::vertical()
            .id_salt("browser-transfers")
            .max_height((ui.available_height() * 0.35).min(180.0))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for (job, state) in &live {
                    let name = if state.current.is_empty() {
                        job.source.clone()
                    } else {
                        state.current.clone()
                    };
                    let running = !state.phase.is_finished();
                    let glyph = match state.phase {
                        Phase::Done => "\u{2713}",
                        Phase::Cancelled => "\u{2212}",
                        Phase::Failed(_) => "\u{26a0}",
                        Phase::Queued => "\u{23f8}",
                        Phase::Running => "\u{2026}",
                    };
                    let text = t!(
                        "{0} - {1} / {2} - {3}",
                        state.phase.label(),
                        human_size(state.done),
                        human_size(state.total),
                        human_rate(state.rate())
                    );
                    let mut cancel = false;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(job.direction.arrow())
                                .size(11.5)
                                .color(accent),
                        );
                        ui.add(
                            egui::Label::new(RichText::new(&name).size(11.5).color(muted))
                                .truncate(),
                        )
                        .on_hover_text(&name);
                        let right = ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if running {
                                    theme::ghost(ui, "\u{2715}")
                                        .on_hover_text(t!("Cancel this transfer"))
                                        .clicked()
                                } else {
                                    ui.label(RichText::new(glyph).size(11.5).color(muted));
                                    false
                                }
                            },
                        );
                        cancel = right.inner;
                    });
                    if cancel {
                        job.cancel();
                    }
                    // The label rides on top of the bar rather than inside it, so the
                    // numbers stay readable while the fill runs underneath them.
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
                        text,
                        tone,
                    );
                }
            });
    }

    fn matches_filter(&self, name: &str) -> bool {
        self.filter.is_empty() || name.to_lowercase().contains(&self.filter.to_lowercase())
    }

    /// Draw the browser. `conn` is `None` for a purely local browser.
    pub fn ui(&mut self, ui: &mut Ui, conn: Option<&Connection>, queue: &Queue) {
        self.poll();
        self.poll_jobs();
        // The room the whole dock has, measured once before anything is laid
        // out. A pane's own `available_height` inside a top-down layout answers
        // "as tall as the contents ask", which is the number the tables were
        // being bounded to - so they were never bounded at all and never
        // scrolled.
        self.dock_height = ui.available_height();
        if self.dirty_local {
            self.dirty_local = false;
            self.refresh_local();
        }
        if self.dirty_remote {
            self.dirty_remote = false;
            if let Some(conn) = conn {
                self.load(conn, self.path.clone());
            }
        }
        // A path box mirrors its pane, but never while the user is editing it.
        if !self.path_focused {
            self.path_buffer = self.path.clone();
        }
        if !self.local_focused {
            self.local_buffer = self.local_path.to_string_lossy().into_owned();
        }
        if !self.local_booted {
            self.refresh_local();
        }
        if !self.booted {
            if let Some(conn) = conn {
                self.booted = true;
                self.history = vec![self.path.clone()];
                self.history_pos = 0;
                self.load(conn, self.path.clone());
            }
        }

        // A docked browser is narrow: give one pane the whole width.
        let wide = ui.available_width() >= 760.0;
        self.toolbar(ui, conn, wide);
        if let Some(error) = &self.error {
            let text = error.clone();
            let (_, _, bad, _) = theme::tones(ui);
            ui.label(RichText::new(text).size(11.5).color(bad));
        }
        // Drawn before the panes so the lists get whatever height is left.
        self.transfer_bar(ui);

        let mut remote = RemoteCmd::default();
        let mut local = LocalCmd::default();

        // Drawn first so the file list gets whatever height is left over.
        let bar = if wide {
            PaneBar::default()
        } else {
            self.pane_bar(ui)
        };

        if wide {
            let middle = 46.0;
            // Measured here, once the toolbar and pane bar have taken their share.
            let pane = ((ui.available_width() - middle) / 2.0).max(140.0);
            let height = ui.available_height();
            let top = ui.cursor().min.y;
            let left = ui.cursor().min.x;
            let down = egui::Layout::top_down(egui::Align::Min);
            // Each pane gets a box of its own, stacked top-down: a plain
            // `allocate_ui` would hand it this row's left-to-right layout, and
            // the table header would end up sitting beside its own list.
            remote = fill_rect(
                ui,
                Rect::from_min_size(Pos2::new(left, top), Vec2::new(pane, height)),
                down,
                |ui| self.remote_table(ui, conn.is_some()),
            );
            fill_rect(
                ui,
                Rect::from_min_size(Pos2::new(left + pane, top), Vec2::new(middle, height)),
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    ui.add_space(24.0);
                    // The remote pane is on the left and the local one on the
                    // right, so an upload travels left and a download travels
                    // right. The arrows were the other way round, and a user
                    // who selected a local file and pressed the arrow pointing
                    // at the remote pane asked for a download of whatever was
                    // selected on the far side - usually nothing - so the
                    // button looked dead.
                    let can_upload = !self.selected_local.is_empty();
                    let can_download = !self.selected.is_empty();
                    if ui
                        .add_enabled(
                            can_upload,
                            egui::Button::new(t!("\u{2190}")).small(),
                        )
                        .on_hover_text(t!("Upload the selected local item"))
                        .clicked()
                    {
                        local.upload = true;
                    }
                    if ui
                        .add_enabled(
                            can_download,
                            egui::Button::new(t!("\u{2192}")).small(),
                        )
                        .on_hover_text(t!("Download the selected remote item"))
                        .clicked()
                    {
                        remote.download = true;
                    }
                    ui.add_space(8.0);
                    if theme::ghost(ui, t!("\u{1f5d}"))
                        .on_hover_text(t!("Delete"))
                        .clicked()
                    {
                        remote.remove = true;
                    }
                    if theme::ghost(ui, t!("\u{270e}"))
                        .on_hover_text(t!("Rename"))
                        .clicked()
                    {
                        remote.rename = true;
                    }
                },
            );
            local = fill_rect(
                ui,
                Rect::from_min_size(
                    Pos2::new(left + pane + middle, top),
                    Vec2::new(pane, height),
                ),
                down,
                |ui| self.local_table(ui),
            );
        } else if self.pane == Pane::Remote {
            remote = self.remote_table(ui, conn.is_some());
        } else {
            local = self.local_table(ui);
        }

        // Merge what the narrow-dock buttons asked for.
        if bar.download {
            remote.download = true;
        }
        if bar.upload {
            local.upload = true;
        }
        if bar.remove {
            if self.pane == Pane::Remote {
                remote.remove = true;
            } else {
                local.remove = true;
            }
        }
        if bar.rename {
            if self.pane == Pane::Remote {
                remote.rename = true;
            } else {
                local.rename = true;
            }
        }
        if bar.refresh {
            self.refresh(conn);
        }

        // Act on what the panes asked for.
        if let Some(path) = remote.navigate {
            if let Some(conn) = conn {
                self.navigate(conn, path);
            }
        }
        if remote.refresh {
            self.refresh(conn);
        }
        if remote.new_folder {
            self.prompt = Some((Prompt::NewFolder { local: false }, t!("New folder").into()));
        }
        if remote.upload {
            self.pick_upload(conn, queue);
        }
        if let Some(entry) = remote.save_as {
            self.download_somewhere(conn, queue, &entry);
        }
        if let Some(entry) = remote.properties {
            if let Some(conn) = conn {
                self.props = Some(Properties::remote(conn, remote_info(&entry)));
            }
        }
        // A double click or the arrow button means "straight into the other
        // pane". The context menu asks where to put it instead.
        if remote.download {
            self.download_here(conn, queue);
        }
        if let Some(entry) = remote.download_entry {
            let into = self.local_path.clone();
            if let Some(conn) = conn {
                let job = queue.download(
                    conn.clone(),
                    entry.path,
                    into,
                    entry.kind == Kind::Directory,
                );
                self.track(job);
            }
        }
        if remote.remove {
            let doomed = self.selected_remote_entries();
            if !doomed.is_empty() {
                self.pending_delete = Some(PendingDelete::Remote(doomed));
            }
        }
        if remote.rename {
            // A rename is one name for one thing; with several rows picked it
            // acts on the row the pointer was on, which is the only one the
            // name box can describe.
            if let Some(entry) = self.anchor_remote_entry() {
                self.prompt = Some((
                    Prompt::Rename {
                        path: entry.path.clone(),
                        local: false,
                    },
                    entry.name,
                ));
            }
        }

        if let Some(dir) = local.open {
            self.open_local(dir);
        }
        if local.refresh {
            self.refresh(conn);
        }
        if local.new_folder {
            self.prompt = Some((Prompt::NewFolder { local: true }, t!("New folder").into()));
        }
        if let Some(entry) = local.properties {
            self.props = Some(Properties::local(local_info(&entry)));
        }
        if local.upload {
            if let Some(conn) = conn {
                for entry in self.selected_local_entries() {
                    self.upload_path(conn, queue, entry.path);
                }
            }
        }
        if local.rename {
            if let Some(entry) = self.anchor_local_entry() {
                self.prompt = Some((
                    Prompt::Rename {
                        path: entry.path.to_string_lossy().into_owned(),
                        local: true,
                    },
                    entry.name,
                ));
            }
        }
        if local.remove {
            let doomed = self.selected_local_entries();
            if !doomed.is_empty() {
                self.pending_delete = Some(PendingDelete::Local(doomed));
            }
        }

        // Files dropped from Explorer go to the remote side.
        let dropped: Vec<PathBuf> = ui.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            if let Some(conn) = conn {
                for path in dropped {
                    self.upload_path(conn, queue, path);
                }
            }
        }

        self.prompt_dialog(ui, conn);
        self.confirm_delete_ui(ui, conn);
        self.properties_dialog(ui, conn);
    }

    /// The properties window for one row, and the refresh it may have earned.
    fn properties_dialog(&mut self, ui: &mut Ui, conn: Option<&Connection>) {
        let mut outcome = properties::Outcome::default();
        let mut closed = false;
        if let Some(props) = &mut self.props {
            let (asked, done) = props.ui(ui, conn);
            outcome = asked;
            closed = done;
        }
        if outcome.refresh {
            self.dirty_remote = true;
            self.dirty_local = true;
        }
        if closed {
            self.props = None;
        }
    }

    /// Pane switcher and transfer buttons for the narrow right-hand dock.
    fn pane_bar(&mut self, ui: &mut Ui) -> PaneBar {
        let mut bar = PaneBar::default();
        theme::hairline(ui);
        ui.add_space(3.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            // A segmented switch: the two panes are one control, not two buttons.
            let group = egui::Frame::new()
                .fill(ui.visuals().extreme_bg_color)
                .stroke((1.0, theme::border(ui)))
                .corner_radius(8_u8)
                .inner_margin(2);
            group.show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for (label, pane) in [(t!("Remote"), Pane::Remote), (t!("Local"), Pane::Local)]
                    {
                        if ui.selectable_label(self.pane == pane, label).clicked() {
                            self.pane = pane;
                        }
                    }
                });
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::ghost(ui, t!("\u{1f5d}"))
                    .on_hover_text(t!("Delete the selected item"))
                    .clicked()
                {
                    bar.remove = true;
                }
                if theme::ghost(ui, t!("\u{270e}"))
                    .on_hover_text(t!("Rename the selected item"))
                    .clicked()
                {
                    bar.rename = true;
                }
                if theme::ghost(ui, t!("\u{21bb}"))
                    .on_hover_text(t!("Refresh both panes"))
                    .clicked()
                {
                    bar.refresh = true;
                }
                // The arrow is the direction the file travels: down into the
                // local pane, up into the remote one.
                if theme::ghost(ui, t!("\u{2193}"))
                    .on_hover_text(t!("Download the selected remote item"))
                    .clicked()
                {
                    bar.download = true;
                }
                if theme::ghost(ui, t!("\u{2191}"))
                    .on_hover_text(t!("Upload the selected local item"))
                    .clicked()
                {
                    bar.upload = true;
                }
                // The follow switch lives in the toolbar above, where there is
                // room for it. A second copy here overflowed the row into the
                // Remote/Local switch whenever the dock was narrow, and the pin
                // was painted on top of the 本地 label.
            });
        });
        ui.add_space(3.0);
        bar
    }
    /// Navigation buttons and an editable path box for each visible pane.
    fn toolbar(&mut self, ui: &mut Ui, conn: Option<&Connection>, wide: bool) {
        ui.horizontal_wrapped(|ui| {
            // The dock's own switch, beside the dock it hides: the terminal's
            // tab strip is at the top of the window and the panel may be
            // anywhere, so the control belongs with the panel.
            if theme::ghost(ui, "\u{2630}")
                .on_hover_text(t!("Hide the file browser"))
                .clicked()
            {
                self.hide_requested = true;
            }
            if theme::ghost(ui, t!("\u{21bb}"))
                .on_hover_text(t!("Refresh"))
                .clicked()
            {
                if let Some(conn) = conn {
                    self.load(conn, self.path.clone());
                }
                self.refresh_local();
            }
            if theme::ghost(ui, "+")
                .on_hover_text(t!("New remote folder"))
                .clicked()
            {
                self.prompt = Some((Prompt::NewFolder { local: false }, t!("New folder").into()));
            }
            if theme::ghost(ui, t!("\u{1f4c2}"))
                .on_hover_text(t!("Open the local folder in Explorer"))
                .clicked()
            {
                open_in_explorer(&self.local_path);
            }
            self.follow_button(ui);
            if theme::ghost(ui, "\u{21c4}")
                .on_hover_text(t!("Move this panel to the other side"))
                .clicked()
            {
                self.swap_side = true;
            }
            if self.follow_cwd {
                // The dock is drawn before the terminal, so the directory for
                // this frame is not known yet: `follow_cwd_tick` walks the pane
                // there once the shell has been read.
            }
        });
        ui.add_space(2.0);

        let remote = path_row(
            ui,
            "/remote/path",
            &mut self.path_buffer,
            &mut self.path_focused,
            self.history_pos > 0,
            self.history_pos + 1 < self.history.len(),
        );
        match remote {
            RowAction::Back(delta) => {
                if let Some(conn) = conn {
                    self.step_history(conn, delta);
                }
            }
            RowAction::Up => {
                if let Some(conn) = conn {
                    let parent = crate::util::remote_parent(&self.path);
                    self.navigate(conn, parent);
                }
            }
            RowAction::Go => {
                let target = self.path_buffer.trim().to_string();
                match conn {
                    Some(conn) if !target.is_empty() => self.navigate(conn, target),
                    _ => self.path_buffer = self.path.clone(),
                }
            }
            RowAction::None => {}
        }

        if wide || self.pane == Pane::Local {
            let local = path_row(
                ui,
                "C:\\path\\to\\folder",
                &mut self.local_buffer,
                &mut self.local_focused,
                self.local_history_pos > 0,
                self.local_history_pos + 1 < self.local_history.len(),
            );
            match local {
                RowAction::Back(delta) => self.step_local(delta),
                RowAction::Up => {
                    if let Some(parent) = self.local_path.parent().map(PathBuf::from) {
                        self.open_local(parent);
                    }
                }
                RowAction::Go => {
                    let raw = self.local_buffer.trim().to_string();
                    let candidate = PathBuf::from(&raw);
                    if candidate.is_dir() {
                        self.open_local(candidate);
                    } else if raw.is_empty() {
                        self.local_buffer = self.local_path.to_string_lossy().into_owned();
                    } else {
                        self.error = Some(t!("not a folder: {0}", raw));
                    }
                }
                RowAction::None => {}
            }
        }

        ui.add_sized(
            [ui.available_width(), 24.0],
            egui::TextEdit::singleline(&mut self.filter)
                .hint_text(t!("\u{2315} Filter by name"))
                .vertical_align(egui::Align::Center),
        );
    }

    fn remote_table(&mut self, ui: &mut Ui, connected: bool) -> RemoteCmd {
        // A listing in flight says so. `load` clears the old rows, so without
        // this the pane would be simply empty and a slow server would look
        // like a folder with nothing in it.
        if self.loading {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(13.0));
                ui.label(
                    RichText::new(t!("Listing..."))
                        .size(11.5)
                        .color(theme::muted(ui)),
                );
            });
        }
        let rows: Vec<usize> = (0..self.entries.len())
            .filter(|i| self.matches_filter(&self.entries[*i].name))
            .collect();
        let mut cmd = RemoteCmd::default();
        // Walking out of a folder belongs in the list itself, not only on the
        // toolbar above it. The root has no parent to offer.
        let parent = crate::util::remote_parent(&self.path);
        let can_up = connected && parent != self.path;

        let muted = theme::muted(ui);
        let head = |ui: &mut Ui, text: &str| {
            ui.label(RichText::new(text).size(11.5).strong().color(muted));
        };
        let (columns, show_time) = fit_columns(ui.available_width());
        // The table has to be told how tall it may be, not left to grow to its
        // contents: with `auto_shrink` on the vertical axis it asked for one
        // row per entry, ran off the bottom of the dock, and had nothing to
        // scroll - which is why the wheel did nothing and no scrollbar
        // appeared. `max_scroll_height` bounds it to the room the pane has and
        // `min_scrolled_height` gives the wheel something to move.
        let body_room = (self.dock_height * 0.52).max(120.0);
        // The modifier state is read before the table takes `ui`: a click
        // inside the body cannot borrow it again, and the click's meaning
        // depends on what was held when it happened.
        let held = ui.input(|i| i.modifiers);
        let mut table = TableBuilder::new(ui)
            .striped(true)
            // Cells inherit the layout of the pane that draws them, and that pane
            // is a top-down one: every label stuck to the top of its row while the
            // stripe - and the selection bar - filled the whole height of it.
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            // Shrink to the dock rather than asking for the full column width:
            // a side panel grows to whatever its content wants, and this table
            // used to inflate the dock a few pixels every single frame.
            .auto_shrink([false, false])
            .min_scrolled_height(body_room)
            .max_scroll_height(body_room);
        for column in columns {
            table = table.column(column);
        }
        table
            .header(24.0, |mut row| {
                row.col(|ui| {
                    head(ui, t!("Name"));
                });
                row.col(|ui| {
                    head(ui, t!("Size"));
                });
                if show_time {
                    row.col(|ui| {
                        head(ui, t!("Modified"));
                    });
                }
            })
            .body(|mut body| {
                if can_up {
                    body.row(23.0, |mut row| {
                        if parent_row(&mut row, "remote-parent", show_time, muted) {
                            cmd.navigate = Some(parent.clone());
                        }
                    });
                }
                // `rows` rather than one `row` per entry: only the rows on
                // screen are built. A folder with a few thousand files used to
                // lay out a widget, a hit test and a context menu for every one
                // of them, on every frame the dock was open.
                body.rows(23.0, rows.len(), |mut row| {
                    let index = rows[row.index()];
                    {
                        let entry = self.entries[index].clone();
                        let selected = self.selected.contains(&index);
                        let glyph = match entry.kind {
                            Kind::Directory => "\u{1f4c1}",
                            Kind::Symlink => "\u{1f517}",
                            Kind::File => "\u{1f4c4}",
                            Kind::Other => "\u{2753}",
                        };
                        row.set_selected(selected);
                        // Every cell of the row answers to the same pointer, so
                        // that the empty part of a row still means that row.
                        let mut cells = Vec::new();
                        row.col(|ui| {
                            cells.push(cell(ui, "remote-name", index, |ui| {
                                ui.add(
                                    egui::Label::new(format!("{glyph} {}", entry.name))
                                        .truncate()
                                        .selectable(false),
                                );
                            }));
                        });
                        row.col(|ui| {
                            cells.push(cell(ui, "remote-size", index, |ui| {
                                let text = if entry.kind == Kind::Directory {
                                    "--".to_string()
                                } else {
                                    human_size(entry.size)
                                };
                                ui.label(RichText::new(text).size(11.5).color(muted));
                            }));
                        });
                        if show_time {
                            row.col(|ui| {
                                cells.push(cell(ui, "remote-time", index, |ui| {
                                    ui.label(
                                        RichText::new(human_time(entry.mtime))
                                            .size(11.5)
                                            .color(muted),
                                    );
                                }));
                            });
                        }
                        for response in cells {
                            let response = response.on_hover_cursor(CursorIcon::PointingHand);
                            if response.clicked() {
                                let kind = click_kind(held, index);
                                apply_click(&mut self.selected, &mut self.anchor, kind, &rows);
                            }
                            if response.double_clicked() {
                                match entry.kind {
                                    Kind::Directory => cmd.navigate = Some(entry.path.clone()),
                                    _ => cmd.download_entry = Some(entry.clone()),
                                }
                            }
                            response.context_menu(|ui| {
                                // A right-click inside an existing selection
                                // acts on all of it; on a row outside it, the
                                // row becomes the selection first. Without the
                                // test, right-clicking one of five picked files
                                // silently dropped the other four.
                                if !self.selected.contains(&index) {
                                    self.selected.clear();
                                    self.selected.insert(index);
                                    self.anchor = Some(index);
                                }
                                let count = self.selected.len();
                                if entry.is_dir() && ui.button(tl!("Open")).clicked() {
                                    cmd.navigate = Some(entry.path.clone());
                                    ui.close();
                                }
                                // With several rows picked, "Download" means
                                // the same thing the arrow does - all of them
                                // into the local folder - because a save dialog
                                // can only name one file. With one row it keeps
                                // asking where to put it.
                                let download = if count > 1 {
                                    t!("Download {0} items", count)
                                } else {
                                    t!("Download").to_string()
                                };
                                if ui.button(download).clicked() {
                                    if count > 1 {
                                        cmd.download = true;
                                    } else {
                                        cmd.save_as = Some(entry.clone());
                                    }
                                    ui.close();
                                }
                                if ui.button(tl!("Rename")).clicked() {
                                    cmd.rename = true;
                                    ui.close();
                                }
                                let delete = if count > 1 {
                                    t!("Delete {0} items", count)
                                } else {
                                    t!("Delete").to_string()
                                };
                                if ui.button(delete).clicked() {
                                    cmd.remove = true;
                                    ui.close();
                                }
                                if ui.button(tl!("Properties")).clicked() {
                                    cmd.properties = Some(entry.clone());
                                    ui.close();
                                }
                            });
                        }
                    }
                });
            });

        // Below the last row the pane belongs to the folder itself, so a
        // right-click there is about the folder rather than about a file.
        let blank = ui.available_rect_before_wrap();
        let blank = ui.interact(blank, ui.id().with("remote-blank"), Sense::click());
        blank.context_menu(|ui| {
            if ui.button(tl!("Refresh")).clicked() {
                cmd.refresh = true;
                ui.close();
            }
            if connected && ui.button(tl!("New folder")).clicked() {
                cmd.new_folder = true;
                ui.close();
            }
            if connected && ui.button(tl!("Upload file")).clicked() {
                cmd.upload = true;
                ui.close();
            }
        });

        cmd
    }

    fn local_table(&mut self, ui: &mut Ui) -> LocalCmd {
        let rows: Vec<usize> = (0..self.local.len())
            .filter(|i| self.matches_filter(&self.local[*i].name))
            .collect();
        let mut cmd = LocalCmd::default();
        let parent = self.local_path.parent().map(PathBuf::from);

        let muted = theme::muted(ui);
        let head = |ui: &mut Ui, text: &str| {
            ui.label(RichText::new(text).size(11.5).strong().color(muted));
        };
        let (columns, show_time) = fit_columns(ui.available_width());
        // Bounded the same way as the remote pane: an unconstrained table grows
        // to one row per entry and runs off the dock with no scrollbar.
        let body_room = (self.dock_height * 0.52).max(120.0);
        let held = ui.input(|i| i.modifiers);
        let mut table = TableBuilder::new(ui)
            .striped(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .auto_shrink([false, false])
            .min_scrolled_height(body_room)
            .max_scroll_height(body_room);
        for column in columns {
            table = table.column(column);
        }
        table
            .header(24.0, |mut row| {
                row.col(|ui| {
                    head(ui, t!("Name"));
                });
                row.col(|ui| {
                    head(ui, t!("Size"));
                });
                if show_time {
                    row.col(|ui| {
                        head(ui, t!("Modified"));
                    });
                }
            })
            .body(|mut body| {
                if let Some(dir) = &parent {
                    body.row(23.0, |mut row| {
                        if parent_row(&mut row, "local-parent", show_time, muted) {
                            cmd.open = Some(dir.clone());
                        }
                    });
                }
                // Only the rows on screen are built; see the remote table.
                body.rows(23.0, rows.len(), |mut row| {
                    let index = rows[row.index()];
                    {
                        let entry = self.local[index].clone();
                        let selected = self.selected_local.contains(&index);
                        let glyph = if entry.is_dir {
                            "\u{1f4c1}"
                        } else {
                            "\u{1f4c4}"
                        };
                        row.set_selected(selected);
                        let mut cells = Vec::new();
                        row.col(|ui| {
                            cells.push(cell(ui, "local-name", index, |ui| {
                                ui.add(
                                    egui::Label::new(format!("{glyph} {}", entry.name))
                                        .truncate()
                                        .selectable(false),
                                );
                            }));
                        });
                        row.col(|ui| {
                            cells.push(cell(ui, "local-size", index, |ui| {
                                let text = if entry.is_dir {
                                    "--".to_string()
                                } else {
                                    human_size(entry.size)
                                };
                                ui.label(RichText::new(text).size(11.5).color(muted));
                            }));
                        });
                        if show_time {
                            row.col(|ui| {
                                cells.push(cell(ui, "local-time", index, |ui| {
                                    ui.label(
                                        RichText::new(human_time(entry.mtime))
                                            .size(11.5)
                                            .color(muted),
                                    );
                                }));
                            });
                        }
                        for response in cells {
                            let response = response.on_hover_cursor(CursorIcon::PointingHand);
                            if response.clicked() {
                                let kind = click_kind(held, index);
                                apply_click(
                                    &mut self.selected_local,
                                    &mut self.anchor_local,
                                    kind,
                                    &rows,
                                );
                            }
                            if response.double_clicked() && entry.is_dir {
                                cmd.open = Some(entry.path.clone());
                            }
                            response.context_menu(|ui| {
                                if !self.selected_local.contains(&index) {
                                    self.selected_local.clear();
                                    self.selected_local.insert(index);
                                    self.anchor_local = Some(index);
                                }
                                let count = self.selected_local.len();
                                let upload = if count > 1 {
                                    t!("Upload {0} items", count)
                                } else {
                                    t!("Upload").to_string()
                                };
                                if ui.button(upload).clicked() {
                                    cmd.upload = true;
                                    ui.close();
                                }
                                if ui.button(tl!("Rename")).clicked() {
                                    cmd.rename = true;
                                    ui.close();
                                }
                                let delete = if count > 1 {
                                    t!("Delete {0} items", count)
                                } else {
                                    t!("Delete").to_string()
                                };
                                if ui.button(delete).clicked() {
                                    cmd.remove = true;
                                    ui.close();
                                }
                                if ui.button(tl!("Properties")).clicked() {
                                    cmd.properties = Some(entry.clone());
                                    ui.close();
                                }
                            });
                        }
                    }
                });
            });

        // The space under the list is the folder's own.
        let blank = ui.available_rect_before_wrap();
        let blank = ui.interact(blank, ui.id().with("local-blank"), Sense::click());
        blank.context_menu(|ui| {
            if ui.button(tl!("Refresh")).clicked() {
                cmd.refresh = true;
                ui.close();
            }
            if ui.button(tl!("New folder")).clicked() {
                cmd.new_folder = true;
                ui.close();
            }
        });

        cmd
    }

    /// The "are you sure" window behind every delete button.
    ///
    /// Deleting is the one thing in this pane nobody can undo, and a stray
    /// click on the trash icon used to do it to a whole folder. The window
    /// names what is about to go and says how far the damage reaches; with
    /// several rows picked it counts them rather than listing all of them.
    fn confirm_delete_ui(&mut self, ui: &mut Ui, conn: Option<&Connection>) {
        let Some(doomed) = self.pending_delete.clone() else {
            return;
        };
        // What the window says. One row gets its own name and path; several get
        // a count and the folder they sit in, because a list of twelve names is
        // a wall of text nobody reads before pressing Delete.
        let (title, detail, holds_folder, count) = match &doomed {
            PendingDelete::Remote(entries) => match entries.as_slice() {
                [] => return,
                [only] => (
                    only.name.clone(),
                    only.path.clone(),
                    only.is_dir(),
                    1,
                ),
                [first, ..] => (
                    t!("Delete {0} items?", entries.len()).to_string(),
                    crate::util::remote_parent(&first.path),
                    entries.iter().any(|entry| entry.is_dir()),
                    entries.len(),
                ),
            },
            PendingDelete::Local(entries) => match entries.as_slice() {
                [] => return,
                [only] => (
                    only.name.clone(),
                    only.path.to_string_lossy().into_owned(),
                    only.is_dir,
                    1,
                ),
                [first, ..] => (
                    t!("Delete {0} items?", entries.len()).to_string(),
                    first
                        .path
                        .parent()
                        .map(|parent| parent.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    entries.iter().any(|entry| entry.is_dir),
                    entries.len(),
                ),
            },
        };
        let warning = if count > 1 {
            t!("Everything selected will be deleted. This cannot be undone.")
        } else if holds_folder {
            t!("The folder and everything inside it will be deleted. This cannot be undone.")
        } else {
            t!("The file will be deleted. This cannot be undone.")
        };
        let (_, _, bad, _) = theme::tones(ui);
        let mut decision: Option<bool> = None;
        let mut open = true;
        let window_layer = egui::Window::new(tl!("Delete this item?"))
            .id(egui::Id::new("browser-delete"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_pos(crate::ui::center_pos(ui.ctx()))
            .title_frame(theme::title_frame(ui))
            .show(ui.ctx(), |ui| {
                ui.set_width(340.0);
                ui.label(RichText::new(title.as_str()).size(12.5).strong());
                ui.label(
                    RichText::new(detail.as_str())
                        .size(11.0)
                        .monospace()
                        .color(theme::muted(ui)),
                );
                ui.add_space(6.0);
                ui.label(RichText::new(warning).size(11.5).color(bad));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::danger(ui, t!("Delete")).clicked() {
                        decision = Some(true);
                    }
                    if ui.button(tl!("Cancel")).clicked() {
                        decision = Some(false);
                    }
                });
            });
        // Only when this window is on top: a bare read of the frame's
        // events let an Escape typed into the terminal dismiss it.
        if window_layer
            .as_ref()
            .is_some_and(|r| theme::escape_closes(ui, r.response.layer_id))
        {
            decision = Some(false);
        }

        if let Some(yes) = decision {
            self.pending_delete = None;
            if yes {
                self.delete(conn, &doomed);
            }
        } else if !open {
            self.pending_delete = None;
        }
    }

    /// Carry out a confirmed delete. The remote side answers on a later frame.
    fn delete(&mut self, conn: Option<&Connection>, doomed: &PendingDelete) {
        match doomed {
            PendingDelete::Local(entries) => {
                // `remove_dir_all` walks the tree synchronously. On the UI
                // thread that froze the window for as long as the delete took,
                // which for a big folder is seconds - long enough to look like
                // a hang. The walk happens on a worker and the pane re-reads
                // itself when it is done.
                let entries = entries.clone();
                let path = self.local_path.clone();
                let tx = self.tx.clone();
                let spawned = std::thread::Builder::new()
                    .name("myterm-local-delete".into())
                    .spawn(move || {
                        for entry in &entries {
                            remove_local(&entry.path);
                        }
                        let _ = tx.send(Loaded::Local {
                            path: path.clone(),
                            entries: read_dir(&path),
                        });
                    });
                if let Err(err) = spawned {
                    log::warn!("could not start the delete: {err}");
                }
                self.selected_local.clear();
                self.anchor_local = None;
            }
            PendingDelete::Remote(entries) => {
                let Some(conn) = conn else {
                    return;
                };
                let conn = conn.clone();
                let entries = entries.clone();
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let Ok(sftp) = conn.sftp().await else {
                        log::warn!("delete failed: no sftp session");
                        return;
                    };
                    // One at a time: a folder can contain another picked row,
                    // and removing them concurrently would race the two.
                    let mut any = false;
                    for entry in &entries {
                        match sftp::remove_all(&sftp, entry).await {
                            Ok(()) => any = true,
                            Err(err) => log::warn!("delete {}: {err}", entry.path),
                        }
                    }
                    if any {
                        let _ = tx.send(Loaded::Changed);
                    }
                });
                self.selected.clear();
                self.anchor = None;
            }
        }
    }

    fn prompt_dialog(&mut self, ui: &mut Ui, conn: Option<&Connection>) {
        let Some((prompt, mut buffer)) = self.prompt.clone() else {
            return;
        };
        let title = match &prompt {
            Prompt::NewFolder { .. } => t!("New folder"),
            Prompt::Rename { .. } => t!("Rename"),
        };
        let mut ok = false;
        let mut cancel = false;
        let mut open = true;
        let window_layer = egui::Window::new(title)
            .id(egui::Id::new("browser-prompt"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_pos(crate::ui::center_pos(ui.ctx()))
            .title_frame(theme::title_frame(ui))
            .show(ui.ctx(), |ui| {
                ui.set_width(300.0);
                ui.horizontal(|ui| {
                    ui.label(t!("Name:"));
                    let field =
                        ui.add_sized([220.0, theme::field_height(ui)], theme::field(&mut buffer));
                    if !field.has_focus() {
                        field.request_focus();
                    }
                    // Scoped to this field, like every other prompt: a bare
                    // read took an Enter meant for whatever was drawn on top.
                    if field.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        ok = true;
                    }
                });
                ui.horizontal(|ui| {
                    if theme::primary(ui, t!("OK")).clicked() {
                        ok = true;
                    }
                    if ui.button(tl!("Cancel")).clicked() {
                        cancel = true;
                    }
                });
            });

        if window_layer
            .as_ref()
            .is_some_and(|r| theme::escape_closes(ui, r.response.layer_id))
        {
            cancel = true;
        }

        if cancel || !open {
            self.prompt = None;
            return;
        }
        if !ok {
            self.prompt = Some((prompt, buffer));
            return;
        }

        let name = buffer.trim().to_string();
        self.prompt = None;
        if name.is_empty() {
            return;
        }
        match prompt {
            Prompt::NewFolder { local } => {
                if local {
                    if let Err(err) = std::fs::create_dir(self.local_path.join(&name)) {
                        self.error = Some(t!("create folder failed: {0}", err.to_string()));
                    }
                    self.refresh_local();
                } else if let Some(conn) = conn {
                    let base = self.path.clone();
                    let conn = conn.clone();
                    let tx = self.tx.clone();
                    tokio::spawn(async move {
                        match conn.sftp().await {
                            Ok(sftp) => {
                                let target = remote_join(&base, &name);
                                match sftp::mkdir(&sftp, &target).await {
                                    Ok(()) => {
                                        let _ = tx.send(Loaded::Changed);
                                    }
                                    Err(err) => log::warn!("mkdir {target}: {err}"),
                                }
                            }
                            Err(err) => log::warn!("mkdir failed: {err}"),
                        }
                    });
                }
            }
            Prompt::Rename { path, local } => {
                if local {
                    let from = PathBuf::from(&path);
                    if let Some(parent) = from.parent() {
                        let _ = std::fs::rename(&from, parent.join(&name));
                        self.refresh_local();
                    }
                } else if let Some(conn) = conn {
                    let target = remote_join(&crate::util::remote_parent(&path), &name);
                    let conn = conn.clone();
                    let tx = self.tx.clone();
                    tokio::spawn(async move {
                        match conn.sftp().await {
                            Ok(sftp) => match sftp::rename(&sftp, &path, &target).await {
                                Ok(()) => {
                                    let _ = tx.send(Loaded::Changed);
                                }
                                Err(err) => log::warn!("rename {path}: {err}"),
                            },
                            Err(err) => log::warn!("rename failed: {err}"),
                        }
                    });
                }
            }
        }
    }
}

#[derive(Default)]
struct RemoteCmd {
    navigate: Option<String>,
    download_entry: Option<Entry>,
    /// Download, but ask where first.
    save_as: Option<Entry>,
    properties: Option<Entry>,
    download: bool,
    remove: bool,
    rename: bool,
    refresh: bool,
    new_folder: bool,
    /// The blank-area "Upload file": go and ask for local files.
    upload: bool,
}

#[derive(Default)]
struct LocalCmd {
    open: Option<PathBuf>,
    properties: Option<LocalEntry>,
    upload: bool,
    rename: bool,
    remove: bool,
    refresh: bool,
    new_folder: bool,
}

/// A table cell that answers to the pointer across its whole width, so the
/// blank part of a row belongs to the row instead of to the folder behind it.
fn cell(ui: &mut Ui, tag: &str, index: usize, draw: impl FnOnce(&mut Ui)) -> egui::Response {
    let rect = ui.available_rect_before_wrap();
    let response = ui.interact(rect, ui.id().with(("cell", tag, index)), Sense::click());
    draw(ui);
    response
}

/// What a click on a row means, given the modifiers and the current selection.
///
/// Split out from the table so the gesture can be tested without a pointer:
/// the rules are the ones every desktop file manager uses, and getting them
/// subtly wrong (a Ctrl+click that clears everything else, a Shift+click that
/// starts from the wrong end) is the kind of thing a screenshot cannot show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Click {
    /// Replace the selection with this row.
    Replace(usize),
    /// Add or remove this row, leaving the rest alone.
    Toggle(usize),
    /// Take everything between the anchor and this row.
    Extend(usize),
}

/// The rows a `Click` selects, and where the anchor ends up.
///
/// `rows` is the visible order (the filter can hide entries), so a Shift+click
/// covers what the user sees rather than what happens to sit between two
/// indices in the unfiltered list.
fn apply_click(
    selected: &mut HashSet<usize>,
    anchor: &mut Option<usize>,
    click: Click,
    rows: &[usize],
) {
    match click {
        Click::Replace(index) => {
            selected.clear();
            selected.insert(index);
            *anchor = Some(index);
        }
        Click::Toggle(index) => {
            if !selected.remove(&index) {
                selected.insert(index);
            }
            // Ctrl+click moves the anchor, so a Shift+click after it extends
            // from the row the user last touched - the same rule Explorer and
            // Nautilus follow.
            *anchor = Some(index);
        }
        Click::Extend(index) => {
            let start = anchor
                .and_then(|anchor| rows.iter().position(|row| *row == anchor))
                .unwrap_or(0);
            let end = rows.iter().position(|row| *row == index).unwrap_or(start);
            let (from, to) = if start <= end { (start, end) } else { (end, start) };
            selected.clear();
            selected.extend(rows[from..=to].iter().copied());
        }
    }
}

/// Which rows a Ctrl/Shift/plain click covers, from the frame's modifiers.
fn click_kind(modifiers: egui::Modifiers, index: usize) -> Click {
    // Ctrl on this desktop, Command on a Mac: egui folds both into `command`
    // on the platforms that have it, and `ctrl` stays meaningful elsewhere.
    if modifiers.command || modifiers.ctrl {
        Click::Toggle(index)
    } else if modifiers.shift {
        Click::Extend(index)
    } else {
        Click::Replace(index)
    }
}

/// The `..` row at the head of a listing: the folder one level up, in the same
/// column as the files. Every other file browser offers it, and here it saves
/// hunting for the up arrow on the toolbar above the path box.
///
/// It reports the request instead of navigating, so the caller keeps the
/// history of its own pane.
fn parent_row(row: &mut TableRow<'_, '_>, tag: &str, show_time: bool, muted: Color32) -> bool {
    let mut up = false;
    let mut hovered = false;
    // Every column of the row answers to the pointer, so a click anywhere on
    // the line means the same thing - not only the one under the folder glyph.
    // The id has to differ per column.
    //
    // All three shared `ui.id().with(tag)`, and egui keys `WidgetRects` by id:
    // the second registration replaced the first's rect with its own and
    // merged the sense, so only the *last* column ever answered - a click on
    // the folder glyph, the obvious target, did nothing. The column index is
    // in the id now.
    let mut column = 0usize;
    let mut grab = |ui: &mut Ui, text: &str, tip: bool| {
        let rect = ui.available_rect_before_wrap();
        let response = ui.interact(rect, ui.id().with((tag, column)), Sense::click());
        column += 1;
        if !text.is_empty() {
            ui.label(RichText::new(text).size(11.5).color(muted));
        }
        let response = if tip {
            response
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(t!("Parent folder"))
        } else {
            response
        };
        hovered |= response.hovered();
        up |= response.clicked();
    };
    row.col(|ui| grab(ui, "\u{1f4c1} \u{2026}", true));
    row.col(|ui| grab(ui, "--", false));
    if show_time {
        row.col(|ui| grab(ui, "", false));
    }
    row.set_hovered(hovered);
    up
}

/// The row a remote menu was opened on, as the properties window's first draft.
fn remote_info(entry: &Entry) -> Info {
    Info {
        name: entry.name.clone(),
        path: entry.path.clone(),
        local: false,
        kind: entry.kind,
        size: entry.size,
        modified: entry.mtime,
        mode: entry.mode,
        ..Default::default()
    }
}

/// The same for a local row.
fn local_info(entry: &LocalEntry) -> Info {
    Info {
        name: entry.name.clone(),
        path: entry.path.to_string_lossy().into_owned(),
        local: true,
        kind: if entry.is_dir {
            Kind::Directory
        } else {
            Kind::File
        },
        size: entry.size,
        modified: entry.mtime,
        ..Default::default()
    }
}

/// What the narrow dock's button row asked for.
#[derive(Default)]
struct PaneBar {
    download: bool,
    upload: bool,
    remove: bool,
    rename: bool,
    refresh: bool,
}

/// What one navigation row asked its pane to do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowAction {
    None,
    Back(isize),
    Up,
    Go,
}

/// Columns sized to the room the table actually has.
///
/// `egui_extras` never shrinks an `initial` column, so a fixed three-column
/// listing asked for more width than the dock had - and a resizable panel
/// grows to whatever its content asks for, every frame. The name column takes
/// what is left and truncates; the timestamp only appears once it fits.
fn fit_columns(width: f32) -> (Vec<Column>, bool) {
    let show_time = width >= 290.0;
    let mut columns = vec![
        Column::remainder().at_least(80.0).clip(true),
        Column::initial(70.0).clip(true),
    ];
    if show_time {
        columns.push(Column::initial(108.0).clip(true));
    }
    (columns, show_time)
}

/// Back / Forward / Up, an editable path, a clear button and Go.
///
/// The row never navigates on its own: it reports the request so the caller
/// keeps ownership of the pane state.
fn path_row(
    ui: &mut Ui,
    hint: &'static str,
    buffer: &mut String,
    focused: &mut bool,
    can_back: bool,
    can_forward: bool,
) -> RowAction {
    let mut action = RowAction::None;
    ui.horizontal(|ui| {
        let back = ui
            .add_enabled(can_back, egui::Button::new(t!("\u{2190}")).small())
            .on_hover_text(t!("Back to the previous folder"));
        if back.clicked() {
            action = RowAction::Back(-1);
        }
        let forward = ui
            .add_enabled(can_forward, egui::Button::new(t!("\u{2192}")).small())
            .on_hover_text(t!("Forward to the next folder"));
        if forward.clicked() {
            action = RowAction::Back(1);
        }
        if theme::ghost(ui, t!("\u{2191}"))
            .on_hover_text(t!("Parent folder"))
            .clicked()
        {
            action = RowAction::Up;
        }
        let width = (ui.available_width() - 84.0).max(70.0);
        let response = ui.add_sized(
            [width, 24.0],
            egui::TextEdit::singleline(buffer)
                .hint_text(tr(hint))
                .vertical_align(egui::Align::Center)
                .cursor_at_end(true),
        );
        *focused = response.has_focus();
        if theme::ghost(ui, t!("\u{2715}"))
            .on_hover_text(t!("Clear the path"))
            .clicked()
        {
            buffer.clear();
            response.request_focus();
        }
        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
        // An arrow, like the back and up buttons beside it. The word "Go" was
        // the only text in a row of glyphs.
        if (response.lost_focus() && enter)
            || theme::ghost(ui, "\u{2192}")
                .on_hover_text(t!("Go to this path"))
                .clicked()
        {
            action = RowAction::Go;
        }
    });
    action
}
/// Where downloads land: the user's Downloads folder when there is one.
fn download_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn remove_local(path: &Path) {
    let result = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    if let Err(err) = result {
        log::warn!("delete {}: {err}", path.display());
    }
}

fn open_in_explorer(path: &Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

fn read_dir(path: &Path) -> Vec<LocalEntry> {
    let mut out = Vec::new();
    let Ok(read) = std::fs::read_dir(path) else {
        return out;
    };
    for item in read.flatten() {
        let meta = item.metadata().ok();
        out.push(LocalEntry {
            name: item.file_name().to_string_lossy().into_owned(),
            path: item.path(),
            is_dir: meta.as_ref().is_some_and(|m| m.is_dir()),
            size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
            mtime: meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        });
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{CentralPanel, Context, Layout, RawInput, Shape};

    /// The folders to list, spelled so no other label in the pane contains them.
    const NAMES: [&str; 4] = ["zulu", "kilo", "lima", "mike"];

    fn folder(name: &str) -> Entry {
        Entry {
            name: name.into(),
            path: format!("/{name}"),
            kind: Kind::Directory,
            size: 4_096,
            mtime: 1_700_000_000,
            mode: 0o040_755,
        }
    }

    /// A room the browser has all to itself, wide enough for both panes.
    fn room() -> Rect {
        Rect::from_min_size(Pos2::new(540.0, 40.0), Vec2::new(880.0, 700.0))
    }

    /// What a browser listing `NAMES` painted on its last frame, plus the two
    /// colours a row can sit on: the selection bar and the alternating stripe.
    fn painted(selected: Option<usize>) -> (Vec<Shape>, Color32, Color32) {
        let ctx = Context::default();
        // Read off the pane itself, so the test follows whatever style egui picked.
        let mut colours = (Color32::PLACEHOLDER, Color32::PLACEHOLDER);
        let queue = Queue::new();
        let mut browser = Browser::new();
        browser.entries = NAMES.iter().map(|name| folder(name)).collect();
        browser.selected = selected.into_iter().collect();
        // Both panes are fed by hand: no folder is read, no request leaves.
        browser.booted = true;
        browser.local_booted = true;

        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        };
        let mut shapes = Vec::new();
        for frame in 0..6 {
            raw.time = Some(frame as f64 / 60.0);
            let mut output = ctx.run_ui(raw.clone(), |root| {
                CentralPanel::default().show(root, |ui| {
                    colours = (
                        ui.style().visuals.selection.bg_fill,
                        ui.style().visuals.faint_bg_color,
                    );
                    fill_rect(ui, room(), Layout::top_down(egui::Align::Min), |ui| {
                        browser.ui(ui, None, &queue);
                    });
                });
            });
            shapes = output
                .shapes
                .into_iter()
                .map(|clipped| clipped.shape)
                .collect();
            // There is no renderer here, so drain the font atlas by hand.
            output.textures_delta.clear();
            raw.events.clear();
        }
        (shapes, colours.0, colours.1)
    }

    /// Reading a local folder does not happen on the calling thread.
    ///
    /// `read_dir` plus a `metadata` per entry is synchronous filesystem work,
    /// and a big folder on a slow disk blocked the UI thread long enough to look
    /// like a freeze. The read goes to a worker and the answer arrives through
    /// the channel `poll` already drains; this checks that it really does
    /// arrive, and that a listing for a folder the user has left is not applied
    /// to the one they are looking at.
    #[test]
    fn a_local_listing_arrives_off_thread_and_is_applied() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["alpha.txt", "beta.txt", "gamma.txt"] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }

        let mut browser = Browser::new();
        browser.local_path = dir.path().to_path_buf();
        browser.refresh_local();

        // The call returned without the listing: nothing is on screen yet.
        assert!(
            browser.local.is_empty(),
            "the folder was read on the UI thread: {:?}",
            browser.local.len()
        );

        // The worker's answer lands on a later frame.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while browser.local.len() < 3 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            browser.poll();
        }
        assert_eq!(browser.local.len(), 3, "the listing never arrived");

        // An answer for a folder the user has since left is dropped.
        let mut other = Browser::new();
        other.local_path = std::env::temp_dir();
        let stale = dir.path().to_path_buf();
        let entries = read_dir(&stale);
        assert!(!entries.is_empty());
        let tx = other.tx.clone();
        let _ = tx.send(Loaded::Local {
            path: stale,
            entries,
        });
        other.poll();
        assert!(
            other.local.is_empty(),
            "a listing for another folder was applied to this one"
        );
    }

    /// A folder far larger than the pane must still show its first rows.
    ///
    /// The table renders through `body.rows`, which lays out only the rows on
    /// screen. That is a large speedup on a big folder and a silent way to show
    /// nothing at all if the index mapping is wrong, so this checks the first
    /// rows really do reach the painter when there are hundreds of entries.
    #[test]
    fn a_huge_folder_still_draws_its_first_rows() {
        let ctx = Context::default();
        let queue = Queue::new();
        let mut browser = Browser::new();
        browser.entries = (0..600)
            .map(|index| folder(&format!("entry{index:03}")))
            .collect();
        browser.booted = true;
        browser.local_booted = true;

        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        };
        let mut shapes = Vec::new();
        for frame in 0..6 {
            raw.time = Some(frame as f64 / 60.0);
            let mut output = ctx.run_ui(raw.clone(), |root| {
                CentralPanel::default().show(root, |ui| {
                    fill_rect(ui, room(), Layout::top_down(egui::Align::Min), |ui| {
                        browser.ui(ui, None, &queue);
                    });
                });
            });
            shapes = output
                .shapes
                .into_iter()
                .map(|clipped| clipped.shape)
                .collect();
            output.textures_delta.clear();
            raw.events.clear();
        }

        // The rows nearest the top of the list are the ones a fresh pane shows.
        for name in ["entry000", "entry001", "entry002"] {
            assert!(
                !ink(&shapes, name).is_negative(),
                "{name} was not drawn in a 600 entry folder"
            );
        }
    }

    /// Bands of one colour, merged per row: the cells of a row share its height.
    fn bands(shapes: &[Shape], fill: Color32) -> Vec<Rect> {
        let mut rows: Vec<Rect> = Vec::new();
        for shape in shapes {
            let Shape::Rect(painted) = shape else {
                continue;
            };
            let rect = painted.rect;
            if painted.fill != fill || rect.width() < 40.0 {
                continue;
            }
            // A row is 23 pt tall plus the spacing around it. Anything else in
            // this colour is a button, a box or a separator, not a row.
            if !(16.0..=40.0).contains(&rect.height()) {
                continue;
            }
            match rows
                .iter_mut()
                .find(|row| row.min.y < rect.max.y && row.max.y > rect.min.y)
            {
                Some(row) => *row = row.union(rect),
                None => rows.push(rect),
            }
        }
        rows
    }

    /// Where the ink of one row landed.
    fn ink(shapes: &[Shape], name: &str) -> Rect {
        shapes
            .iter()
            .filter_map(|shape| {
                let Shape::Text(text) = shape else {
                    return None;
                };
                if !text.galley.job.text.contains(name) {
                    return None;
                }
                Some(Rect::from_min_size(
                    text.pos + text.galley.rect.min.to_vec2(),
                    text.galley.rect.size(),
                ))
            })
            .fold(Rect::NOTHING, |seen, rect| seen.union(rect))
    }

    /// Ctrl+click adds and removes rows, a plain click replaces the lot, and a
    /// Shift+click takes the run between the anchor and the row clicked.
    ///
    /// This is the whole point of the change: before it a click could only ever
    /// pick one row, so uploading or downloading several files at once was
    /// impossible.
    #[test]
    fn ctrl_and_shift_clicks_build_a_selection() {
        let rows: Vec<usize> = (0..6).collect();
        let mut selected = HashSet::new();
        let mut anchor = None;

        // A plain click replaces whatever was there.
        apply_click(&mut selected, &mut anchor, Click::Replace(2), &rows);
        assert_eq!(selected, HashSet::from([2]));

        // Ctrl+click adds a second row without dropping the first.
        apply_click(&mut selected, &mut anchor, Click::Toggle(4), &rows);
        assert_eq!(selected, HashSet::from([2, 4]), "both rows are picked");
        assert_eq!(anchor, Some(4), "the anchor follows the last click");

        // Ctrl+clicking a picked row takes it back out. The anchor follows the
        // click even here, which is what Explorer does: the next Shift+click
        // measures from the row the user just touched.
        apply_click(&mut selected, &mut anchor, Click::Toggle(2), &rows);
        assert_eq!(selected, HashSet::from([4]), "the second click removed it");
        assert_eq!(anchor, Some(2));

        // Shift+click covers everything from the anchor to the row clicked,
        // in either direction.
        apply_click(&mut selected, &mut anchor, Click::Extend(5), &rows);
        assert_eq!(selected, HashSet::from([2, 3, 4, 5]));
        apply_click(&mut selected, &mut anchor, Click::Extend(1), &rows);
        assert_eq!(
            selected,
            HashSet::from([1, 2]),
            "extending backwards replaces the run rather than adding to it"
        );

        // A plain click after all that starts over.
        apply_click(&mut selected, &mut anchor, Click::Replace(0), &rows);
        assert_eq!(selected, HashSet::from([0]));

        // With the filter on, Shift covers what is *visible*: a run of rows
        // 0, 3 and 5 must not quietly take 1, 2 and 4 with it.
        let visible = vec![0usize, 3, 5];
        let mut filtered = HashSet::new();
        let mut anchor = None;
        apply_click(&mut filtered, &mut anchor, Click::Replace(0), &visible);
        apply_click(&mut filtered, &mut anchor, Click::Extend(5), &visible);
        assert_eq!(filtered, HashSet::from([0, 3, 5]));
    }

    /// The modifiers map onto those three gestures the way a desktop does.
    #[test]
    fn the_modifiers_choose_the_gesture() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        assert_eq!(click_kind(egui::Modifiers::NONE, 3), Click::Replace(3));
        assert_eq!(click_kind(ctrl, 3), Click::Toggle(3));
        assert_eq!(click_kind(shift, 3), Click::Extend(3));
        // Ctrl+Shift is still "add this one": that is what every file manager
        // does, and a gesture that meant nothing would feel broken.
        let both = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(click_kind(both, 3), Click::Toggle(3));
    }

    /// A picked set becomes an ordered list of entries, so a batch download
    /// queues its files in the order the pane shows them.
    #[test]
    fn a_picked_set_lists_its_rows_in_order() {
        let mut browser = Browser::new();
        browser.entries = NAMES.iter().map(|name| folder(name)).collect();
        browser.selected = HashSet::from([3, 0, 2]);
        let picked = browser.selected_remote_entries();
        let names: Vec<&str> = picked.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec![NAMES[0], NAMES[2], NAMES[3]]);
        assert_eq!(
            browser.anchor_remote_entry().map(|entry| entry.name),
            Some(NAMES[0].to_string()),
            "with no anchor the first picked row is the one a rename describes"
        );
    }

    /// Picking several rows and pressing Delete offers to remove all of them,
    /// and the window says how many rather than naming one.
    ///
    /// Before multi-select the button could only ever delete the single row
    /// that was selected, so "empty this folder" meant confirming one file at
    /// a time.
    #[test]
    fn a_multi_row_delete_carries_every_picked_row() {
        let mut browser = Browser::new();
        browser.entries = NAMES.iter().map(|name| folder(name)).collect();
        browser.selected = HashSet::from([1, 3]);
        // What the trash button in the pane bar asks for.
        let doomed = browser.selected_remote_entries();
        assert_eq!(doomed.len(), 2, "both picked rows are in the batch");
        assert_eq!(doomed[0].name, NAMES[1]);
        assert_eq!(doomed[1].name, NAMES[3]);
    }

    /// An empty selection leaves the delete button with nothing to do.
    #[test]
    fn no_selection_means_nothing_to_delete() {
        let mut browser = Browser::new();
        browser.entries = NAMES.iter().map(|name| folder(name)).collect();
        assert!(browser.selected_remote_entries().is_empty());
        assert!(browser.anchor_remote_entry().is_none());
        assert!(browser.selected_local_entries().is_empty());
    }

    #[test]
    fn a_selected_row_sits_in_the_middle_of_its_bar() {        let (shapes, bar, _) = painted(Some(2));
        let bars = bands(&shapes, bar);
        assert_eq!(
            bars.len(),
            1,
            "one row was selected, so exactly one bar should have been painted: {bars:?}"
        );
        let text = ink(&shapes, NAMES[2]);
        assert!(!text.is_negative(), "{} was never drawn", NAMES[2]);
        let drift = bars[0].center().y - text.center().y;
        assert!(
            drift.abs() <= 1.0,
            "the label of the selected row slipped {drift:+.1} px out of the bar behind it: \
             bar {:?}, text {:?}",
            bars[0],
            text
        );
    }

    #[test]
    fn every_row_sits_in_the_middle_of_the_band_it_is_on() {
        let (shapes, _, stripe) = painted(None);
        let striped = bands(&shapes, stripe);
        let mut measured = 0;
        for name in NAMES {
            let text = ink(&shapes, name);
            assert!(!text.is_negative(), "{name} was never drawn");
            let Some(band) = striped.iter().find(|band| band.contains(text.center())) else {
                continue;
            };
            let drift = band.center().y - text.center().y;
            assert!(
                drift.abs() <= 1.0,
                "{name} slipped {drift:+.1} px out of the stripe behind it: stripe {band:?}, text {text:?}"
            );
            measured += 1;
        }
        assert!(
            measured >= 2,
            "too few striped rows to measure against: {striped:?}"
        );
    }

    /// Walking folders for an hour must not grow the trail without bound, and
    /// dropping the oldest entries must not leave the Back/Forward position
    /// pointing past the end.
    #[test]
    fn the_local_history_stops_growing_and_keeps_its_position_in_range() {
        let mut browser = Browser::new();
        let base = std::path::PathBuf::from("/tmp/myterm-history-test");
        browser.local_path = base.clone();
        for step in 0..(HISTORY_CAP * 2) {
            browser.open_local(base.join(format!("folder{step}")));
        }
        assert_eq!(browser.local_history.len(), HISTORY_CAP, "the trail grew");
        assert!(
            browser.local_history_pos < browser.local_history.len(),
            "the position {} is past the end of {} entries",
            browser.local_history_pos,
            browser.local_history.len()
        );
        assert_eq!(
            browser.local_history_pos,
            browser.local_history.len() - 1,
            "the newest folder must be where we are standing"
        );

        // One step back still lands on a real entry rather than doing nothing.
        let current = browser.local_path.clone();
        browser.step_local(-1);
        assert_ne!(browser.local_path, current, "Back moved nowhere");
    }
}
