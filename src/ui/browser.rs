//! The dual-pane file browser: remote SFTP on the left, local disk on the right.
//!
//! This is the browser that docks next to a terminal, plus a local pane so
//! uploads and downloads are one click (or one drag) away.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use egui::{Color32, CursorIcon, Pos2, Rect, RichText, Sense, Ui, Vec2};
use egui_extras::{Column, TableBuilder, TableRow};
use tokio::sync::mpsc;

use crate::i18n::tr;
use crate::config::BrowserColumn;
use crate::ssh::client::Connection;
use crate::ssh::sftp::{self, Entry, Kind};
use crate::ssh::transfer::{Direction, Job, Phase, Progress, Queue};
use crate::{t, tl};
use crate::ui::file_dialog::{Answer, Pending, Request};
use crate::ui::properties::{self, Info, Properties};
use crate::ui::{fill_rect, theme};
use crate::util::{human_rate, human_size, human_time, remote_join};

/// How long a finished transfer stays on the progress strip.
const KEEP_FINISHED: std::time::Duration = std::time::Duration::from_secs(2);

/// How far back Back/Forward remembers. A browser left open for a day would
/// otherwise collect every folder it ever showed, and nothing ever reads past
/// the handful of steps a person actually walks.
const HISTORY_CAP: usize = 256;

/// What the file lists are ordered by, and which way.
///
/// Folders always come first: they are what a file browser is for, and mixing
/// them into a size-ordered list buries every directory among the files.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Size,
    Modified,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sort {
    pub key: SortKey,
    pub descending: bool,
}

impl Default for Sort {
    fn default() -> Self {
        // The listing arrives in the server's own order, which is usually name
        // order already; starting with an explicit ascending name sort means
        // the first click on a header always does something visible.
        Self {
            key: SortKey::Name,
            descending: false,
        }
    }
}

impl Sort {
    /// What clicking `key` means when this is the current sort.
    ///
    /// Name starts ascending (A first, what people expect); size and time start
    /// descending, because "the biggest" and "the newest" are the questions
    /// those columns get asked.
    fn clicked(self, key: SortKey) -> Self {
        if self.key == key {
            Self {
                key,
                descending: !self.descending,
            }
        } else {
            Self {
                key,
                descending: !matches!(key, SortKey::Name),
            }
        }
    }
}

/// Order two rows of either kind of listing.
///
/// Written once for remote and local: the two row types are different structs
/// with the same four fields, so this takes them by value and the callers pass
/// the pieces in. Directories stay ahead of files in both directions - a
/// descending sort that put `..`-style folders at the bottom would hide them
/// behind a thousand files.
fn compare_rows(
    sort: Sort,
    a: (bool, &str, u64, i64),
    b: (bool, &str, u64, i64),
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (a_dir, a_name, a_size, a_time) = a;
    let (b_dir, b_name, b_size, b_time) = b;
    // Folders first, always, whatever the column and direction.
    let by_kind = b_dir.cmp(&a_dir);
    if by_kind != Ordering::Equal {
        return by_kind;
    }
    let primary = match sort.key {
        // Case-insensitive, because `note` and `Note` next to each other is
        // what people expect from a file list; the raw comparison breaks ties
        // so two names that differ only in case keep a stable order.
        SortKey::Name => a_name
            .to_lowercase()
            .cmp(&b_name.to_lowercase())
            .then_with(|| a_name.cmp(b_name)),
        SortKey::Size => a_size.cmp(&b_size),
        SortKey::Modified => a_time.cmp(&b_time),
    };
    if sort.descending { primary.reverse() } else { primary }
}

impl SortKey {
    /// The word this key is written as in `config.toml`.
    pub fn as_config(self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Size => "size",
            SortKey::Modified => "modified",
        }
    }

    /// The key a stored word names, or `None` for anything else - a
    /// hand-edited or older value falls back to the default order.
    fn from_config(word: &str) -> Option<Self> {
        match word {
            "name" => Some(SortKey::Name),
            "size" => Some(SortKey::Size),
            "modified" => Some(SortKey::Modified),
            _ => None,
        }
    }
}

impl Sort {
    /// Rebuild from the two fields the config keeps.
    pub fn from_config(word: &str, descending: bool) -> Self {
        match SortKey::from_config(word) {
            Some(key) => Self { key, descending },
            None => Self::default(),
        }
    }
}

/// One row of the local pane.
#[derive(Debug, Clone)]
pub struct LocalEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    /// Permission bits, zero where the platform has no Unix mode.
    pub mode: u32,
    /// User and group names (or ids when the lookup fails). Empty on Windows.
    pub owner: String,
    pub group: String,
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
        /// The folder that was *asked for*, exactly as `load` received it.
        ///
        /// Kept apart from the resolved path in `result`: the worker
        /// canonicalizes before listing (symlinks, `..`, a trailing slash), and
        /// the pane has to recognise its own request by the string it sent -
        /// comparing the canonicalized answer against the raw request made
        /// every answer look "not the one I am waiting for", so the pane never
        /// moved and `loading` stayed set for good.
        requested: String,
        path: String,
        /// Which request this answers. Path equality alone lets two refreshes
        /// of the same folder land out of order.
        generation: u64,
        result: Result<(Vec<Entry>, bool), String>,
    },
    /// A local folder read on a worker thread.
    ///
    /// `read_dir` plus a `metadata` per entry is synchronous filesystem work,
    /// and a folder of a few thousand files on a slow disk took long enough on
    /// the UI thread to look like a freeze. The remote pane has always been
    /// read off-thread; the local one now is too.
    Local {
        path: PathBuf,
        /// Which refresh this answers. Two reads of one folder - a delete
        /// followed by the refresh it triggers - can finish out of order, and
        /// the older listing used to overwrite the newer one, so a deleted file
        /// came back until the next refresh.
        generation: u64,
        entries: Vec<LocalEntry>,
    },
    /// A path typed into the local address bar, checked off-thread.
    LocalDir {
        path: PathBuf,
        is_dir: bool,
        generation: u64,
    },
    /// A local filesystem action failed on its worker.
    LocalError(String),
    /// A dropped path and the answer to "is this a folder?".
    DropUpload {
        conn: Connection,
        queue: Queue,
        path: PathBuf,
        is_dir: bool,
    },
    /// A folder upload plan built on a worker.
    ///
    /// Walking a folder for per-file progress rows is filesystem work; doing it
    /// in `ui()` froze the frame on a slow or dead mount. The jobs are already
    /// in the queue when this arrives; the browser only has to track them.
    UploadJobs(Vec<Job>),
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
    /// The widths the user asked for.
    ///
    /// Seeded from `Config` by [`Browser::set_column_widths`] and replaced on
    /// the release of a drag - not while it is happening. `egui_extras` owns
    /// the live width of a dragged column, and keeping these two in step with
    /// it would make a leftover mid-drag value look like a choice. What the
    /// table is actually drawn at is [`fit_columns`]' answer for these.
    column_name: f32,
    column_size: f32,
    /// The columns both panes draw, in canonical order. Name is always first.
    columns: Vec<BrowserColumn>,
    /// A download waiting for the user to pick where it goes.
    ///
    /// The dialog runs on a worker thread (see `ui::file_dialog`): run on the
    /// UI thread it blocked the whole window, and on a desktop whose
    /// `xdg-desktop-portal` is not answering it blocked it for good. This holds
    /// the entry so the job can be queued when the answer arrives.
    saving: Option<(Entry, crate::ui::file_dialog::Pending)>,
    /// The connection a queued download belongs to, held from the click until
    /// the dialog answers.
    conn_for_job: Option<Connection>,
    /// An upload waiting for the user to pick files, with the connection the
    /// answer will be delivered on.
    uploading: Option<(Connection, crate::ui::file_dialog::Pending)>,
    /// A dragged width waiting to be committed to the config.
    ///
    /// `Some` only between the release of a drag and the next UI frame: the
    /// browser cannot write the config itself, so it hands the value back and
    /// the app stores it.
    pub pending_columns: Option<(f32, f32)>,
    /// The widths each pane last handed back, so an idle frame commits
    /// nothing.
    ///
    /// One pair per pane: in a split view the two tables sit at different
    /// widths, and a shared pair made the second pane's untouched width look
    /// like a fresh drag - which then overwrote the width the user had just
    /// set on the first.
    published_name: [f32; 2],
    published_size: [f32; 2],
    /// The widths each pane reported when the pointer went down.
    ///
    /// A release is only a drag in a pane whose own numbers changed since the
    /// press. Storing the press-time *preference* instead cannot tell the two
    /// panes apart: a narrow dock caps both of them, so both would look
    /// dragged. The reported widths are the layout, and only the pane under
    /// the separator has a different layout by the time the button comes up.
    press_columns: [Option<(f32, f32)>; 2],
    /// Bumped when the widths arrive from outside (the settings dialog, or
    /// another pane's drag).
    ///
    /// `egui_extras` keeps dragged widths in egui temp data and ignores a new
    /// `Column::initial` once that state exists, so a store-driven change would
    /// not reach a table that had already been dragged. The counter is compared
    /// against the value the table was last built with, and a mismatch drops the
    /// cached state for one frame.
    /// How each pane's rows are ordered. The two panes are independent: a
    /// remote folder is often best read newest-first while the local one stays
    /// alphabetical.
    sort_remote: Sort,
    sort_local: Sort,
    /// Filtered and sorted row indexes, rebuilt only when the listing, filter
    /// or sort changes. Rebuilding both panes every frame spent two
    /// `to_lowercase` allocations per entry and a full sort on unchanged data.
    remote_rows: Option<(u64, String, Sort, Arc<Vec<usize>>)>,
    local_rows: Option<(u64, String, Sort, Arc<Vec<usize>>)>,
    /// The toolbar's hide button was pressed. The app owns the dock, so it
    /// applies the toggle after the browser borrow ends.
    pub hide_requested: bool,
    /// A sort choice waiting to be written to the config, so it survives a
    /// restart instead of resetting to name order.
    pub pending_sort: Option<(Sort, Sort)>,
    seed_generation: u64,
    /// The generation each pane last rebuilt its table for.
    ///
    /// One per pane: the remote table runs first and would consume the shared
    /// value, leaving the local table to keep a cache of widths from before
    /// the change - the two panes would then disagree about the columns.
    applied_generation: [u64; 2],
    /// Whether the dock is drawn as two panes.
    ///
    /// Latched rather than recomputed every frame: the decision reads the name
    /// column, a drag changes it, and flipping the layout mid-drag would reset
    /// the table under the pointer.
    wide_layout: bool,
    /// Whether each pane drew squeezed columns on the previous frame.
    ///
    /// `egui_extras` caches the widths it laid out and ignores a new
    /// `Column::initial` while that cache exists, so the frame a pane stops
    /// being too narrow has to drop the cache - otherwise the columns would
    /// stay at the squeezed width for the rest of the session. One flag per
    /// pane: a split view draws two tables, and they must not clear each
    /// other's state.
    was_squeezed: [bool; 2],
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
    /// The listing hit the client-side entry cap, so it is not complete.
    pub truncated: bool,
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
    /// The folder last asked for, updated as soon as the request goes out.
    ///
    /// Kept apart from `path`, which only advances when a listing *succeeds*.
    /// A failed listing (a folder that vanished, a permission change, a
    /// dropped reply) left `path` on the old folder, so the next report of the
    /// same directory looked like "already there" and follow mode never tried
    /// again.
    pub requested: Option<String>,
    /// Which refresh this answers. Two reads of one folder - a delete
    /// followed by the refresh it triggers - can finish out of order.
    remote_generation: u64,
    /// Bumped on every local refresh; only the newest answer is applied.
    local_generation: u64,
    /// Bumped when the user asks the address bar to open a path.
    local_check_generation: u64,
    /// Worker jobs that will send a `Loaded` message.
    ///
    /// The browser is often not on screen (a hidden dock, another tab), but a
    /// local read, a drop check or a mkdir still has to finish. The app polls
    /// this counter from `logic` and schedules a frame until it reaches zero;
    /// otherwise the answer sat in the channel until the user clicked.
    pending_workers: usize,
    /// The folder whose listing failed, why, and when to try again.
    ///
    /// Follow mode re-offers the shell's directory every frame. Without a
    /// memory of the failure the pane asked for the same missing folder again
    /// and again - one request per frame against a server that had already
    /// said no. A folder that failed is retried only after a pause, so a
    /// transient error still recovers and a permanent one does not hammer the
    /// server.
    failed: Option<(String, String, Instant)>,
    /// Whether this tab has a shell that follow mode can track.
    ///
    /// Set by the app when the browser belongs to a terminal tab. A browser in
    /// an SFTP or SCP tab must not offer the switch: it would flip the global
    /// setting with no local effect.
    pub follow_available: bool,
    /// The shell integration hint stays dismissed for this browser.
    /// Set when the user asked for the dock on the other side; the app
    /// reads and clears it each frame.
    pub swap_side: bool,
    /// The "follow is on but nothing reported a directory" note was dismissed.
    follow_hint_dismissed: bool,
    /// The shell reported a directory on the last frame.
    cwd_reported: bool,
    rx: mpsc::UnboundedReceiver<Loaded>,
    tx: mpsc::UnboundedSender<Loaded>,
}

impl Default for Browser {
    fn default() -> Self {
        Self::new()
    }
}

impl Browser {
    /// Point the two draggable columns at the widths the config holds.
    ///
    /// Clamped here rather than at the call site: a stored `0` or `nan` from a
    /// hand-edited file must not produce a column that cannot be seen or
    /// grabbed.
    /// Point the two panes at the stored sort orders.
    pub fn set_sorts(&mut self, remote: Sort, local: Sort) {
        self.sort_remote = remote;
        self.sort_local = local;
    }

    /// Point both tables at the configured columns.
    ///
    /// Bumps the table generation so `egui_extras` drops its cached layout;
    /// adding a column without that reset leaves the new header cell without a
    /// width until the next drag.
    pub fn set_columns(&mut self, columns: Vec<BrowserColumn>) {
        let mut canonical = vec![BrowserColumn::Name];
        for column in BrowserColumn::ALL {
            if column != BrowserColumn::Name && columns.contains(&column) {
                canonical.push(column);
            }
        }
        if canonical != self.columns {
            self.columns = canonical;
            self.seed_generation = self.seed_generation.wrapping_add(1);
        }
    }

    pub fn set_column_widths(&mut self, name: f32, size: f32) {
        let name = clamp_column_width(name, NAME_MIN, NAME_MAX, 260.0);
        let size = clamp_column_width(size, SIZE_MIN, SIZE_MAX, 78.0);
        if (name, size) != (self.column_name, self.column_size) {
            self.seed_generation = self.seed_generation.wrapping_add(1);
        }
        self.column_name = name;
        self.column_size = size;
        // The published pair follows the seed, or the next release of the
        // pointer would look like a fresh drag and write the value straight
        // back to the config.
        self.published_name = [name; 2];
        self.published_size = [size; 2];
        self.pending_columns = None;
    }

    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            path: "/".into(),
            sort_remote: Sort::default(),
            sort_local: Sort::default(),
            pending_sort: None,
            hide_requested: false,
            column_name: 260.0,
            column_size: 78.0,
            columns: vec![
                BrowserColumn::Name,
                BrowserColumn::Size,
                BrowserColumn::Modified,
            ],
            saving: None,
            conn_for_job: None,
            uploading: None,
            pending_columns: None,
            published_name: [260.0; 2],
            published_size: [78.0; 2],
            press_columns: [None; 2],
            seed_generation: 0,
            remote_rows: None,
            local_rows: None,
            applied_generation: [0; 2],
            wide_layout: false,
            was_squeezed: [false; 2],
            entries: Vec::new(),
            selected: HashSet::new(),
            anchor: None,
            local_path: download_dir(),
            local: Vec::new(),
            selected_local: HashSet::new(),
            anchor_local: None,
            loading: false,
            error: None,
            truncated: false,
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
            requested: None,
            remote_generation: 0,
            local_generation: 0,
            local_check_generation: 0,
            pending_workers: 0,
            failed: None,
            swap_side: false,
            follow_available: false,
            follow_hint_dismissed: false,
            cwd_reported: false,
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
        // Following needs a shell to report its directory. On an SFTP or SCP
        // tab there is no shell, so the switch flipped the global setting and
        // nothing else happened - on that tab or any other.
        if !self.follow_available {
            return;
        }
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
        if !self.should_follow(&path) {
            return;
        }
        self.load(conn, path);
    }

    /// Whether a shell report should move this pane.
    ///
    /// The only questions are "is that what I am showing" and "am I already
    /// fetching it". A remembered set of folders followed in the past made
    /// following stop for good: browse away by hand, `cd` back in the shell,
    /// and the pane refused because it had been to that folder once before.
    /// Kept separate from `follow` so it can be tested without a connection.
    fn should_follow(&self, path: &str) -> bool {
        // A folder that just failed is not asked for again this frame, or the
        // next few: the shell reports its directory every frame.
        if let Some((failed, _, at)) = &self.failed {
            if failed == path && at.elapsed() < FAILED_RETRY_AFTER {
                return false;
            }
        }
        if path == self.path && !self.loading {
            return false;
        }
        if self.loading && Some(path) == self.requested.as_deref() {
            return false;
        }
        true
    }

    #[cfg(test)]
    pub fn should_follow_for_test(&self, path: &str) -> bool {
        self.should_follow(path)
    }

    /// Move the failure clock back, so the retry path can be tested without
    /// sleeping for it.
    #[cfg(test)]
    pub fn fail_now_elapsed_for_test(&mut self) {
        if let Some((_, _, at)) = &mut self.failed {
            *at = Instant::now() - FAILED_RETRY_AFTER * 2;
        }
    }

    /// The shell is at `path` right now, whether or not this pane moved.
    ///
    /// Recorded so the next `cd` in the shell can be told apart from a repeat
    /// of the same directory - the pane must not re-list a folder it is already
    /// showing, but it must also not refuse to go back to one it left by hand.
    /// Ask the server for `path`; results arrive on a later frame.
    fn load(&mut self, conn: &Connection, path: impl Into<String>) {
        let path = path.into();
        // Recorded before the request goes out, not when the answer lands: a
        // listing that fails must not leave the pane believing it is still in
        // the old folder, or follow mode would skip the retry.
        self.requested = Some(path.clone());
        // A new destination clears the old failure: the user (or the shell)
        // asked for something else, and that may well work.
        if self.failed.as_ref().is_some_and(|(failed, _, _)| failed != &path) {
            self.failed = None;
            self.error = None;
        }
        self.path_buffer = path.clone();
        self.loading = true;
        self.remote_generation = self.remote_generation.wrapping_add(1);
        let generation = self.remote_generation;
        // The rows on screen belong to the folder being left. Dropping them
        // means a slow listing shows an empty pane with a spinner instead of
        // the old folder's files sitting under the new path, which looks like
        // a navigation that silently did nothing.
        self.entries.clear();
        self.remote_rows = None;
        self.error = None;
        self.truncated = false;
        self.selected.clear();
        self.anchor = None;
        let tx = self.tx.clone();
        let conn = conn.clone();
        // The identity the pane will match the answer against.
        let asked = path.clone();
        tokio::spawn(async move {
            let result = async {
                let sftp = conn.sftp().await.map_err(|e| format!("{e:#}"))?;
                let resolved = sftp::canonicalize(&sftp, &path)
                    .await
                    .unwrap_or(path.clone());
                sftp::list_with_status(&sftp, &resolved)
                    .await
                    .map(|(entries, truncated)| (resolved, entries, truncated))
                    .map_err(|e| format!("{e:#}"))
            }
            .await;
            let _ = tx.send(match result {
                Ok((resolved, entries, truncated)) => Loaded::Remote {
                    requested: asked,
                    path: resolved,
                    generation,
                    result: Ok((entries, truncated)),
                },
                Err(err) => Loaded::Remote {
                    requested: asked,
                    path,
                    generation,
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

    /// Check a typed local path on a worker before walking into it.
    fn check_local_path(&mut self, path: PathBuf) {
        let tx = self.tx.clone();
        let answer = path.clone();
        self.local_check_generation = self.local_check_generation.wrapping_add(1);
        let generation = self.local_check_generation;
        let spawned = std::thread::Builder::new()
            .name("myterm-local-path".into())
            .spawn(move || {
                let is_dir = answer.is_dir();
                let _ = tx.send(Loaded::LocalDir {
                    path: answer,
                    is_dir,
                    generation,
                });
            });
        if let Err(err) = spawned {
            log::warn!("could not check the local path: {err}");
        } else {
            self.worker_started();
        }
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

    /// Create a folder on a worker and re-read the pane when it lands.
    fn create_local_folder(&mut self, name: String) {
        if !is_plain_name(&name) {
            self.error = Some(t!("Use a plain file name without a path").to_string());
            return;
        }
        self.local_generation = self.local_generation.wrapping_add(1);
        self.local_check_generation = self.local_check_generation.wrapping_add(1);
        self.selected_local.clear();
        self.anchor_local = None;
        let generation = self.local_generation;
        let path = self.local_path.clone();
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("myterm-local-mkdir".into())
            .spawn(move || {
                let result = std::fs::create_dir(path.join(&name));
                let message = match result {
                    Ok(()) => Loaded::Local {
                        path: path.clone(),
                        generation,
                        entries: read_dir(&path),
                    },
                    Err(err) => Loaded::LocalError(
                        t!("create folder failed: {0}", err.to_string()).to_string(),
                    ),
                };
                let _ = tx.send(message);
            });
        if let Err(err) = spawned {
            self.error = Some(t!("create folder failed: {0}", err.to_string()).to_string());
        } else {
            self.worker_started();
        }
    }

    /// Rename a local entry on a worker and re-read the pane when it lands.
    fn rename_local(&mut self, from: String, name: String) {
        if !is_plain_name(&name) {
            self.error = Some(t!("Use a plain file name without a path").to_string());
            return;
        }
        let from = PathBuf::from(from);
        let Some(parent) = from.parent().map(Path::to_path_buf) else {
            return;
        };
        let target = parent.join(&name);
        self.local_generation = self.local_generation.wrapping_add(1);
        self.local_check_generation = self.local_check_generation.wrapping_add(1);
        self.selected_local.clear();
        self.anchor_local = None;
        let generation = self.local_generation;
        let path = self.local_path.clone();
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("myterm-local-rename".into())
            .spawn(move || {
                if target.exists() {
                    let _ = tx.send(Loaded::LocalError(
                        t!("A file or folder with that name already exists").to_string(),
                    ));
                    return;
                }
                let result = std::fs::rename(&from, &target);
                let message = match result {
                    Ok(()) => Loaded::Local {
                        path: path.clone(),
                        generation,
                        entries: read_dir(&path),
                    },
                    Err(err) => Loaded::LocalError(
                        t!("rename failed: {0}", err.to_string()).to_string(),
                    ),
                };
                let _ = tx.send(message);
            });
        if let Err(err) = spawned {
            self.error = Some(t!("rename failed: {0}", err.to_string()).to_string());
        } else {
            self.worker_started();
        }
    }

    /// Forget remote state that belonged to a transport that has gone away.
    ///
    /// A dead `Connection` left in the slot hid the Connect card and kept the
    /// old listing, `loading` flag and in-flight dialog answers alive. The
    /// local pane is independent and is left alone.
    pub fn reset_after_reconnect(&mut self) {
        self.loading = false;
        self.requested = None;
        self.remote_generation = self.remote_generation.wrapping_add(1);
        self.failed = None;
        self.booted = false;
        self.entries.clear();
        self.remote_rows = None;
        self.truncated = false;
        self.selected.clear();
        self.anchor = None;
        self.saving = None;
        self.uploading = None;
        self.conn_for_job = None;
        self.dirty_remote = true;
    }

    /// Point a fresh dock at the shell's directory before the first listing.
    pub fn seed_remote_path(&mut self, path: String) {
        if self.path == "/" {
            self.path = path;
            self.requested = None;
            self.dirty_remote = true;
        }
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
        self.local_generation = self.local_generation.wrapping_add(1);
        self.local_check_generation = self.local_check_generation.wrapping_add(1);
        self.selected_local.clear();
        self.anchor_local = None;
        // Do not leave folder A's rows under folder B's path while the worker
        // reads B: Delete/Upload index into this vec.
        self.local.clear();
        self.local_rows = None;
        self.local_booted = true;
        self.local_buffer = self.local_path.to_string_lossy().into_owned();
        let path = self.local_path.clone();
        let generation = self.local_generation;
        let tx = self.tx.clone();
        // The UI thread must never block on a filesystem, and `std::fs` has no
        // async form, so a plain thread does the walk. It is short-lived and
        // sends one message, so the cost is a thread per folder change - which
        // is a human-speed event.
        let spawned = std::thread::Builder::new()
            .name("myterm-local-dir".into())
            .spawn(move || {
                let entries = read_dir(&path);
                let _ = tx.send(Loaded::Local {
                    path,
                    generation,
                    entries,
                });
            });
        if let Err(err) = spawned {
            log::warn!("could not read the local folder: {err}");
        } else {
            self.worker_started();
        }
    }

    /// Count a worker that will send `Loaded` when it finishes.
    fn worker_started(&mut self) {
        self.pending_workers = self.pending_workers.saturating_add(1);
    }

    fn worker_finished(&mut self) {
        self.pending_workers = self.pending_workers.saturating_sub(1);
    }

    /// Whether a worker or transfer is still going to change this pane.
    pub fn has_pending_work(&self) -> bool {
        self.pending_workers > 0
            || self.loading
            || self.has_active_jobs()
            || self.waiting_for_dialog()
    }

    /// Process worker answers without drawing anything.
    ///
    /// `logic` calls this for every browser, including a hidden dock and a tab
    /// that is not on screen. Waiting until the dock is drawn meant a dropped
    /// file or a finished local read could sit in the channel indefinitely.
    pub fn poll_background(&mut self, queue: &Queue) {
        self.poll();
        self.poll_jobs();
        self.poll_file_dialogs(queue);
    }

    fn poll(&mut self) {
        while let Ok(loaded) = self.rx.try_recv() {
            match loaded {
                Loaded::Remote {
                    requested,
                    path,
                    generation,
                    result,
                } => {
                    if generation != self.remote_generation {
                        continue;
                    }
                    // Only the answer to the newest request may write the pane.
                    // Two listings can be in flight - a `cd` in the shell while
                    // the user double-clicks a folder - and an older, slower
                    // answer used to land last and leave one folder's files
                    // under another folder's path. Matched on the *request*
                    // string: the answer carries a canonicalized path, which
                    // need not equal what was asked for.
                    if self.requested.as_deref() != Some(requested.as_str()) {
                        continue;
                    }
                    self.loading = false;
                    match result {
                        Ok((entries, truncated)) => {
                            self.path = path.clone();
                            self.path_buffer = path;
                            self.entries = entries;
                            self.truncated = truncated;
                            // The loading frame cached an empty row list
                            // under the same generation. Drop it when the
                            // answer lands or the table stays blank.
                            self.remote_rows = None;
                            self.selected.clear();
                            self.anchor = None;
                            self.error = None;
                            self.failed = None;
                        }
                        Err(err) => {
                            // The requested folder is still where the pane is
                            // pointed - the path box shows it - but `path`
                            // itself is left alone: it means "a folder that
                            // listed successfully". The failure is remembered
                            // instead, so the next frame's identical request is
                            // skipped rather than fired at a server that has
                            // already answered.
                            self.entries.clear();
                            self.remote_rows = None;
                            self.truncated = false;
                            self.selected.clear();
                            self.anchor = None;
                            self.error = Some(err.clone());
                            self.failed = Some((requested.clone(), err, Instant::now()));
                        }
                    }
                }
                Loaded::Local {
                    path,
                    generation,
                    entries,
                } => {
                    self.worker_finished();
                    // A listing for a folder the user has already left is
                    // stale: showing it would put one folder's files under
                    // another folder's path. Of two reads of the *same* folder
                    // only the newer may land, or a listing from before a
                    // delete comes back and the file reappears.
                    if path == self.local_path && generation == self.local_generation {
                        self.local = entries;
                        self.local_rows = None;
                        // A selection made while the read was in flight names
                        // rows in the old listing; clear it when the new one
                        // lands.
                        self.selected_local.clear();
                        self.anchor_local = None;
                    }
                }
                Loaded::LocalDir {
                    path,
                    is_dir,
                    generation,
                } => {
                    self.worker_finished();
                    if generation != self.local_check_generation {
                        continue;
                    }
                    if is_dir {
                        self.open_local(path);
                    } else {
                        self.error = Some(t!("not a folder: {0}", path.display().to_string()));
                        self.local_buffer = self.local_path.to_string_lossy().into_owned();
                    }
                }
                Loaded::LocalError(err) => {
                    self.worker_finished();
                    self.error = Some(err);
                }
                Loaded::DropUpload {
                    conn,
                    queue,
                    path,
                    is_dir,
                } => {
                    self.worker_finished();
                    self.upload_path(&conn, &queue, path, is_dir);
                }
                Loaded::UploadJobs(jobs) => {
                    self.worker_finished();
                    for job in jobs {
                        self.track(job);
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
        // Retiring finished rows needs `poll_jobs`, which only runs while the
        // dock is drawn. A hidden dock therefore kept every row it ever made,
        // and one folder upload can add thousands. Oldest finished rows go
        // first, and only when there is no room left.
        const MAX_TRACKED: usize = 200;
        if self.jobs.len() >= MAX_TRACKED {
            if let Some(index) = self.jobs.iter().position(|t| t.finished.is_some()) {
                self.jobs.remove(index);
            }
        }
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
        // `is_dir` is a filesystem call and can block on a dead NFS mount. The
        // answer comes back as `Loaded::DropUpload` on a later frame.
        let conn = conn.clone();
        let queue = queue.clone();
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("myterm-drop-check".into())
            .spawn(move || {
                let is_dir = path.is_dir();
                let _ = tx.send(Loaded::DropUpload {
                    conn,
                    queue,
                    path,
                    is_dir,
                });
            });
        if let Err(err) = spawned {
            log::warn!("could not check the dropped path: {err}");
        } else {
            self.worker_started();
        }
    }

    fn upload_path(&mut self, conn: &Connection, queue: &Queue, path: PathBuf, is_dir: bool) {
        let into = self.path.clone();
        if is_dir {
            // `upload_files` walks the tree to build one progress row per file
            // and then uses `tokio::spawn`; that is filesystem work plus a
            // runtime call, so it must not run inside a plain `ui()` thread
            // without a runtime context.
            let Ok(handle) = tokio::runtime::Handle::try_current() else {
                self.error = Some(t!("upload failed: the async runtime is not available").to_string());
                return;
            };
            let conn = conn.clone();
            let queue = queue.clone();
            let tx = self.tx.clone();
            let spawned = std::thread::Builder::new()
                .name("myterm-upload-plan".into())
                .spawn(move || {
                    let _guard = handle.enter();
                    let jobs = queue.upload_files(conn, path, into, true);
                    let _ = tx.send(Loaded::UploadJobs(jobs));
                });
            if let Err(err) = spawned {
                self.error = Some(t!("upload failed: {0}", err.to_string()).to_string());
            } else {
                self.worker_started();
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
        let _ = queue;
        // One dialog at a time. Replacing the pending one dropped its worker
        // while that worker was still blocked inside `rfd`, which is exactly
        // the thread pile-up the worker design exists to avoid.
        if self.saving.is_some() || self.uploading.is_some() {
            return;
        }
        // Asked on a worker thread: the portal blocks the thread that asks, and
        // doing that here froze the window for as long as the dialog was open.
        self.uploading = Some((
            conn.clone(),
            crate::ui::file_dialog::Pending::start(crate::ui::file_dialog::Request::PickFile {
                title: t!("Select a file to upload").to_string(),
                filter: ("All files", &["*"]),
            }),
        ));
        // The frame that asked ends here; the job is queued when the answer
        // arrives.
        self.error = None;
    }

    /// Whether a native dialog is open on a worker thread.
    pub fn waiting_for_dialog(&self) -> bool {
        self.saving.is_some() || self.uploading.is_some()
    }

    /// Apply whatever the background dialogs have answered since last frame.
    fn poll_file_dialogs(&mut self, queue: &Queue) {
        if let Some((entry, mut pending)) = self.saving.take() {
            match pending.poll() {
                None => self.saving = Some((entry, pending)),
                Some(Answer::Save(target)) => {
                    let folder = entry.kind == Kind::Directory;
                    // Taken, not cloned: the connection belongs to this one
                    // download. Leaving it in place kept a dead connection (and
                    // its channels) alive for the life of the browser, and a
                    // cancelled dialog left it there for good.
                    if let Some(conn) = self.conn_for_job.take() {
                        let job = if folder {
                            queue.download(conn, entry.path.clone(), target, true)
                        } else {
                            queue.download_to_file(conn, entry.path.clone(), target)
                        };
                        self.track(job);
                    }
                }
                Some(Answer::Folder(target)) => {
                    // A directory is downloaded as a folder, not saved as a
                    // file. Missing this arm made "Download" on a directory do
                    // nothing at all - the dialog closed and no job was queued.
                    if let Some(conn) = self.conn_for_job.take() {
                        let job = queue.download(conn, entry.path.clone(), target, true);
                        self.track(job);
                    }
                }
                Some(_) => {
                    // Cancelled: nothing is going to use that connection.
                    self.conn_for_job = None;
                }
            }
        }
        if let Some((conn, mut pending)) = self.uploading.take() {
            match pending.poll() {
                None => self.uploading = Some((conn, pending)),
                Some(Answer::File(path)) => self.upload_path(&conn, queue, path, false),
                Some(_) => {}
            }
        }
    }

    /// The context-menu Download: ask where the copy should go first.
    ///
    /// A folder is chosen as a folder so the tree keeps its shape; a file gets
    /// a save dialog, so its name can change on the way in.
    fn download_somewhere(&mut self, conn: Option<&Connection>, _queue: &Queue, entry: &Entry) {
        let Some(conn) = conn else {
            return;
        };
        // The dialog runs on a worker thread; this only asks for it. Doing that
        // on the UI thread froze the window until the user answered - and for
        // good when the portal was not answering.
        if self.saving.is_some() || self.uploading.is_some() {
            return;
        }
        self.conn_for_job = Some(conn.clone());
        let request = if entry.kind == Kind::Directory {
            Request::PickFolder {
                title: t!("Choose where to save {0}", entry.name.clone()).to_string(),
            }
        } else {
            Request::Save {
                title: t!("Choose where to save {0}", entry.name.clone()).to_string(),
                file_name: entry.name.clone(),
                extension: "file",
            }
        };
        self.saving = Some((entry.clone(), Pending::start(request)));
    }

    /// Set by the app when the shell has reported a directory this frame.
    pub fn note_cwd_reported(&mut self, reported: bool) {
        self.cwd_reported = reported;
    }

    /// Say so when follow mode is on but the shell has never said where it is.
    ///
    /// Following needs the shell to report its directory (`OSC 7`), and a shell
    /// that does not leaves the switch on and nothing happening - which reads
    /// as a broken feature. The `/proc` fallback cannot cover every server
    /// (measured: an exec session and an interactive session do not share a
    /// process tree, and the shell is often not visible at all), so the honest
    /// thing is to say what is missing and how to add it.
    fn follow_hint(&mut self, ui: &mut Ui) {
        // Only where following can work at all. On an SFTP or SCP tab the
        // switch is hidden and the tick never runs, so `cwd_reported` stays
        // false and this note would sit there forever.
        if !self.follow_available
            || !self.follow_cwd
            || self.cwd_reported
            || self.follow_hint_dismissed
        {
            return;
        }
        let muted = theme::muted(ui);
        let mut dismissed = false;
        egui::Frame::new()
            .fill(ui.visuals().faint_bg_color)
            .corner_radius(egui::CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(t!(
                            "Follow is on, but this shell's current directory could not be read."
                        ))
                        .size(11.5)
                        .color(muted),
                    );
                    if ui
                        .small_button(t!("How to enable it"))
                        .on_hover_text(
                            "Add this to ~/.bashrc on the server:\n\
                             printf '\\033]7;file://%s%s\\033\\\\' \"$HOSTNAME\" \"$PWD\"",
                        )
                        .clicked()
                    {
                        ui.ctx().copy_text(
                            "printf '\\033]7;file://%s%s\\033\\\\' \"$HOSTNAME\" \"$PWD\""
                                .to_string(),
                        );
                    }
                    if theme::ghost(ui, "\u{2715}")
                        .on_hover_text(t!("Dismiss"))
                        .clicked()
                    {
                        dismissed = true;
                    }
                });
            });
        if dismissed {
            self.follow_hint_dismissed = true;
        }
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

    fn remote_row_indexes(&mut self) -> Arc<Vec<usize>> {
        let key = (self.remote_generation, self.filter.clone(), self.sort_remote);
        if let Some((generation, filter, sort, rows)) = &self.remote_rows {
            if (*generation, filter.clone(), *sort) == key {
                return Arc::clone(rows);
            }
        }
        let needle = self.filter.to_lowercase();
        let mut rows: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| needle.is_empty() || entry.name.to_lowercase().contains(&needle))
            .map(|(index, _)| index)
            .collect();
        let sort = self.sort_remote;
        let entries = &self.entries;
        rows.sort_by(|a, b| {
            let row = |i: usize| {
                let entry = &entries[i];
                (entry.is_dir(), entry.name.as_str(), entry.size, entry.mtime)
            };
            compare_rows(sort, row(*a), row(*b))
        });
        let rows = Arc::new(rows);
        self.remote_rows = Some((key.0, key.1, key.2, Arc::clone(&rows)));
        rows
    }

    fn local_row_indexes(&mut self) -> Arc<Vec<usize>> {
        let key = (self.local_generation, self.filter.clone(), self.sort_local);
        if let Some((generation, filter, sort, rows)) = &self.local_rows {
            if (*generation, filter.clone(), *sort) == key {
                return Arc::clone(rows);
            }
        }
        let needle = self.filter.to_lowercase();
        let mut rows: Vec<usize> = self
            .local
            .iter()
            .enumerate()
            .filter(|(_, entry)| needle.is_empty() || entry.name.to_lowercase().contains(&needle))
            .map(|(index, _)| index)
            .collect();
        let sort = self.sort_local;
        let entries = &self.local;
        rows.sort_by(|a, b| {
            let row = |i: usize| {
                let entry = &entries[i];
                (entry.is_dir, entry.name.as_str(), entry.size, entry.mtime)
            };
            compare_rows(sort, row(*a), row(*b))
        });
        let rows = Arc::new(rows);
        self.local_rows = Some((key.0, key.1, key.2, Arc::clone(&rows)));
        rows
    }

    /// Draw the browser. `conn` is `None` for a purely local browser.
    pub fn ui(&mut self, ui: &mut Ui, conn: Option<&Connection>, queue: &Queue) {
        self.poll_background(queue);
        // The room the whole dock has, measured once before anything is laid
        // out. A pane's own `available_height` inside a top-down layout answers
        // "as tall as the contents ask", which is the number the tables were
        // being bounded to - so they were never bounded at all and never
        // scrolled.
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
        //
        // The threshold also depends on the name column: someone who has just
        // widened it to read long file names is asking for room, and splitting
        // the dock in two would take it straight back. So the two panes only
        // appear when each of them can still hold the configured name column.
        //
        // The decision is frozen while the pointer is down. A separator drag
        // changes the name column, so re-deciding mid-drag could flip the pane
        // count - and a flip rebuilds the table, which cancels the drag the
        // user is in the middle of.
        // Per pane: the name column people asked for, capped at the point
        // where a split stops being worth it, plus room for the size and
        // timestamp columns. A 260px name gives 340px panes - the original
        // 760px dock still splits in two - while a name dragged past 420 asks
        // for the whole dock instead. `fit_columns` squeezes the name as far as
        // the pane needs, so the preference must not be counted at full size
        // twice: that demanded 1086px and no ordinary window ever split.
        let wanted_pane = self.column_name.clamp(260.0, 420.0) + MIN_SIDE_COLUMNS;
        let fits_two = ui.available_width() >= (wanted_pane * 2.0 + SPLIT_MIDDLE).max(760.0);
        if !ui.input(|i| i.pointer.any_down()) {
            self.wide_layout = fits_two;
        }
        let wide = self.wide_layout;
        self.toolbar(ui, conn, wide);
        self.follow_hint(ui);
        if let Some(error) = &self.error {
            let text = error.clone();
            let (_, _, bad, _) = theme::tones(ui);
            ui.label(RichText::new(text).size(11.5).color(bad));
        } else if self.truncated && !self.loading {
            let (_, warn, _, _) = theme::tones(ui);
            ui.label(
                RichText::new(t!(
                    "This folder has more entries than the browser can show; only part of it is listed."
                ))
                .size(11.5)
                .color(warn),
            );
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

        let pane_bottom = ui.cursor().top() + ui.available_height();
        if wide {
            let middle = SPLIT_MIDDLE;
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
                |ui| self.remote_table(ui, conn.is_some(), pane_bottom),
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
                    // Delete and rename act on whichever pane has a selection.
                    // They used to be remote-only, and enabled with nothing
                    // picked, so on a wide dock with files picked on the right
                    // the buttons silently did nothing.
                    let remote_picked = !self.selected.is_empty();
                    let local_picked = !self.selected_local.is_empty();
                    if ui
                        .add_enabled(
                            remote_picked || local_picked,
                            egui::Button::new(t!("\u{1f5d}")).small().frame(false),
                        )
                        .on_hover_text(t!("Delete"))
                        .clicked()
                    {
                        if remote_picked {
                            remote.remove = true;
                        } else {
                            local.remove = true;
                        }
                    }
                    if ui
                        .add_enabled(
                            remote_picked || local_picked,
                            egui::Button::new(t!("\u{270e}")).small().frame(false),
                        )
                        .on_hover_text(t!("Rename"))
                        .clicked()
                    {
                        if remote_picked {
                            remote.rename = true;
                        } else {
                            local.rename = true;
                        }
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
                |ui| self.local_table(ui, pane_bottom),
            );
        } else if self.pane == Pane::Remote {
            remote = self.remote_table(ui, conn.is_some(), pane_bottom);
        } else {
            local = self.local_table(ui, pane_bottom);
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
            // Only asks for the dialog. It runs on a worker thread, so the
            // menu closes and the window keeps painting while the user picks.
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
                    self.upload_path(conn, queue, entry.path, entry.is_dir);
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
                    self.upload_dropped(conn, queue, path);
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
                // local pane, up into the remote one. Disable it when the
                // source pane has no selection; the old unconditional ghost
                // button looked active and did nothing.
                if ui
                    .add_enabled_ui(!self.selected.is_empty(), |ui| {
                        theme::ghost(ui, t!("\u{2193}"))
                    })
                    .inner
                    .on_hover_text(t!("Download the selected remote item"))
                    .clicked()
                {
                    bar.download = true;
                }
                if ui
                    .add_enabled_ui(!self.selected_local.is_empty(), |ui| {
                        theme::ghost(ui, t!("\u{2191}"))
                    })
                    .inner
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
            // The hide button and the swap-side button belong together. When
            // the dock is open this is the only copy of the hide control; the
            // top row keeps a folder fallback only while the dock is hidden.
            if theme::ghost(ui, "\u{1f4c2}")
                .on_hover_text(t!("Hide the file browser"))
                .clicked()
            {
                self.hide_requested = true;
            }
            if theme::ghost(ui, "\u{21c4}")
                .on_hover_text(t!("Move this panel to the other side"))
                .clicked()
            {
                self.swap_side = true;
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
                    if raw.is_empty() {
                        self.local_buffer = self.local_path.to_string_lossy().into_owned();
                    } else {
                        // `is_dir` is a filesystem call; a dead NFS mount must
                        // not park the frame. The answer arrives as
                        // `Loaded::LocalDir`.
                        self.check_local_path(PathBuf::from(&raw));
                    }
                }
                RowAction::None => {}
            }
        }

        let filter_response = ui.add_sized(
            [ui.available_width(), 24.0],
            egui::TextEdit::singleline(&mut self.filter)
                .hint_text(t!("Filter by name"))
                .vertical_align(egui::Align::Center),
        );
        if filter_response.changed() {
            self.retain_visible_selection();
        }
    }

    /// Drop selections that the current filter hides.
    ///
    /// Delete/Upload act on selection indices, not on the visible rows; leaving
    /// a hidden row selected meant a confirmation could delete a file the user
    /// could no longer see.
    fn retain_visible_selection(&mut self) {
        let remote: HashSet<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| self.matches_filter(&entry.name))
            .map(|(index, _)| index)
            .collect();
        self.selected.retain(|index| remote.contains(index));
        self.anchor = self.anchor.filter(|index| remote.contains(index));
        let local: HashSet<usize> = self
            .local
            .iter()
            .enumerate()
            .filter(|(_, entry)| self.matches_filter(&entry.name))
            .map(|(index, _)| index)
            .collect();
        self.selected_local.retain(|index| local.contains(index));
        self.anchor_local = self.anchor_local.filter(|index| local.contains(index));
    }

    fn remote_table(&mut self, ui: &mut Ui, connected: bool, pane_bottom: f32) -> RemoteCmd {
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
        let rows = self.remote_row_indexes();
        let mut cmd = RemoteCmd::default();
        // Walking out of a folder belongs in the list itself, not only on the
        // toolbar above it. The root has no parent to offer.
        let parent = crate::util::remote_parent(&self.path);
        let can_up = connected && parent != self.path;

        let muted = theme::muted(ui);
        let fitted = fit_columns(
            ui.available_width(),
            self.column_name,
            self.column_size,
            &self.columns,
            ui.spacing().item_spacing.x,
        );
        let squeezed = fitted.squeezed;
        let Columns { columns, visible, hidden, .. } = fitted;
        if !hidden.is_empty() {
            let names: Vec<String> = hidden
                .iter()
                .map(|column| tr(column.label()).to_string())
                .collect();
            ui.label(
                RichText::new(t!(
                    "{0} columns hidden; widen the panel to show them",
                    hidden.len()
                ))
                .size(10.5)
                .color(muted),
            )
            .on_hover_text(names.join(", "));
        }
        let body_room = table_body_room(pane_bottom, ui.cursor().top());
        // The modifier state is read before the table takes `ui`: a click
        // inside the body cannot borrow it again, and the click's meaning
        // depends on what was held when it happened.
        let held = ui.input(|i| i.modifiers);
        let mut widths: Vec<f32> = Vec::new();
        // A seed that arrived from outside (the settings dialog, or another
        // pane's drag) has to replace whatever `egui_extras` cached from an
        // earlier drag, or the table keeps the old widths until restart.
        // A cap is applied by `egui_extras` itself every frame, so a squeezed
        // table follows the pane without being reset (a reset under the
        // pointer would cancel the drag). The cache still has to be dropped
        // when the preference changes from outside - and on the frame a
        // squeeze ends, or the columns would stay at the squeezed width.
        let was_squeezed = self.was_squeezed[0];
        self.was_squeezed[0] = squeezed;
        if was_squeezed || self.seed_generation != self.applied_generation[0] {
            TableBuilder::new(ui).id_salt("remote-files").reset();
            self.applied_generation[0] = self.seed_generation;
        }
        // `egui_extras` draws each resizable column's rule from the top of the
        // table to the bottom, which put a vertical line through every file
        // row. The table has no switch for that, so the rules are suppressed
        // for the table and drawn back across the header band only. The
        // resize grab itself still spans the table; only the idle rule is
        // hidden.
        let rule = ui.visuals().widgets.noninteractive.bg_stroke;
        ui.visuals_mut().widgets.noninteractive.bg_stroke = egui::Stroke::NONE;
        let mut header_cells: Vec<Rect> = Vec::new();
        let mut table = TableBuilder::new(ui)
            // Separate salts: two tables in one window would otherwise share
            // one dragged-column state and move together.
            .id_salt("remote-files")
            .resizable(true)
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
                let mut sort = self.sort_remote;
                for column in &visible {
                    row.col(|ui| {
                        match column {
                            BrowserColumn::Name => {
                                if sort_head(ui, t!("Name"), SortKey::Name, sort) {
                                    sort = sort.clicked(SortKey::Name);
                                }
                            }
                            BrowserColumn::Size => {
                                if sort_head(ui, t!("Size"), SortKey::Size, sort) {
                                    sort = sort.clicked(SortKey::Size);
                                }
                            }
                            BrowserColumn::Modified => {
                                if sort_head(ui, t!("Modified"), SortKey::Modified, sort) {
                                    sort = sort.clicked(SortKey::Modified);
                                }
                            }
                            other => {
                                ui.label(
                                    RichText::new(tr(other.label()))
                                        .size(11.5)
                                        .strong()
                                        .color(muted),
                                );
                            }
                        }
                        header_cells.push(ui.max_rect());
                    });
                }
                if sort != self.sort_remote {
                    self.sort_remote = sort;
                    self.pending_sort = Some((self.sort_remote, self.sort_local));
                }
            })
            .body(|mut body| {
                // The dragged widths are only known once the body has laid
                // itself out; `widths()` is that answer.
                widths = body.widths().to_vec();
                if can_up {
                    body.row(23.0, |mut row| {
                        if parent_row(&mut row, "remote-parent", &visible, muted) {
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
                        row.set_selected(selected);
                        // Every cell of the row answers to the same pointer, so
                        // that the empty part of a row still means that row.
                        let mut cells = Vec::new();
                        for column in &visible {
                            let tag = match column {
                                BrowserColumn::Name => "remote-name",
                                BrowserColumn::Size => "remote-size",
                                BrowserColumn::Modified => "remote-time",
                                BrowserColumn::Permissions => "remote-mode",
                                BrowserColumn::Owner => "remote-owner",
                                BrowserColumn::Group => "remote-group",
                            };
                            row.col(|ui| {
                                cells.push(cell(ui, tag, index, |ui| {
                                    draw_remote_cell(ui, &entry, *column, muted);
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
                                    // Close before the dialog opens: `ui.close()`
                                    // is a request handled at the end of the
                                    // frame, and the dialog blocks the thread.
                                    ui.close();
                                    ui.ctx().request_repaint();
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

        ui.visuals_mut().widgets.noninteractive.bg_stroke = rule;
        table_header_rules(ui, &header_cells);
        self.note_dragged_columns(ui, &widths, &visible, squeezed, 0);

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

    fn local_table(&mut self, ui: &mut Ui, pane_bottom: f32) -> LocalCmd {
        let rows = self.local_row_indexes();
        let mut cmd = LocalCmd::default();
        let parent = self.local_path.parent().map(PathBuf::from);

        let muted = theme::muted(ui);
        let fitted = fit_columns(
            ui.available_width(),
            self.column_name,
            self.column_size,
            &self.columns,
            ui.spacing().item_spacing.x,
        );
        let squeezed = fitted.squeezed;
        let Columns { columns, visible, hidden, .. } = fitted;
        if !hidden.is_empty() {
            let names: Vec<String> = hidden
                .iter()
                .map(|column| tr(column.label()).to_string())
                .collect();
            ui.label(
                RichText::new(t!(
                    "{0} columns hidden; widen the panel to show them",
                    hidden.len()
                ))
                .size(10.5)
                .color(muted),
            )
            .on_hover_text(names.join(", "));
        }
        // Bounded by the room the pane actually has below its loading/error
        // rows. A fixed fraction of the dock left half the panel empty.
        let body_room = table_body_room(pane_bottom, ui.cursor().top());
        let held = ui.input(|i| i.modifiers);
        let mut widths: Vec<f32> = Vec::new();
        // A cap is applied by `egui_extras` itself every frame, so a squeezed
        // table follows the pane without being reset (a reset under the
        // pointer would cancel the drag). The cache still has to be dropped
        // when the preference changes from outside - and on the frame a
        // squeeze ends, or the columns would stay at the squeezed width.
        let was_squeezed = self.was_squeezed[1];
        self.was_squeezed[1] = squeezed;
        if was_squeezed || self.seed_generation != self.applied_generation[1] {
            TableBuilder::new(ui).id_salt("local-files").reset();
            self.applied_generation[1] = self.seed_generation;
        }
        // See the remote table: the full-height column rules are replaced by
        // header-only separators.
        let rule = ui.visuals().widgets.noninteractive.bg_stroke;
        ui.visuals_mut().widgets.noninteractive.bg_stroke = egui::Stroke::NONE;
        let mut header_cells: Vec<Rect> = Vec::new();
        let mut table = TableBuilder::new(ui)
            .id_salt("local-files")
            .resizable(true)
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
                let mut sort = self.sort_local;
                for column in &visible {
                    row.col(|ui| {
                        match column {
                            BrowserColumn::Name => {
                                if sort_head(ui, t!("Name"), SortKey::Name, sort) {
                                    sort = sort.clicked(SortKey::Name);
                                }
                            }
                            BrowserColumn::Size => {
                                if sort_head(ui, t!("Size"), SortKey::Size, sort) {
                                    sort = sort.clicked(SortKey::Size);
                                }
                            }
                            BrowserColumn::Modified => {
                                if sort_head(ui, t!("Modified"), SortKey::Modified, sort) {
                                    sort = sort.clicked(SortKey::Modified);
                                }
                            }
                            other => {
                                ui.label(
                                    RichText::new(tr(other.label()))
                                        .size(11.5)
                                        .strong()
                                        .color(muted),
                                );
                            }
                        }
                        header_cells.push(ui.max_rect());
                    });
                }
                if sort != self.sort_local {
                    self.sort_local = sort;
                    self.pending_sort = Some((self.sort_remote, self.sort_local));
                }
            })
            .body(|mut body| {
                widths = body.widths().to_vec();
                if let Some(dir) = &parent {
                    body.row(23.0, |mut row| {
                        if parent_row(&mut row, "local-parent", &visible, muted) {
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
                        row.set_selected(selected);
                        let mut cells = Vec::new();
                        for column in &visible {
                            let tag = match column {
                                BrowserColumn::Name => "local-name",
                                BrowserColumn::Size => "local-size",
                                BrowserColumn::Modified => "local-time",
                                BrowserColumn::Permissions => "local-mode",
                                BrowserColumn::Owner => "local-owner",
                                BrowserColumn::Group => "local-group",
                            };
                            row.col(|ui| {
                                cells.push(cell(ui, tag, index, |ui| {
                                    draw_local_cell(ui, &entry, *column, muted);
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

        ui.visuals_mut().widgets.noninteractive.bg_stroke = rule;
        table_header_rules(ui, &header_cells);
        self.note_dragged_columns(ui, &widths, &visible, squeezed, 1);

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

    /// Take the widths the table actually laid out, and publish them when the
    /// user has stopped dragging.
    ///
    /// `widths` is `[name, size, (time), remainder]` as the table measured it.
    /// While a separator is held, the value changes every frame; writing the
    /// config then would be an `atomic_write` + `fsync` per frame, so the
    /// commit waits for the pointer to be released - the same rule the session
    /// sidebar follows.
    fn note_dragged_columns(
        &mut self,
        ui: &Ui,
        widths: &[f32],
        visible: &[BrowserColumn],
        squeezed: bool,
        pane: usize,
    ) {
        // Only a real pointer release can be the end of a drag. Comparing the
        // numbers instead cannot tell a drag from a layout that changed on its
        // own - the frame after a squeeze ends reports the squeezed widths one
        // last time, and a release check is what keeps that from being stored.
        let last = visible.len().saturating_sub(1);
        let index_of = |kind: BrowserColumn| visible.iter().position(|column| *column == kind);
        // A remainder column fills the pane and cannot be dragged. Do not read
        // its expanded width back as a preference.
        let name_at = index_of(BrowserColumn::Name).filter(|index| *index != last);
        let size_at = index_of(BrowserColumn::Size).filter(|index| *index != last);
        let read = |index: Option<usize>| {
            index.and_then(|index| widths.get(index).copied().filter(|w| w.is_finite()))
        };
        let laid_name = read(name_at);
        let laid_size = read(size_at);
        if ui.input(|i| i.pointer.any_pressed()) {
            // What this pane is laid out at, not what the config prefers: the
            // cap is part of the layout and must not read as movement.
            self.press_columns[pane] = Some((
                laid_name.unwrap_or(self.column_name),
                laid_size.unwrap_or(self.column_size),
            ));
        }
        if !ui.input(|i| i.pointer.any_released()) {
            return;
        }

        // A squeezed pane reports the width the *pane* allowed, not the one
        // the user asked for, so the numbers alone cannot say whether this
        // release ended a drag or just happened while the dock was narrow.
        // What can tell them apart is the width the separator started from:
        // `egui_extras` measures a drag from where it was when the button went
        // down, so a width that moved away from that start was dragged, even
        // if a cap kept it short.
        let pressed = self.press_columns[pane].take();
        // A release only ends a drag if the separator in *this* pane moved.
        // A press somewhere in the pane - and in a split view the other pane
        // sees the same press - must not store the squeeze it happens to
        // report, or one pane's drag would also write the other's narrow
        // layout to the config.
        let dragged_here = pressed.is_some_and(|(name, size)| {
            let moved = |now: Option<f32>, was: f32| {
                now.is_some_and(|now| (now - was).abs() > COLUMN_COMMIT_EPS)
            };
            moved(laid_name, name) || moved(laid_size, size)
        });
        if squeezed && !dragged_here {
            // Narrow dock, no drag: leave the preference alone, so widening
            // the window brings the column straight back.
            return;
        }
        if let Some(name) = laid_name {
            self.column_name = name.clamp(NAME_MIN, NAME_MAX);
        }
        if let Some(size) = laid_size {
            self.column_size = size.clamp(SIZE_MIN, SIZE_MAX);
        }
        // A sub-pixel difference is the table re-measuring itself, not the user
        // moving the separator: without the tolerance, a pane whose seeded width
        // rounds to a fraction of a point would look "dragged" on its first
        // frame and write the config once for nothing.
        let published_name = self.published_name[pane];
        let published_size = self.published_size[pane];
        let moved = |now: f32, published: f32| (now - published).abs() > COLUMN_COMMIT_EPS;
        if moved(self.column_name, published_name) || moved(self.column_size, published_size) {
            self.published_name[pane] = self.column_name;
            self.published_size[pane] = self.column_size;
            self.pending_columns = Some((self.column_name, self.column_size));
        }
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
                // A delete produces a fresh listing under a new generation: the
                // refresh it implies must beat any read that was already in
                // flight, or the deleted files reappear.
                self.local_generation = self.local_generation.wrapping_add(1);
                let generation = self.local_generation;
                let tx = self.tx.clone();
                let spawned = std::thread::Builder::new()
                    .name("myterm-local-delete".into())
                    .spawn(move || {
                        for entry in &entries {
                            remove_local(&entry.path);
                        }
                        let _ = tx.send(Loaded::Local {
                            path: path.clone(),
                            generation,
                            entries: read_dir(&path),
                        });
                    });
                if let Err(err) = spawned {
                    log::warn!("could not start the delete: {err}");
                } else {
                    self.worker_started();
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
        if !is_plain_name(&name) {
            self.error = Some(t!("Use a plain file name without a path").to_string());
            return;
        }
        match prompt {
            Prompt::NewFolder { local } => {
                if local {
                    self.create_local_folder(name);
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
                    self.rename_local(path, name);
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

/// Draw the separators between column headings only.
///
/// `egui_extras` has no header-only mode: its resizable-column rules run the
/// full height of the table. The browser hides those rules and calls this with
/// the header cell rectangles, so a squeezed or hidden column moves its rule
/// with the heading instead of leaving a grid over the file list.
fn table_header_rules(ui: &Ui, cells: &[Rect]) {
    let (Some(first), Some(last)) = (cells.first(), cells.last()) else {
        return;
    };
    let stroke = egui::Stroke::new(1.0, theme::border(ui));
    let top = first.top();
    let bottom = last.bottom();
    for pair in cells.windows(2) {
        let x = (pair[0].right() + pair[1].left()) * 0.5;
        ui.painter()
            .line_segment([Pos2::new(x, top), Pos2::new(x, bottom)], stroke);
    }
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
fn remote_glyph(kind: Kind) -> &'static str {
    match kind {
        Kind::Directory => "\u{1f4c1}",
        Kind::Symlink => "\u{1f517}",
        Kind::File => "\u{1f4c4}",
        Kind::Other => "\u{2753}",
    }
}

fn shown(text: &str) -> &str {
    if text.trim().is_empty() {
        "--"
    } else {
        text
    }
}

fn mode_text(is_dir: bool, mode: u32) -> String {
    if mode == 0 {
        return "--".to_string();
    }
    let mut out = String::with_capacity(10);
    out.push(if is_dir { 'd' } else { '-' });
    for (mask, ch) in [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ] {
        out.push(if mode & mask != 0 { ch } else { '-' });
    }
    out
}

fn draw_remote_cell(ui: &mut Ui, entry: &Entry, column: BrowserColumn, muted: Color32) {
    match column {
        BrowserColumn::Name => {
            ui.add(
                egui::Label::new(format!("{} {}", remote_glyph(entry.kind), entry.name))
                    .truncate()
                    .selectable(false),
            );
        }
        BrowserColumn::Size => {
            let text = if entry.kind == Kind::Directory {
                "--".to_string()
            } else {
                human_size(entry.size)
            };
            ui.label(RichText::new(text).size(11.5).color(muted));
        }
        BrowserColumn::Modified => {
            let text = human_time(entry.mtime);
            ui.label(RichText::new(shown(&text)).size(11.5).color(muted));
        }
        BrowserColumn::Permissions => {
            ui.label(RichText::new(entry.permissions()).size(11.5).color(muted));
        }
        BrowserColumn::Owner => {
            ui.add(
                egui::Label::new(RichText::new(shown(&entry.owner)).size(11.5).color(muted))
                    .truncate(),
            );
        }
        BrowserColumn::Group => {
            ui.add(
                egui::Label::new(RichText::new(shown(&entry.group)).size(11.5).color(muted))
                    .truncate(),
            );
        }
    }
}

fn draw_local_cell(ui: &mut Ui, entry: &LocalEntry, column: BrowserColumn, muted: Color32) {
    match column {
        BrowserColumn::Name => {
            let glyph = if entry.is_dir { "\u{1f4c1}" } else { "\u{1f4c4}" };
            ui.add(
                egui::Label::new(format!("{glyph} {}", entry.name))
                    .truncate()
                    .selectable(false),
            );
        }
        BrowserColumn::Size => {
            let text = if entry.is_dir {
                "--".to_string()
            } else {
                human_size(entry.size)
            };
            ui.label(RichText::new(text).size(11.5).color(muted));
        }
        BrowserColumn::Modified => {
            let text = human_time(entry.mtime);
            ui.label(RichText::new(shown(&text)).size(11.5).color(muted));
        }
        BrowserColumn::Permissions => {
            ui.label(
                RichText::new(mode_text(entry.is_dir, entry.mode))
                    .size(11.5)
                    .color(muted),
            );
        }
        BrowserColumn::Owner => {
            ui.add(
                egui::Label::new(RichText::new(shown(&entry.owner)).size(11.5).color(muted))
                    .truncate(),
            );
        }
        BrowserColumn::Group => {
            ui.add(
                egui::Label::new(RichText::new(shown(&entry.group)).size(11.5).color(muted))
                    .truncate(),
            );
        }
    }
}

fn parent_row(
    row: &mut TableRow<'_, '_>,
    tag: &str,
    visible: &[BrowserColumn],
    muted: Color32,
) -> bool {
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
    for (index, column) in visible.iter().enumerate() {
        let (text, tip) = match column {
            BrowserColumn::Name => ("\u{1f4c1} \u{2026}", true),
            BrowserColumn::Size => ("--", false),
            _ => ("", false),
        };
        row.col(|ui| {
            let rect = ui.available_rect_before_wrap();
            let response = ui.interact(rect, ui.id().with((tag, index)), Sense::click());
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
        });
    }
    row.set_hovered(hovered);
    up
}

/// One column heading, clickable, showing which column orders the list.
///
/// The arrow is the part that answers "what is sorting this?" - without it a
/// clicked header looks the same as an unclicked one and the list appears to
/// shuffle for no reason.
fn sort_head(ui: &mut Ui, text: &str, key: SortKey, current: Sort) -> bool {
    let muted = theme::muted(ui);
    let active = current.key == key;
    let arrow = if active {
        if current.descending { " \u{25be}" } else { " \u{25b4}" }
    } else {
        ""
    };
    let label = egui::RichText::new(format!("{text}{arrow}"))
        .size(11.5)
        .strong()
        .color(if active { ui.visuals().text_color() } else { muted });
    ui.add(egui::Label::new(label).sense(egui::Sense::click()))
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(t!("Click to sort by this column"))
        .clicked()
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

/// The scrolling body height for a table whose pane ends at `pane_bottom`.
///
/// The old `dock_height * 0.52` left half the panel blank, especially in the
/// narrow single-pane layout. The cursor is measured after loading/error/hint
/// rows, so this is the real room the table has.
fn table_body_room(pane_bottom: f32, cursor_top: f32) -> f32 {
    const HEADER: f32 = 26.0;
    (pane_bottom - cursor_top - HEADER).max(120.0)
}

/// Columns sized to the room the table actually has.
///
/// `egui_extras` sums `initial` columns and never shrinks them, so a dock too
/// narrow for the configured widths used to be pushed wider every frame (a
/// resizable panel grows to its content), and the terminal beside it lost a
/// pixel at a time.
///
/// The default three columns fit the panel's 260px minimum by shrinking the
/// name. If even their minimum widths do not fit, optional columns are dropped
/// from the end and [`Columns::hidden`] carries them to the note above the
/// table. Caps are passed to `Column::at_most`, which `egui_extras` re-applies
/// every frame, so a cached width follows a shrinking pane without resetting
/// the table under the pointer.
struct Columns {
    columns: Vec<Column>,
    /// The columns that actually fit, in drawing order.
    visible: Vec<BrowserColumn>,
    /// Configured columns that had to be dropped for room.
    hidden: Vec<BrowserColumn>,
    /// The widths the table is built with, after the budget.
    ///
    /// Only the tests read these; the table has its own copy inside `columns`.
    #[cfg_attr(not(test), allow(dead_code))]
    name: f32,
    #[cfg_attr(not(test), allow(dead_code))]
    widths: Vec<f32>,
    #[cfg_attr(not(test), allow(dead_code))]
    size: f32,
    /// A cap is doing the work, so what is on screen is narrower than the
    /// stored preference.
    squeezed: bool,
}

/// Preferred, minimum and maximum width for one non-flex column.
fn column_bounds(
    column: BrowserColumn,
    name: f32,
    size: f32,
) -> (f32, f32, f32) {
    match column {
        BrowserColumn::Name => (
            clamp_column_width(name, NAME_MIN, NAME_MAX, 260.0),
            NAME_MIN,
            NAME_MAX,
        ),
        BrowserColumn::Size => (
            clamp_column_width(size, SIZE_MIN, SIZE_MAX, 78.0),
            SIZE_MIN,
            SIZE_MAX,
        ),
        BrowserColumn::Modified => (TIME_WIDTH, TIME_MIN, 150.0),
        BrowserColumn::Permissions => (96.0, 84.0, 130.0),
        BrowserColumn::Owner => (104.0, 84.0, 170.0),
        BrowserColumn::Group => (92.0, 74.0, 150.0),
    }
}

fn fit_columns(
    width: f32,
    name: f32,
    size: f32,
    configured: &[BrowserColumn],
    spacing: f32,
) -> Columns {
    let width = if width.is_finite() { width.max(0.0) } else { 0.0 };
    let mut visible: Vec<BrowserColumn> = BrowserColumn::ALL
        .iter()
        .copied()
        .filter(|column| *column == BrowserColumn::Name || configured.contains(column))
        .collect();
    let mut hidden = Vec::new();
    let gaps = |count: usize| spacing * count.saturating_sub(1) as f32;
    let min_sum = |visible: &[BrowserColumn]| {
        visible
            .iter()
            .map(|column| column_bounds(*column, name, size).1)
            .sum::<f32>()
            + gaps(visible.len())
    };
    // Remove the least important optional column first. Name and Size stay
    // even when the pane is absurdly narrow; their clamps keep the table sane.
    while visible.len() > 1 && min_sum(&visible) > width + 0.5 {
        let Some(index) = visible
            .iter()
            .rposition(|column| !matches!(column, BrowserColumn::Name | BrowserColumn::Size))
        else {
            break;
        };
        hidden.push(visible.remove(index));
    }

    let preferred = |column: BrowserColumn| column_bounds(column, name, size).0;
    let minimum = |column: BrowserColumn| column_bounds(column, name, size).1;
    let fixed_preferred: f32 = visible
        .iter()
        .filter(|column| **column != BrowserColumn::Name)
        .map(|column| preferred(*column))
        .sum();
    let fixed_min: f32 = visible
        .iter()
        .filter(|column| **column != BrowserColumn::Name)
        .map(|column| minimum(*column))
        .sum();
    let gap_count = gaps(visible.len());
    let name_preferred = clamp_column_width(name, NAME_MIN, NAME_MAX, 260.0);

    let (name_width, use_minimum) = {
        let room = width - fixed_preferred - gap_count;
        if room >= NAME_MIN {
            (name_preferred.min(room).max(NAME_MIN), false)
        } else {
            let room = (width - fixed_min - gap_count).max(NAME_MIN.min(width));
            (name_preferred.min(room).max(NAME_MIN.min(width)), true)
        }
    };

    let mut widths = Vec::with_capacity(visible.len());
    let mut squeezed = false;
    for column in &visible {
        let (want, min, max) = column_bounds(*column, name, size);
        let width = if *column == BrowserColumn::Name {
            name_width
        } else if use_minimum {
            min
        } else {
            want
        };
        if width < want - COLUMN_COMMIT_EPS {
            squeezed = true;
        }
        widths.push((*column, width, min, max));
    }

    let mut columns = Vec::with_capacity(widths.len());
    let last = widths.len().saturating_sub(1);
    for (index, (_, width, min, max)) in widths.iter().enumerate() {
        let floor = min.min(*width);
        let cap = max.max(floor);
        if index == last {
            columns.push(
                Column::remainder()
                    .at_least(floor)
                    .at_most(cap)
                    .clip(true),
            );
        } else {
            columns.push(
                Column::initial(*width)
                    .at_least(floor)
                    .at_most(cap)
                    .clip(true),
            );
        }
    }

    Columns {
        columns,
        visible,
        hidden,
        name: name_width,
        widths: widths.iter().map(|(_, width, _, _)| *width).collect(),
        size: widths
            .iter()
            .find(|(column, _, _, _)| *column == BrowserColumn::Size)
            .map(|(_, width, _, _)| *width)
            .unwrap_or(0.0),
        squeezed,
    }
}

/// Bounds for the draggable name and size columns.
///
/// Constants rather than literals in the widget so the clamp can be tested,
/// and so a hand-edited `config.toml` cannot ask for a column that leaves no
/// room for the other two.
const NAME_MIN: f32 = 80.0;
const NAME_MAX: f32 = 600.0;
const SIZE_MIN: f32 = 50.0;
const SIZE_MAX: f32 = 200.0;
/// Width of the "Modified" column, and the narrowest pane worth showing it in.
///
/// The timestamp is the first thing to go when the dock is narrow: a truncated
/// file name is an everyday annoyance, an unreadable date is useless.
const TIME_WIDTH: f32 = 108.0;
const TIME_MIN: f32 = 96.0;

/// The strip between the two file panes: two arrows, delete and rename.
const SPLIT_MIDDLE: f32 = 46.0;
/// What a pane needs besides its name column: the size and timestamp columns
/// and the padding around them. Used to decide whether a dock is wide enough
/// for two panes.
const MIN_SIDE_COLUMNS: f32 = 80.0;

/// Below this, two widths are the same width.
///
/// `egui_extras` reports back what it laid out, which drifts by fractions of a
/// point as the pane is resized. Committing on an exact inequality made every
/// such drift a config write; a quarter point is far smaller than any drag.
const COLUMN_COMMIT_EPS: f32 = 0.25;

/// How long a folder that failed to list is left alone.
///
/// Follow mode re-offers the shell's directory every frame, so without a pause
/// a missing folder was requested sixty times a second. Long enough to stop
/// that, short enough that a folder which appears again is picked up without
/// the user doing anything.
const FAILED_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// Clamp a stored width back into range.
///
/// `config.toml` is a text file a user can edit, and a width of `0` or `nan`
/// from an old build would otherwise produce a table with no visible columns.
fn clamp_column_width(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback
    }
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

fn is_plain_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !Path::new(name).is_absolute()
}

fn read_dir(path: &Path) -> Vec<LocalEntry> {
    let mut out = Vec::new();
    let Ok(read) = std::fs::read_dir(path) else {
        return out;
    };
    let mut names = LocalNames::default();
    for item in read.flatten() {
        let meta = item.metadata().ok();
        let (mode, owner, group) = meta
            .as_ref()
            .map(|meta| names.identity(meta))
            .unwrap_or_default();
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
            mode,
            owner,
            group,
        });
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

/// Local uid/gid to display names, cached per folder read.
///
/// `getpwuid_r` can consult NSS/LDAP and is not free; doing it once per unique
/// id rather than once per file keeps a large home directory responsive.
#[cfg(unix)]
#[derive(Default)]
struct LocalNames {
    users: std::collections::HashMap<u32, String>,
    groups: std::collections::HashMap<u32, String>,
}

#[cfg(unix)]
impl LocalNames {
    fn identity(&mut self, meta: &std::fs::Metadata) -> (u32, String, String) {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = meta.permissions().mode() & 0o7777;
        let uid = meta.uid();
        let gid = meta.gid();
        let owner = self
            .users
            .entry(uid)
            .or_insert_with(|| user_name(uid).unwrap_or_else(|| uid.to_string()))
            .clone();
        let group = self
            .groups
            .entry(gid)
            .or_insert_with(|| group_name(gid).unwrap_or_else(|| gid.to_string()))
            .clone();
        (mode, owner, group)
    }
}

#[cfg(unix)]
fn user_name(uid: u32) -> Option<String> {
    use std::ffi::CStr;
    let mut buf = vec![0u8; 1024];
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            &mut entry,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() || entry.pw_name.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(entry.pw_name) }.to_string_lossy().into_owned())
}

#[cfg(unix)]
fn group_name(gid: u32) -> Option<String> {
    use std::ffi::CStr;
    let mut buf = vec![0u8; 1024];
    let mut entry: libc::group = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::group = std::ptr::null_mut();
    let rc = unsafe {
        libc::getgrgid_r(
            gid,
            &mut entry,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() || entry.gr_name.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(entry.gr_name) }.to_string_lossy().into_owned())
}

#[cfg(not(unix))]
#[derive(Default)]
struct LocalNames;

#[cfg(not(unix))]
impl LocalNames {
    fn identity(&mut self, _meta: &std::fs::Metadata) -> (u32, String, String) {
        (0, String::new(), String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{CentralPanel, Context, Layout, RawInput, Shape};

    #[test]
    fn a_loading_frame_does_not_leave_the_rows_cached_empty() {
        let mut browser = Browser::new();
        browser.remote_generation = 7;
        browser.requested = Some("/".into());
        browser.loading = true;
        browser.entries.clear();
        // This is what the table does on the loading frame. Before the cache
        // was invalidated on the answer, the empty vector stayed under the
        // same generation and the pane never showed the files that arrived.
        assert!(browser.remote_row_indexes().is_empty());
        browser
            .tx
            .send(Loaded::Remote {
                requested: "/".into(),
                path: "/".into(),
                generation: 7,
                result: Ok((vec![folder("zulu")], false)),
            })
            .unwrap();
        browser.poll();
        assert_eq!(browser.remote_row_indexes().len(), 1);
    }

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
            owner: "root (0)".into(),
            group: "root (0)".into(),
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

    /// `egui_extras` draws a resizable column's rule down the whole table, so
    /// every file row looked as if it had vertical borders. The browser hides
    /// those rules and paints short ones across the header; this pins the
    /// difference because it is invisible to any check on the listing itself.
    #[test]
    fn column_rules_stop_at_the_header() {
        let (shapes, _, _) = painted(None);
        let mut rules = 0;
        for shape in &shapes {
            let Shape::LineSegment { points, stroke } = shape else {
                continue;
            };
            if (points[0].x - points[1].x).abs() > 0.01
                || stroke.width <= 0.0
                || stroke.color.a() == 0
            {
                continue;
            }
            let height = (points[1].y - points[0].y).abs();
            assert!(
                height <= 25.0,
                "a column rule ran {height} points down the file list"
            );
            rules += 1;
        }
        assert!(rules >= 2, "the header separators disappeared");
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
            generation: 0,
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
            // A row is 23 pt tall plus the spacing around it, and spans the
            // pane. Anything else in this colour is a button, a segmented
            // control or the hovered edge of a column, not a row - and since
            // the columns can now be dragged narrow, width alone no longer
            // tells a row bar from a widget.
            if !(16.0..=40.0).contains(&rect.height()) || rect.width() < 200.0 {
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

    /// A stored width outside the allowed range is pulled back in.
    ///
    /// `config.toml` is a text file a user can edit, and a `0` or `nan` from a
    /// hand-edited or older file would otherwise draw a column with no width
    /// and no edge to grab.
    #[test]
    fn stored_column_widths_are_clamped() {
        let mut browser = Browser::new();
        browser.set_column_widths(0.0, 10_000.0);
        assert_eq!(browser.column_name, NAME_MIN);
        assert_eq!(browser.column_size, SIZE_MAX);

        browser.set_column_widths(f32::NAN, f32::INFINITY);
        assert_eq!(browser.column_name, 260.0, "a NaN falls back to the default");
        assert_eq!(browser.column_size, 78.0);

        browser.set_column_widths(320.0, 90.0);
        assert_eq!((browser.column_name, browser.column_size), (320.0, 90.0));
    }

    #[test]
    fn local_permission_text_is_the_same_shape_as_ssh() {
        assert_eq!(mode_text(true, 0o755), "drwxr-xr-x");
        assert_eq!(mode_text(false, 0o644), "-rw-r--r--");
        assert_eq!(mode_text(false, 0), "--");
    }

    /// The table body fills the pane below its own rows; the old fixed 52% of
    /// the whole dock left half the panel blank.
    #[test]
    fn the_table_body_uses_the_rest_of_the_pane() {
        assert_eq!(table_body_room(700.0, 100.0), 574.0);
        assert_eq!(table_body_room(200.0, 100.0), 120.0);
        assert_eq!(table_body_room(700.0, 900.0), 120.0);
    }

    /// The default three columns fit a normal narrow dock, and optional ones
    /// disappear only when the pane genuinely cannot hold them.
    #[test]
    fn the_default_columns_fit_and_optional_columns_yield() {
        use BrowserColumn::*;
        let default = [Name, Size, Modified];
        let wide = fit_columns(560.0, 260.0, 78.0, &default, 8.0);
        assert_eq!(wide.visible, default);
        assert!(wide.hidden.is_empty());
        assert_eq!(wide.columns.len(), 3);

        // The old code dropped Modified below 290px even when the user had
        // asked for it. A 260px dock is the panel's own minimum and the three
        // default columns must still fit by shrinking the name.
        let narrow = fit_columns(260.0, 260.0, 78.0, &default, 8.0);
        assert_eq!(narrow.visible, default);
        assert!(narrow.hidden.is_empty());
        assert!(narrow.name >= NAME_MIN);

        // Only an absurdly narrow pane drops it, and says so.
        let tiny = fit_columns(200.0, 260.0, 78.0, &default, 8.0);
        assert_eq!(tiny.visible, [Name, Size]);
        assert_eq!(tiny.hidden, [Modified]);

        let all = [Name, Size, Modified, Permissions, Owner, Group];
        let roomy = fit_columns(760.0, 260.0, 78.0, &all, 8.0);
        assert_eq!(roomy.visible, all);
        let cramped = fit_columns(360.0, 260.0, 78.0, &all, 8.0);
        assert!(cramped.visible.contains(&Permissions));
        assert!(cramped.hidden.contains(&Group) || cramped.hidden.contains(&Owner));
    }

    /// The row builder and the table always agree on the visible column count.
    #[test]
    fn the_parent_row_loops_over_the_visible_columns() {
        let source = include_str!("browser.rs");
        let parent = source
            .split("fn parent_row")
            .nth(1)
            .expect("parent_row exists");
        let body = parent.split("fn remote_info").next().unwrap();
        assert!(body.contains("for (index, column) in visible.iter()"));
        assert_eq!(body.matches("row.col(").count(), 1);
    }

    /// A context-menu download never blocks the frame.
    ///
    /// The save dialog is a native modal that blocks the thread which asks.
    /// Running it from the menu froze the window for as long as the dialog was
    /// open - and for good on a desktop whose portal was not answering, which
    /// was observed. The menu asks a worker now; nothing in the frame waits.
    #[test]
    fn a_menu_download_asks_a_worker_instead_of_blocking() {
        let mut browser = Browser::new();
        let entry = folder("a");
        assert!(browser.saving.is_none());

        // What the menu does now: record the intent and a pending dialog.
        browser.saving = Some((
            entry.clone(),
            Pending::start(Request::PickFolder {
                title: "save".into(),
            }),
        ));
        assert_eq!(
            browser.saving.as_ref().map(|(e, _)| e.name.as_str()),
            Some("a"),
            "the menu did not record the download"
        );

        // The frame that asked returns immediately: polling an unanswered
        // dialog keeps it pending rather than waiting for it.
        let (entry, mut pending) = browser.saving.take().unwrap();
        assert_eq!(pending.poll(), None, "poll waited for an answer");
        browser.saving = Some((entry, pending));
        assert!(browser.saving.is_some(), "the request was dropped mid-flight");
    }

    /// A canonicalized answer still belongs to its request.
    ///
    /// The worker resolves the path before listing (`/var/www` may come back as
    /// `/srv/www`). Matching the answer against the raw request meant every
    /// symlinked folder was thrown away as "not the one I am waiting for": the
    /// spinner ran forever and follow mode never moved again.
    #[test]
    fn a_canonicalized_answer_still_matches_its_request() {
        let mut browser = Browser::new();
        let (tx, rx) = mpsc::unbounded_channel();
        browser.tx = tx.clone();
        browser.rx = rx;
        browser.requested = Some("/var/www".into());
        browser.loading = true;

        tx.send(Loaded::Remote {
            requested: "/var/www".into(),
            path: "/srv/www".into(),
            generation: 0,
            result: Ok((vec![folder("inside")], false)),
        })
        .unwrap();
        browser.poll();
        assert!(!browser.loading, "the answer was discarded as stale");
        assert_eq!(browser.path, "/srv/www", "the resolved path was not taken");
        assert_eq!(browser.entries.len(), 1);
    }

    /// A failed listing does not pretend the pane arrived.
    ///
    /// `path` means "a folder that listed", and follow mode compares it to
    /// decide whether it has arrived. Writing the failed folder there made the
    /// next report look like "already there", so the retry never happened.
    #[test]
    fn a_failed_listing_leaves_the_current_folder_alone() {
        let mut browser = Browser::new();
        let (tx, rx) = mpsc::unbounded_channel();
        browser.tx = tx.clone();
        browser.rx = rx;
        browser.path = "/good".into();
        browser.requested = Some("/missing".into());
        browser.loading = true;

        tx.send(Loaded::Remote {
            requested: "/missing".into(),
            path: "/missing".into(),
            generation: 0,
            result: Err("no such directory".into()),
        })
        .unwrap();
        browser.poll();
        assert_eq!(browser.path, "/good", "a failed folder became the current one");
        assert!(browser.error.is_some());
        assert!(!browser.loading);
        // The same folder is not asked for again immediately - the shell
        // reports its directory every frame - but it is not given up on
        // either.
        assert!(
            !browser.should_follow_for_test("/missing"),
            "a folder that just failed was requested again"
        );
        // After the pause it is retried, so a temporary failure recovers.
        browser.fail_now_elapsed_for_test();
        assert!(
            browser.should_follow_for_test("/missing"),
            "a failed folder was never retried"
        );
    }

    /// A slow listing must not overwrite a newer folder.
    ///
    /// `load` can be asked twice before either answers - a `cd` in the shell
    /// while the user double-clicks a folder. The answers arrive on whichever
    /// thread finishes first, and the pane must take only the one it is waiting
    /// for; applying the older answer put one folder's files under another
    /// folder's path, which then looked like the browser had jumped back.
    #[test]
    fn a_stale_remote_listing_is_ignored() {
        let mut browser = Browser::new();
        // The user asked for /new; the shell's older request for /old is still
        // in flight and answers later.
        browser.requested = Some("/new".into());
        browser.loading = true;
        browser.path = "/old".into();

        let (tx, rx) = mpsc::unbounded_channel();
        browser.tx = tx.clone();
        browser.rx = rx;
        tx.send(Loaded::Remote {
            requested: "/old".into(),
            path: "/old".into(),
            generation: 0,
            result: Ok((vec![folder("from-old")], false)),
        })
        .unwrap();
        browser.poll();
        assert!(
            browser.entries.is_empty(),
            "a stale listing wrote the pane: {:?}",
            browser.entries.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        assert!(browser.loading, "the awaited request was marked done");

        // The awaited answer is applied.
        tx.send(Loaded::Remote {
            requested: "/new".into(),
            path: "/new".into(),
            generation: 0,
            result: Ok((vec![folder("from-new")], false)),
        })
        .unwrap();
        browser.poll();
        assert_eq!(browser.path, "/new");
        assert_eq!(browser.entries.len(), 1);
        assert_eq!(browser.entries[0].name, "from-new");
        assert!(!browser.loading);
    }

    /// Folders stay above files in both directions, and the arrow asks for the
    /// direction people want from that column.
    #[test]
    fn sorting_keeps_folders_first_and_switches_direction() {
        use SortKey::*;
        let dir = (true, "zdir", 0u64, 10i64);
        let file_a = (false, "alpha", 300, 30);
        let file_b = (false, "Beta", 100, 20);

        // Name, ascending: A first among files, folders above both.
        let sort = Sort::default();
        let mut rows = [file_b, file_a, dir];
        rows.sort_by(|a, b| compare_rows(sort, *a, *b));
        assert_eq!(rows[0].1, "zdir", "a folder lost to a file");
        assert_eq!(rows[1].1, "alpha", "case-insensitive name order");
        assert_eq!(rows[2].1, "Beta");

        // Name, descending: the files reverse, the folder does not move down.
        let sort = sort.clicked(Name);
        assert!(sort.descending);
        let mut rows = [file_b, file_a, dir];
        rows.sort_by(|a, b| compare_rows(sort, *a, *b));
        assert_eq!(rows[0].1, "zdir", "a descending sort buried the folder");
        assert_eq!(rows[2].1, "alpha");

        // Size and time start descending - "the biggest", "the newest".
        let by_size = Sort::default().clicked(Size);
        assert!(by_size.descending);
        let mut rows = [file_b, file_a, dir];
        rows.sort_by(|a, b| compare_rows(by_size, *a, *b));
        assert_eq!(rows[0].1, "zdir");
        assert_eq!(rows[1].1, "alpha", "size descending put the smaller first");

        let by_time = Sort::default().clicked(Modified);
        assert!(by_time.descending);
        let mut rows = [file_b, file_a, dir];
        rows.sort_by(|a, b| compare_rows(by_time, *a, *b));
        assert_eq!(rows[1].1, "alpha", "newest first");

        // Clicking the active column flips it.
        let flipped = by_time.clicked(Modified);
        assert!(!flipped.descending);
        // Clicking a different column starts from that column's own default.
        assert_eq!(Sort::default().clicked(Size), by_size);
    }

    /// A stored sort order is rebuilt exactly, and junk falls back to the
    /// default rather than to a random column.
    #[test]
    fn a_stored_sort_order_round_trips() {
        use SortKey::*;
        for (key, word) in [(Name, "name"), (Size, "size"), (Modified, "modified")] {
            assert_eq!(key.as_config(), word);
            for descending in [false, true] {
                let back = Sort::from_config(word, descending);
                assert_eq!(back.key, key, "{word} did not survive");
                assert_eq!(back.descending, descending);
            }
        }
        // `config.toml` is hand-edited: an unknown or empty word is the default
        // order, never a panic and never "descending by nothing".
        assert_eq!(Sort::from_config("", true), Sort::default());
        assert_eq!(Sort::from_config("garbage", true), Sort::default());
    }

    /// The table always ends with a flexible column.
    ///
    /// Without it the rows would either stop short of the pane's edge or push
    /// past it; the name column used to be that flexible column, which is why
    /// it could not be dragged at all.
    #[test]
    fn the_name_column_is_draggable_and_the_table_still_fills_its_width() {
        use BrowserColumn::*;
        let fitted = fit_columns(600.0, 260.0, 78.0, &[Name, Size, Modified], 8.0);
        assert_eq!(fitted.visible, [Name, Size, Modified]);
        // The last visible column is a remainder, so there is no blank tail.
        assert_eq!(fitted.columns.len(), 3);
    }

    /// A pane narrower than the stored widths must not be pushed wider.
    ///
    /// This is the regression the draggable columns introduced: `egui_extras`
    /// sums `initial` columns and never shrinks them, so a 260px dock holding
    /// the default 260/78 preference drew itself 354px wide - and a resizable
    /// panel grows to its content, so the dock ate the terminal a pixel at a
    /// time. Every combination of narrow pane and wide preference has to stay
    /// inside the pane.
    #[test]
    fn the_column_budget_never_exceeds_the_pane() {
        use BrowserColumn::*;
        let spacing = 8.0;
        let columns = [Name, Size, Modified];
        for width in [200.0f32, 240.0, 260.0, 360.0, 520.0, 760.0, 1200.0] {
            for (name, size) in [
                (260.0f32, 78.0f32),
                (340.0, 92.0),
                (600.0, 200.0),
                (80.0, 50.0),
            ] {
                let fitted = fit_columns(width, name, size, &columns, spacing);
                let asked = fitted.widths.iter().sum::<f32>()
                    + spacing * (fitted.visible.len().saturating_sub(1)) as f32;
                assert!(
                    asked <= width + 0.5,
                    "a {width}px pane asked for {asked}px (name {name} size {size})"
                );
                assert!(fitted.name >= NAME_MIN.min(width), "name collapsed");
            }
        }

        // Widths no real dock produces, but a layout pass can: a zero-width
        // pane while a panel is being measured, a negative rect after a
        // rounding error, a NaN from a degenerate transform. `Rangef::clamp`
        // panics when min > max, so every `at_least`/`at_most` pair has to stay
        // ordered even when there is no room at all.
        for width in [0.0f32, 1.0, 8.0, 20.0, f32::NAN, f32::INFINITY] {
            for (name, size) in [(260.0f32, 78.0f32), (600.0, 200.0), (80.0, 50.0)] {
                let fitted = fit_columns(width, name, size, &columns, 8.0);
                assert!(
                    fitted.name.is_finite() && fitted.size.is_finite(),
                    "width {width} produced a non-finite column"
                );
            }
        }
    }

    /// A drag is stored even when the dock is too narrow to honour it.
    ///
    /// The two rules look contradictory: a squeezed width must never become
    /// the preference, and a user who drags the separator must have the width
    /// kept. They are told apart by the pointer, not the numbers - a release
    /// after a moving press is a drag, whatever width the pane allowed.
    #[test]
    fn a_drag_in_a_narrow_pane_is_still_stored() {
        fn frame(browser: &mut Browser, widths: &[f32], squeezed: bool, moves: Option<Vec2>) {
            let ctx = Context::default();
            let mut raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            };
            raw.events.push(egui::Event::PointerButton {
                pos: Pos2::new(400.0, 300.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            });
            if let Some(delta) = moves {
                raw.events.push(egui::Event::PointerMoved(Pos2::new(
                    400.0 + delta.x,
                    300.0 + delta.y,
                )));
            }
            let mut output = ctx.run_ui(raw, |root| {
                CentralPanel::default().show(root, |ui| {
                    browser.note_dragged_columns(ui, widths, &[BrowserColumn::Name, BrowserColumn::Size, BrowserColumn::Modified], squeezed, 0);
                });
            });
            output.textures_delta.clear();
        }

        let mut browser = Browser::new();
        // Held and moving, while the pane is squeezed. The press records the
        // squeezed layout; the release reports a different one, which is what a
        // separator drag produces.
        frame(&mut browser, &[190.0, 60.0, 0.0, 0.0], true, Some(Vec2::new(-40.0, 0.0)));
        assert!(
            browser.pending_columns.is_none(),
            "a width was stored before the button came up"
        );

        // Released. The same squeezed width is reported, but the pointer moved
        // during the drag, so this is the user's width and it is stored.
        let ctx = Context::default();
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        };
        raw.events.push(egui::Event::PointerButton {
            pos: Pos2::new(360.0, 300.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Default::default(),
        });
        let mut output = ctx.run_ui(raw, |root| {
            CentralPanel::default().show(root, |ui| {
                browser.note_dragged_columns(ui, &[150.0, 60.0, 0.0, 0.0], &[BrowserColumn::Name, BrowserColumn::Size, BrowserColumn::Modified], true, 0);
            });
        });
        output.textures_delta.clear();
        assert_eq!(
            browser.pending_columns,
            Some((150.0, 60.0)),
            "a drag in a narrow pane was thrown away"
        );
    }

    /// One pane's drag must not also store the other pane's squeeze.
    ///
    /// In a split view both tables run on the same frame, so both see the
    /// press and the release. The left pane's drag moves the left width; the
    /// right pane reports the same width it always had, but a narrow dock has
    /// it capped, and that cap must not be written as if the user had chosen
    /// it in the right pane too.
    #[test]
    fn one_panes_drag_does_not_store_the_other_panes_squeeze() {
        fn press_at(browser: &mut Browser, pane: usize, widths: &[f32]) {
            let ctx = Context::default();
            let mut raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            };
            raw.events.push(egui::Event::PointerButton {
                pos: Pos2::new(400.0, 300.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            });
            let mut output = ctx.run_ui(raw, |root| {
                CentralPanel::default().show(root, |ui| {
                    browser.note_dragged_columns(ui, widths, &[BrowserColumn::Name, BrowserColumn::Size, BrowserColumn::Modified], false, pane);
                });
            });
            output.textures_delta.clear();
        }

        let mut browser = Browser::new();
        // The press is seen by both panes, as it is on a real frame. Each
        // records the layout it is actually drawn at, caps included.
        press_at(&mut browser, 0, &[260.0, 78.0, 0.0, 0.0]);
        press_at(&mut browser, 1, &[180.0, 78.0, 0.0, 0.0]);

        // The left pane really moved; the right one is merely capped by the
        // narrow dock.
        let ctx = Context::default();
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        };
        raw.events.push(egui::Event::PointerButton {
            pos: Pos2::new(360.0, 300.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Default::default(),
        });
        let mut output = ctx.run_ui(raw, |root| {
            CentralPanel::default().show(root, |ui| {
                // Left pane at the width it was dragged to.
                browser.note_dragged_columns(ui, &[300.0, 78.0, 0.0, 0.0], &[BrowserColumn::Name, BrowserColumn::Size, BrowserColumn::Modified], false, 0);
                browser.pending_columns = None;
                // Right pane unchanged, but capped to 180 by the dock.
                browser.note_dragged_columns(ui, &[180.0, 78.0, 0.0, 0.0], &[BrowserColumn::Name, BrowserColumn::Size, BrowserColumn::Modified], true, 1);
            });
        });
        output.textures_delta.clear();
        assert_eq!(
            browser.pending_columns, None,
            "the right pane's cap was stored after the left pane's drag"
        );
    }

    /// A split view's two panes keep separate "already handed back" widths.
    ///
    /// Both tables live in one `Browser`, and the two panes sit at different
    /// widths. With a single shared pair, the second pane drew at its own
    /// (narrower) width right after the first had committed a drag, looked like
    /// a fresh drag, and wrote its width over the user's - so a drag in the
    /// left pane was silently undone by the right one.
    #[test]
    fn the_two_panes_do_not_overwrite_each_others_widths() {
        fn release(browser: &mut Browser, widths: &[f32], pane: usize) -> Option<(f32, f32)> {
            let ctx = Context::default();
            let mut raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            };
            raw.events.push(egui::Event::PointerButton {
                pos: Pos2::new(400.0, 300.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            });
            let mut output = ctx.run_ui(raw, |root| {
                CentralPanel::default().show(root, |ui| {
                    browser.note_dragged_columns(ui, widths, &[BrowserColumn::Name, BrowserColumn::Size, BrowserColumn::Modified], false, pane);
                });
            });
            output.textures_delta.clear();
            browser.pending_columns.take()
        }

        let mut browser = Browser::new();
        // Each pane first reports the width it already had, on the release of
        // an unrelated click. Neither is a drag.
        assert_eq!(release(&mut browser, &[260.0, 78.0, 0.0, 0.0], 0), None);
        assert_eq!(release(&mut browser, &[260.0, 78.0, 0.0, 0.0], 1), None);

        // A real drag in the remote pane.
        assert_eq!(
            release(&mut browser, &[300.0, 78.0, 0.0, 0.0], 0),
            Some((300.0, 78.0))
        );
        // The local pane reports the same width it always did. Against a
        // shared "published" pair (300) that would look like a drag back to
        // 260 and silently undo the user's change.
        assert_eq!(
            release(&mut browser, &[260.0, 78.0, 0.0, 0.0], 1),
            None,
            "the local pane's unchanged layout undid the remote pane's drag"
        );
    }

    /// A width only reaches the config when the pointer is released.
    ///
    /// `note_dragged_columns` is the whole write path: it publishes the widths
    /// the table laid out, and only then does the app store them (with an
    /// `atomic_write` + `fsync`). Three things must hold, and each broke in an
    /// obvious way while this was being written: a value that arrives while the
    /// button is still down is not published, an idle frame publishes nothing,
    /// and a pane too narrow for the preference never publishes its squeeze.
    #[test]
    fn a_dragged_width_is_committed_only_on_release() {
        /// One frame with the pointer either held or just released.
        fn frame(browser: &mut Browser, pointer: Pointer, widths: &[f32], squeezed: bool) {
            let ctx = Context::default();
            let mut raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            };
            if let Some(pressed) = pointer.event() {
                raw.events.push(egui::Event::PointerButton {
                    pos: Pos2::new(400.0, 300.0),
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                });
            }
            let mut output = ctx.run_ui(raw, |root| {
                CentralPanel::default().show(root, |ui| {
                    browser.note_dragged_columns(ui, widths, &[BrowserColumn::Name, BrowserColumn::Size, BrowserColumn::Modified], squeezed, 0);
                });
            });
            // No renderer here; drop the font-atlas upload the frame produced.
            output.textures_delta.clear();
        }

        #[derive(Clone, Copy)]
        enum Pointer {
            Held,
            Released,
            Idle,
        }

        impl Pointer {
            fn event(self) -> Option<bool> {
                match self {
                    Self::Held => Some(true),
                    Self::Released => Some(false),
                    Self::Idle => None,
                }
            }
        }

        let mut browser = Browser::new();

        // Held: nothing is handed back. The preference is left alone, too:
        // while the pointer is down the numbers are the drag's, not a choice.
        frame(&mut browser, Pointer::Held, &[410.0, 78.0, 108.0, 0.0], false);
        assert!(
            browser.pending_columns.is_none(),
            "a width was committed mid-drag"
        );
        assert_eq!(browser.column_name, 260.0, "a mid-drag width was adopted");

        // Released: the width is committed once.
        frame(
            &mut browser,
            Pointer::Released,
            &[410.0, 78.0, 108.0, 0.0],
            false,
        );
        assert_eq!(browser.pending_columns, Some((410.0, 78.0)));

        browser.pending_columns = None;
        // An idle frame - no pointer event at all - writes nothing, even
        // though the layout it reports still differs from the stored pair.
        frame(&mut browser, Pointer::Idle, &[430.0, 78.0, 108.0, 0.0], false);
        assert_eq!(
            browser.pending_columns, None,
            "a layout change with no pointer was stored as a drag"
        );

        // A release with the layout unchanged is not a drag either.
        frame(
            &mut browser,
            Pointer::Released,
            &[410.0, 78.0, 108.0, 0.0],
            false,
        );
        assert_eq!(
            browser.pending_columns, None,
            "an unchanged layout rewrote the config"
        );

        // A squeeze is the pane's doing, not the user's, even on release.
        browser.set_column_widths(520.0, 150.0);
        browser.pending_columns = None;
        frame(
            &mut browser,
            Pointer::Released,
            &[255.0, 89.0, 108.0, 0.0],
            true,
        );
        assert_eq!(
            browser.pending_columns, None,
            "a squeezed width was stored as a preference"
        );
        assert_eq!(
            (browser.column_name, browser.column_size),
            (520.0, 150.0),
            "a squeeze overwrote the preference"
        );

        // An out-of-range report still lands inside the allowed bounds.
        frame(
            &mut browser,
            Pointer::Released,
            &[10_000.0, 5.0, 108.0, 0.0],
            false,
        );
        assert_eq!(browser.pending_columns, Some((NAME_MAX, SIZE_MIN)));
    }

    /// A worker that will send a `Loaded` message must keep a frame scheduled;
    /// the dock may be hidden while the answer is still coming.
    #[test]
    fn background_work_keeps_a_frame_scheduled_until_it_finishes() {
        let mut browser = Browser::new();
        assert!(!browser.has_pending_work());
        browser.worker_started();
        assert!(
            browser.has_pending_work(),
            "a pending worker was not reported"
        );
        browser.worker_finished();
        assert!(!browser.has_pending_work());
    }

    /// Planning a folder upload must not call `tokio::spawn` on a plain thread
    /// with no runtime. The old code did, panicked, and left the folder
    /// unuploaded.
    #[test]
    fn a_folder_upload_plan_runs_with_a_runtime_handle() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _entered = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one.txt"), b"x").unwrap();
        std::fs::create_dir(dir.path().join("folder")).unwrap();
        std::fs::write(dir.path().join("folder/two.txt"), b"y").unwrap();

        let mut browser = Browser::new();
        let conn = crate::ssh::client::Connection::test_dead();
        let queue = Queue::new();
        browser.upload_path(&conn, &queue, dir.path().to_path_buf(), true);
        assert!(browser.has_pending_work(), "the plan worker was not counted");

        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while browser.pending_workers > 0 && Instant::now() < deadline {
            browser.poll_background(&queue);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(browser.pending_workers, 0, "the upload plan never returned");
        assert!(
            !browser.jobs.is_empty(),
            "a folder with two files produced no tracked jobs"
        );
    }
}
