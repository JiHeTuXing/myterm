//! The `eframe::App` shell: tabs, sidebar, modals and the tokio runtime.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use egui::epaint;
use egui::{
    Align2, Color32, Context, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily,
    FontId, FontTweak, Margin, Pos2, Rect, Response, RichText, Sense, StrokeKind, Ui, Vec2,
};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::config::{Palette, Protocol, Session, Store};
use crate::i18n::{self, Lang};
use crate::ssh::client::{
    Challenge, ConnectOptions, Connection, Prompter, Reply, Request, TermEvent, TermSink,
};
use crate::ssh::monitor::{Monitor, ServerInfo, DEFAULT_INTERVAL};
use crate::ssh::transfer::Queue;
use crate::ssh::Backend;
pub use crate::startup::Startup;
use crate::terminal::Emulator;
use crate::ui::browser::Browser;
use crate::ui::caption;
use crate::ui::dialogs::{self, ChallengeBuffer};
use crate::ui::send_bar;
use crate::ui::sidebar::{self, Sidebar};
use crate::ui::terminal::{self as term_widget, Grid, Style as TermStyle};
use crate::ui::theme;
use crate::util::{human_rate, human_size, human_uptime};
use crate::{t, tl};

/// Width of the grab bar between two views of a split tab, in points.
const DIVIDER: f32 = 6.0;

/// The most views one tab may be split into.
///
/// Each view costs a shell, an emulator and its scrollback, and every split
/// halves the room the others have; past this many there is nothing left to
/// read. The restore path enforces the same number, so a layout file cannot
/// come back with more than a session could have grown to.
const MOST_VIEWS: usize = 8;

/// How far a tab has got.
#[derive(Clone, Debug)]
pub enum Status {
    Connecting,
    Running,
    /// Restored from the previous session and waiting for the user: the tab is
    /// on screen with its session's settings, but nothing has been dialled.
    Idle,
    Closed(Option<u32>),
    Failed(String),
}

impl Status {
    fn label(&self) -> String {
        match self {
            Status::Connecting => t!("connecting...").into(),
            Status::Running => t!("connected").into(),
            Status::Idle => t!("not connected").into(),
            Status::Closed(None) => t!("closed").into(),
            Status::Closed(Some(code)) => t!("exit code {0}", code),
            Status::Failed(err) => err.clone(),
        }
    }

    fn is_live(&self) -> bool {
        matches!(self, Status::Connecting | Status::Running)
    }
}

/// What a tab shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TabKind {
    /// An interactive shell (SSH or local).
    Terminal,
    /// A standalone SFTP browser.
    Sftp,
    /// An SCP transfer session.
    Scp,
}

/// One view of a tab: a terminal of its own, or the status holder of a
/// standalone SFTP / SCP tab.
///
/// A tab starts with one view and gains another every time the user splits it.
/// Each view has its own screen, scrollback and shell channel, so two views of
/// one session are two independent shells on the same connection.
pub struct Pane {
    /// Stable identity for panel ids and focus, independent of list order.
    pub uid: u64,
    /// The daemon session this local view belongs to. Stable across a UI
    /// restart, because it is saved in the window layout.
    daemon_id: String,
    /// Whether the view is on screen. A hidden pane drains its output less
    /// often and does not ask for a frame for every chunk.
    visible: Arc<std::sync::atomic::AtomicBool>,
    /// Cleared when the pane is dropped, so a worker still attaching to a
    /// local shell can close what it created instead of installing it into a
    /// pane nobody owns.
    alive: Arc<std::sync::atomic::AtomicBool>,
    /// Bumped on every start/reconnect. A worker installs its backend only if
    /// this still holds the token it was given.
    generation: Arc<std::sync::atomic::AtomicU64>,
    /// Generation of the backend currently in the slot. A newer worker may
    /// replace an older one; an older worker may not replace a newer one.
    backend_token: Arc<std::sync::atomic::AtomicU64>,
    /// A daemon session created for this view still owes its startup script.
    /// If the first attach is replaced while it is still cold-starting, the
    /// next worker must send it instead of assuming `created == false` means
    /// the script already ran.
    startup_script_owed: Arc<std::sync::atomic::AtomicBool>,
    pub emu: Arc<Mutex<Emulator>>,
    pub backend: Arc<Mutex<Option<Backend>>>,
    /// Input typed before an asynchronous local backend finished attaching.
    /// The terminal widget appends here while `backend` is None; install
    /// flushes it into the new shell.
    pending_input: Arc<Mutex<Vec<u8>>>,
    pub status: Arc<Mutex<Status>>,
    pub view: term_widget::State,
    /// Shell output waiting for the UI to feed the emulator. Bounded: a
    /// reader that outruns a frame waits, which is the backpressure.
    term_rx: Option<tokio::sync::mpsc::Receiver<TermEvent>>,
    pub bell_seen: u64,
    /// The directory learned by probing `/proc` over the connection - the
    /// no-server-configuration fallback for shells that never send OSC 7.
    pub probed_cwd: Option<String>,
    /// When `/proc` was last probed. The probe is one-shot: on follow
    /// activation and after a committed cd/pushd/popd, never a steady poll.
    pub probed_at: Option<std::time::Instant>,
    /// The in-flight probe, whose answer arrives on a later frame.
    probe_rx: Option<tokio::sync::mpsc::UnboundedReceiver<Option<String>>>,
    /// Worker behind `probe_rx`, aborted if the view loses focus or closes.
    probe_abort: Option<tokio::task::AbortHandle>,
    /// Consecutive probes without a unique answer, and the next retry time.
    probe_failures: u32,
    probe_retry_at: Option<std::time::Instant>,
    /// A directory command was committed; wait for the shell's prompt before
    /// asking /proc. Cleared by a fresh OSC 7 report.
    cwd_check: Option<CwdCheck>,
    /// Prefer the /proc answer over an OSC 7 that has not changed since a
    /// directory command. Cleared as soon as OSC 7 reports a new directory.
    prefer_probe: bool,
    /// One initial lookup per follow activation / dock opening, but only when
    /// the shell has never sent OSC 7.
    follow_checked: bool,
    /// Force the next probe past the normal interval.
    force_probe: bool,
    /// A verification probe (follow activation) may fall back to a fresh
    /// OSC 7 report if /proc cannot answer. A probe after `cd` may not: that
    /// report is the suspect one.
    probe_fallback_osc7: bool,
    /// Last output and OSC 7 generations, for the quiet/newness tests.
    last_output_tick: u64,
    last_output_at: std::time::Instant,
    last_cwd_tick: u64,
    last_cwd_at: Option<std::time::Instant>,
    /// The view still has to be given a shell channel.
    wants_shell: bool,
}

/// A committed directory command waiting for its prompt.
#[derive(Clone, Copy)]
struct CwdCheck {
    at: std::time::Instant,
    output_tick: u64,
    cwd_tick: u64,
}

impl Pane {
    /// A fresh view on `session`, with the configured palette already applied.
    fn new(
        uid: u64,
        session: &Session,
        scrollback: usize,
        palette: &Palette,
        history: Arc<Mutex<crate::history::History>>,
        suggest: bool,
    ) -> Self {
        let mut emu = Emulator::new(session.rows.max(2), session.cols.max(2), scrollback);
        emu.set_palette_colors(palette.foreground, palette.background);
        let mut view = term_widget::State::default();
        view.history = Some(history);
        view.suggest = suggest;
        Self {
            uid,
            daemon_id: uuid::Uuid::new_v4().to_string(),
            visible: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            backend_token: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            startup_script_owed: Arc::new(std::sync::atomic::AtomicBool::new(
                !session.startup_script.trim().is_empty(),
            )),
            emu: Arc::new(Mutex::new(emu)),
            backend: Arc::new(Mutex::new(None)),
            pending_input: Arc::new(Mutex::new(Vec::new())),
            status: Arc::new(Mutex::new(Status::Connecting)),
            view,
            term_rx: None,
            bell_seen: 0,
            probed_cwd: None,
            probed_at: None,
            probe_rx: None,
            probe_abort: None,
            probe_failures: 0,
            probe_retry_at: None,
            cwd_check: None,
            prefer_probe: false,
            follow_checked: false,
            force_probe: false,
            probe_fallback_osc7: false,
            last_output_tick: 0,
            last_output_at: std::time::Instant::now(),
            last_cwd_tick: 0,
            last_cwd_at: None,
            // A shell tab - SSH or local - wants one. A transfer tab rides the
            // same transport but has nothing to type into, and asking for a
            // shell there would open a session nobody can see.
            //
            // Local was missing here, so a split of a local tab opened a view
            // whose `start_pane` returned immediately: blank, stuck on
            // "connecting", and its keystrokes dropped into no backend.
            wants_shell: matches!(session.protocol, Protocol::Ssh | Protocol::Local),
        }
    }

    /// Record that a directory-changing command was just committed.
    fn request_cwd_check(&mut self) {
        let (output_tick, cwd_tick) = {
            let emu = self.emu.lock().unwrap();
            (emu.output_tick, emu.cwd_tick)
        };
        self.cwd_check = Some(CwdCheck {
            at: std::time::Instant::now(),
            output_tick,
            cwd_tick,
        });
        self.prefer_probe = true;
        self.force_probe = false;
        self.probe_fallback_osc7 = false;
    }

    fn clear_probe(&mut self) {
        self.probe_rx = None;
        if let Some(abort) = self.probe_abort.take() {
            abort.abort();
        }
    }

    fn reset_probe_backoff(&mut self) {
        self.probe_failures = 0;
        self.probe_retry_at = None;
    }

    fn finish_probe(&mut self, answer: Option<String>) {
        self.probe_rx = None;
        self.probe_abort = None;
        if answer.is_some() {
            self.reset_probe_backoff();
            self.probed_cwd = answer;
        } else {
            self.probe_failures = self.probe_failures.saturating_add(1);
            self.probe_retry_at =
                Some(std::time::Instant::now() + probe_retry_delay(self.probe_failures));
            self.probed_cwd = None;
        }
    }
}

/// Backoff after a /proc probe that could not return a unique directory.
fn probe_retry_delay(failures: u32) -> std::time::Duration {
    let exponent = failures.saturating_sub(1).min(3);
    std::time::Duration::from_secs((5u64 << exponent).min(30))
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
        // A worker may have installed a backend after the tab's close loop
        // looked at this pane. Close whatever is here; the calls are
        // idempotent, so a backend the loop already closed is not signalled
        // twice.
        if let Ok(mut slot) = self.backend.lock() {
            if let Some(backend) = slot.take() {
                backend.close();
            }
        }
        if let Some(abort) = self.probe_abort.take() {
            abort.abort();
        }
    }
}

/// A leaf or an inner node of a tab's split tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Node {
    Pane(usize),
    Split(usize),
}

/// Two views side by side, or one above the other.
struct SplitNode {
    /// Stable identity, so a panel keeps its dragged size as siblings come
    /// and go.
    uid: u64,
    first: Node,
    second: Node,
    /// How much of the axis the first child takes, between 0 and 1.
    share: f32,
    /// Stacked top and bottom rather than placed left and right.
    stacked: bool,
}

/// Whether the split that put `pane` on screen is a stacked one.
///
/// `insert_split` appends one node per view above the first, in order, so the
/// split that created view `n` is `splits[n - 1]`. Reading the flag back from
/// there is what lets a top-and-bottom split come back as one instead of
/// turning into a side-by-side on every restart.
/// Whether the split that put `pane` on screen is a stacked one.
///
/// Looked up by the split's own child reference, not by position. `insert_split`
/// appends, so at first `splits[n-1]` is the split holding pane `n` - but
/// `remove_pane` uses `swap_remove` and shifts every later leaf index down, so
/// after the first close that correspondence is gone and the positional read
/// reported the wrong direction for every view past the hole.
fn split_is_stacked(splits: &[SplitNode], pane: usize) -> bool {
    let leaf = Node::Pane(pane);
    splits
        .iter()
        .find(|split| split.first == leaf || split.second == leaf)
        .is_some_and(|split| split.stacked)
}

/// One entry of the tab strip.
pub struct Tab {
    pub kind: TabKind,
    pub session: Session,
    /// The views this tab is made of; there is always at least one.
    pub panes: Vec<Pane>,
    splits: Vec<SplitNode>,
    root: Node,
    /// The view the keyboard, the menus and the status bar speak for.
    pub focused: usize,
    /// A name the user gave this tab, which wins over the session's own.
    title_override: Option<String>,
    /// Filled in by the connect task, read by the browser and the status bar.
    pub conn: Arc<Mutex<Option<Connection>>>,
    /// Set by the connect task when the transport could not be established,
    /// so views waiting for a shell can say what went wrong.
    connect_error: Arc<Mutex<Option<String>>>,
    /// Live server statistics for the status bar.
    pub monitor: Monitor,
    pub browser: Option<Browser>,
    pub show_browser: bool,
    /// Whether the session asked for the SFTP panel.
    ///
    /// `show_browser` is what is on screen; this is the session's preference,
    /// which is honoured once the tab is actually connected. Opening the panel
    /// on a tab that is still dialling would show an empty file list beside an
    /// empty terminal and leave the user to close it by hand.
    pub wants_browser: bool,
    /// Repeat what is typed in one view in every other view of the tab, so a
    /// command runs on all of them at once.
    pub broadcast: bool,
    /// The find bar, while it is open on this tab.
    pub find: Option<Find>,
    /// Whether the session list is on screen for this tab.
    ///
    /// Per tab rather than one setting for the window: a tab running something
    /// wide wants the whole width, and the tab next to it - a file browser
    /// session, say - still wants the list. Remembered with the tab, so
    /// switching back restores what that tab looked like.
    pub show_sidebar: bool,
    /// The highest visible-output counter this tab has already shown.
    ///
    /// A tab in the background keeps reading its shell, and the user has no way
    /// to know that the long build they started has printed something. The tab
    /// strip compares the view's counter with this one and marks the tab until
    /// it is looked at, which is what makes "switch away, come back when it is
    /// done" workable. Only changed visible text counts; title updates and
    /// cursor motions do not.
    seen_output: u64,
}

/// What the find bar is looking for, and which match it is standing on.
pub struct Find {
    pub needle: String,
    /// Where the most recent matches were found, newest first, capped by the
    /// terminal's `MAX_SEARCH_HITS`.
    hits: Vec<crate::terminal::SearchHit>,
    /// Index into `hits`, or `None` before anything was searched for.
    current: Option<usize>,
    /// The selected hit's stable line number and column, so new output does
    /// not move the selection to a different match.
    current_absolute: Option<(usize, u16)>,
    /// The text `hits` were computed for.
    for_needle: String,
    /// The emulator's output counter and size when `hits` were computed.
    /// New output moves every scrollback offset, so a cached hit list becomes
    /// stale even when the needle did not change.
    for_tick: u64,
    for_size: (u16, u16),
    /// When the last search ran, so a busy shell cannot force a full
    /// scrollback scan on every frame.
    scanned: std::time::Instant,
}

impl Find {
    fn new() -> Self {
        Self {
            needle: String::new(),
            hits: Vec::new(),
            current: None,
            current_absolute: None,
            for_needle: String::new(),
            for_tick: 0,
            for_size: (0, 0),
            scanned: std::time::Instant::now(),
        }
    }

    /// Re-run the search when the needle changed, and scroll to the match the
    /// user is standing on.
    ///
    /// Returns how many matches there are and which one is current, for the
    /// bar to show.
    fn refresh(&mut self, emu: &mut Emulator) -> (usize, Option<usize>) {
        let tick = emu.output_tick;
        let size = emu.size();
        let needle_changed = self.needle != self.for_needle;
        let content_changed = tick != self.for_tick || size != self.for_size;
        // A look at the whole scrollback is cheap enough when the needle
        // changes, but a shell printing continuously would otherwise make it
        // every frame. Four scans per second still notices new matches while
        // the user is looking at them.
        let due = needle_changed
            || (content_changed && self.scanned.elapsed() >= std::time::Duration::from_millis(250));
        if due {
            if self.needle.is_empty() {
                self.hits.clear();
                self.current = None;
                self.current_absolute = None;
            } else {
                self.hits = emu.search(&self.needle);
                let selected_absolute = if needle_changed {
                    None
                } else {
                    self.current_absolute
                };
                self.current = if self.hits.is_empty() {
                    None
                } else if let Some((absolute, col)) = selected_absolute {
                    // New output must not drag the user to a different match.
                    let index = self
                        .hits
                        .iter()
                        .position(|hit| hit.absolute == absolute && hit.col == col)
                        .or_else(|| {
                            self.hits
                                .iter()
                                .enumerate()
                                .min_by_key(|(_, hit)| hit.absolute.abs_diff(absolute))
                                .map(|(index, _)| index)
                        })
                        .unwrap_or(0);
                    Some(index)
                } else {
                    // The newest match is where the eye already is: the prompt.
                    Some(0)
                };
                self.current_absolute = self
                    .current
                    .and_then(|index| self.hits.get(index))
                    .map(|hit| (hit.absolute, hit.col));
            }
            self.for_needle = self.needle.clone();
            self.for_tick = tick;
            self.for_size = size;
            self.scanned = std::time::Instant::now();
        }
        if let Some(index) = self.current {
            if let Some(hit) = self.hits.get(index) {
                emu.scroll_to(hit.scrollback);
            }
        }
        (self.hits.len(), self.current)
    }

    /// Whether the hit list stopped at the terminal's per-search cap.
    fn hit_limit_reached(&self) -> bool {
        self.hits.len() >= crate::terminal::MAX_SEARCH_HITS
    }

    /// Walk to the next (or previous) match, wrapping around.
    fn step(&mut self, emu: &mut Emulator, forward: bool) {
        if self.hits.is_empty() {
            return;
        }
        let count = self.hits.len();
        let next = match self.current {
            Some(index) if forward => (index + count - 1) % count,
            Some(index) => (index + 1) % count,
            None => 0,
        };
        self.current = Some(next);
        self.current_absolute = self.hits.get(next).map(|hit| (hit.absolute, hit.col));
        if let Some(hit) = self.hits.get(next) {
            emu.scroll_to(hit.scrollback);
        }
    }
}

impl Tab {
    /// The name shown in the tab strip.
    ///
    /// A remote tab _is_ the session it was opened from, so the name the user
    /// gave it wins over whatever the shell reports about itself. A local
    /// shell has no saved name worth showing, so its tab follows the program
    /// running inside it.
    fn title(&self) -> String {
        if let Some(name) = &self.title_override {
            return name.clone();
        }
        if !self.session.protocol.is_remote() {
            let emu = self.pane().emu.lock().unwrap();
            if !emu.title.is_empty() {
                return emu.title.clone();
            }
        }
        self.session.title()
    }

    /// The view menus and shortcuts act on.
    ///
    /// A tab always has at least one view - `remove_pane` refuses to empty it
    /// and every close path that could goes through the tab instead - so the
    /// panic here would be a broken invariant rather than a user action. The
    /// explicit expect says so, instead of an index that wraps around.
    fn pane(&self) -> &Pane {
        let index = self.focused.min(self.panes.len().saturating_sub(1));
        self.panes
            .get(index)
            .expect("a tab must keep at least one view")
    }

    fn pane_mut(&mut self) -> &mut Pane {
        let index = self.focused.min(self.panes.len().saturating_sub(1));
        self.panes
            .get_mut(index)
            .expect("a tab must keep at least one view")
    }

    /// Follow mode is a property of the browser; a tab without one simply
    /// does not follow.
    fn follow_cwd_enabled(&self) -> bool {
        self.browser
            .as_ref()
            .is_some_and(|browser| browser.follow_cwd)
    }

    /// The sum of the visible-output counters across this tab's views.
    ///
    /// A split tab has one shell per view, and a background view printing a
    /// build log is as much news as the focused one. A maximum would let a
    /// quiet pane sit below the busiest pane's mark and never become news;
    /// adding the independent counters makes every pane's next event move the
    /// mark. Control-only output - a title change, cursor move or redraw that
    /// leaves the same text - is not counted.
    fn output_mark(&self) -> u64 {
        self.panes.iter().fold(0u64, |mark, pane| {
            mark.wrapping_add(pane.emu.lock().unwrap().visible_tick)
        })
    }

    /// Whether this tab has shown something new since the user last looked at
    /// it.
    fn has_news(&self) -> bool {
        self.output_mark() > self.seen_output
    }

    /// Take note of everything the tab has printed so far.
    fn mark_seen(&mut self) {
        let mark = self.output_mark();
        self.seen_output = mark;
    }

    /// Replace one leaf of the split tree, wherever it sits.
    fn replace_leaf(&mut self, from: Node, to: Node) {
        if self.root == from {
            self.root = to;
            return;
        }
        for node in &mut self.splits {
            if node.first == from {
                node.first = to;
                return;
            }
            if node.second == from {
                node.second = to;
                return;
            }
        }
    }

    /// Put `new_pane` beside the view at `at`, in a split of the user's
    /// choosing. The caller adds the pane to `panes` first, so its index is
    /// already valid here.
    fn insert_split(&mut self, at: usize, new_pane: usize, stacked: bool, split_uid: u64) {
        let split = self.splits.len();
        self.splits.push(SplitNode {
            uid: split_uid,
            first: Node::Pane(at),
            second: Node::Pane(new_pane),
            share: 0.5,
            stacked,
        });
        self.replace_leaf(Node::Pane(at), Node::Split(split));
    }

    /// Drop one view out of the layout, replacing its parent split with the
    /// sibling view. Returns false when it was the tab's only view, in which
    /// case the caller closes the tab instead.
    fn remove_pane(&mut self, index: usize) -> bool {
        if self.panes.len() <= 1 {
            return false;
        }
        let target = Node::Pane(index);
        let Some(parent) = self
            .splits
            .iter()
            .position(|node| node.first == target || node.second == target)
        else {
            return false;
        };
        let sibling = if self.splits[parent].first == target {
            self.splits[parent].second
        } else {
            self.splits[parent].first
        };
        // The parent split is replaced by the surviving child everywhere it is
        // referenced - which is either the root or the grandparent's field.
        let parent_node = Node::Split(parent);
        if self.root == parent_node {
            self.root = sibling;
        } else {
            for node in &mut self.splits {
                if node.first == parent_node {
                    node.first = sibling;
                } else if node.second == parent_node {
                    node.second = sibling;
                }
            }
        }
        // Removing the node shifts the index of whichever split was last, so
        // point every reference at its new home.
        let last = self.splits.len() - 1;
        self.splits.swap_remove(parent);
        if parent != last {
            let moved = Node::Split(last);
            let now = Node::Split(parent);
            for node in &mut self.splits {
                if node.first == moved {
                    node.first = now;
                }
                if node.second == moved {
                    node.second = now;
                }
            }
            if self.root == moved {
                self.root = now;
            }
        }
        self.panes.remove(index);
        // Pane indices above the removed one shift down with the vector.
        let shift = |node: &mut Node| {
            if let Node::Pane(leaf) = *node {
                if leaf > index {
                    *node = Node::Pane(leaf - 1);
                }
            }
        };
        for node in &mut self.splits {
            shift(&mut node.first);
            shift(&mut node.second);
        }
        shift(&mut self.root);
        // Closing a view that did not have the keyboard must leave the
        // keyboard where it was; the neighbour rule is only for the view that
        // was actually focused.
        let was_focused = self.focused;
        self.focused = match was_focused.cmp(&index) {
            std::cmp::Ordering::Less => was_focused,
            std::cmp::Ordering::Greater => was_focused - 1,
            std::cmp::Ordering::Equal => index.saturating_sub(1).min(self.panes.len() - 1),
        };
        // With one view left there is nothing to broadcast to.
        if self.panes.len() < 2 {
            self.broadcast = false;
        }
        true
    }

    /// Hang up one view's shell and take it out of the layout.
    ///
    /// Returns false when the view cannot be removed - it is the only one, or
    /// the tree cannot be repaired - and in that case nothing is touched: the
    /// shell stays up and the caller decides what happens next. The shell is
    /// hung up only once the view is out of the tree, so a refused removal can
    /// never leave a view holding a dead channel.
    fn close_pane(&mut self, index: usize) -> bool {
        let Some(pane) = self.panes.get(index) else {
            return false;
        };
        if self.panes.len() < 2 {
            return false;
        }
        let backend = pane.backend.clone();
        if !self.remove_pane(index) {
            return false;
        }
        if let Some(backend) = backend.lock().unwrap().as_ref() {
            backend.close();
        }
        true
    }

    /// True when any view of the tab is still connected.
    fn is_live(&self) -> bool {
        self.panes
            .iter()
            .any(|pane| pane.status.lock().unwrap().is_live())
    }
}

/// A tab answers for the view the user is looking at: `tab.emu`,
/// `tab.status` and friends are that view's, so the commands that act on
/// "the current terminal" need no notion of splits at all.
impl std::ops::Deref for Tab {
    type Target = Pane;

    fn deref(&self) -> &Pane {
        self.pane()
    }
}

impl std::ops::DerefMut for Tab {
    fn deref_mut(&mut self) -> &mut Pane {
        self.pane_mut()
    }
}

/// The shared slots of one view, so a connect task can start a shell for it
/// without keeping the tab borrowed.
#[derive(Clone)]
struct PaneHandles {
    backend: Arc<Mutex<Option<Backend>>>,
    pending_input: Arc<Mutex<Vec<u8>>>,
    status: Arc<Mutex<Status>>,
    alive: Arc<std::sync::atomic::AtomicBool>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    backend_token: Arc<std::sync::atomic::AtomicU64>,
    startup_script_owed: Arc<std::sync::atomic::AtomicBool>,
}

impl PaneHandles {
    fn is_current(&self, token: u64) -> bool {
        self.alive.load(std::sync::atomic::Ordering::SeqCst)
            && self.generation.load(std::sync::atomic::Ordering::SeqCst) == token
    }
}

/// Abandon a backend created by a worker that lost its pane. A daemon session
/// this handle created is closed unless a newer attach already reused it; an
/// existing session is detached so the next view can reattach. A process-owned
/// pty has no such sharing and is closed.
fn abandon_backend(backend: Backend) {
    match backend {
        #[cfg(unix)]
        Backend::Daemon(handle) => {
            // A session this handle created has no earlier view to preserve.
            // Close it, unless a newer attach reused it while this worker was
            // finishing; `discard` checks the daemon's subscriber list.
            if handle.created() {
                handle.discard();
            } else {
                handle.detach();
            }
        }
        other => other.close(),
    }
}

/// Take keys typed while the backend was still being installed.
fn take_pending_input(handles: &PaneHandles) -> Vec<u8> {
    std::mem::take(&mut *handles.pending_input.lock().unwrap())
}

/// One daemon input frame fits 9 MiB. Send an attach-time buffer in pieces
/// that stay under it, keeping the byte order intact.
const PENDING_CHUNK: usize = 8 * 1024 * 1024;

fn send_in_chunks(bytes: Vec<u8>, mut send: impl FnMut(Vec<u8>)) {
    for chunk in bytes.chunks(PENDING_CHUNK) {
        send(chunk.to_vec());
    }
}

/// Install a backend only if the pane still owns this start generation.
fn install_backend(handles: &PaneHandles, token: u64, backend: Backend) -> bool {
    // The Pane's Drop takes the same lock, so either this store wins and Drop
    // closes it, or Drop wins and this sees `alive == false`. The backend
    // token keeps a stale worker from taking back a newer worker's backend.
    let old;
    {
        let mut slot = handles.backend.lock().unwrap();
        let installed = handles
            .backend_token
            .load(std::sync::atomic::Ordering::SeqCst);
        if !handles.is_current(token) || installed > token {
            drop(slot);
            abandon_backend(backend);
            return false;
        }
        // The shell may have exited before this attach finished. Reporting
        // Running then would hide the Closed status and leave a dead handle
        // in the pane, so keep the terminal state and drop the new backend.
        //
        // The check and the transition happen under one status lock: a Closed
        // event that is already waiting sets its state after this and wins,
        // instead of being overwritten by a second `Running` store.
        {
            let mut status = handles.status.lock().unwrap();
            if !handles.is_current(token) {
                drop(status);
                drop(slot);
                abandon_backend(backend);
                return false;
            }
            if matches!(&*status, Status::Closed(_) | Status::Failed(_)) {
                drop(status);
                drop(slot);
                abandon_backend(backend);
                return false;
            }
            *status = Status::Running;
        }
        old = slot.take();
        // Flush before publishing the backend: the UI cannot see `slot` yet,
        // so a new keystroke cannot overtake the buffered ones.
        send_in_chunks(take_pending_input(handles), |chunk| backend.send(chunk));
        *slot = Some(backend);
        handles
            .backend_token
            .store(token, std::sync::atomic::Ordering::SeqCst);
    }
    if let Some(old) = old {
        abandon_backend(old);
    }
    if !handles.is_current(token) {
        // If this backend is still ours, take it back and leave the pane in a
        // reconnectable state. A newer backend (token changed) is left alone.
        let mut slot = handles.backend.lock().unwrap();
        if handles
            .backend_token
            .load(std::sync::atomic::Ordering::SeqCst)
            == token
        {
            if let Some(backend) = slot.take() {
                drop(slot);
                abandon_backend(backend);
                // The newer generation owns the status. Writing Idle here
                // could hide its Connecting or Failed state.
            }
        }
        return false;
    }
    true
}

/// Start a local shell in this process, used when the session daemon is off or
/// unavailable.
fn start_direct_local(
    shell: &str,
    cols: u16,
    rows: u16,
    script: Option<&str>,
    sink: TermSink,
    handles: &PaneHandles,
    token: u64,
) {
    if !handles.is_current(token) {
        return;
    }
    match crate::ssh::local::PtyHandle::spawn(shell, cols, rows, sink) {
        Ok(handle) => {
            if !handles.is_current(token) {
                // The pane was restarted or closed while the shell started.
                handle.close();
                return;
            }
            // The script runs the same way it does over SSH: typed into the
            // shell once it is up. It used to be ignored for local tabs while
            // the editor still offered the field.
            if let Some(script) = script {
                handle.send(format!("{script}\r").into_bytes());
            }
            handles
                .startup_script_owed
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let _ = install_backend(handles, token, Backend::Local(handle));
        }
        Err(err) => {
            if handles.is_current(token) {
                *handles.status.lock().unwrap() = Status::Failed(format!("{err:#}"));
            }
        }
    }
}

/// A question the engine asked, waiting for the user.
struct Pending {
    request: Request,
    buffer: ChallengeBuffer,
}

/// Which folder operation a name prompt belongs to.
enum NameKind {
    NewFolder,
    RenameFolder(String),
    /// Give one tab a name of its own.
    RenameTab(usize),
}

struct NamePrompt {
    title: String,
    value: String,
    kind: NameKind,
}

struct WorkspaceRunData {
    command: String,
    cwd: String,
    timeout_secs: u64,
    job_id: Option<u64>,
    status: String,
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
    error: Option<String>,
    running: bool,
}

struct WorkspaceRunner {
    conn: Connection,
    data: Arc<Mutex<WorkspaceRunData>>,
}

/// Which strip a tab drag started in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TabStrip {
    Top,
    Side,
}

/// The tab held by a drag, and the strip that owns it.
///
/// The auto-collapsing side bar draws its compact strip and the expanded
/// overlay in the same frame; without the owner both would try to finish the
/// same drag, and the compact strip (drawn first) would clear it before the
/// overlay could use the rows the pointer is actually over.
#[derive(Clone, Copy)]
struct TabDrag {
    from: usize,
    strip: TabStrip,
}

/// The application.
pub struct App {
    #[cfg(windows)]
    instance: Option<crate::instance::Instance>,
    #[cfg(unix)]
    handoff: Option<crate::handoff::Server>,
    store: Store,
    palette: Palette,
    /// The look last applied, so a change to it can be noticed. The palette
    /// alone was compared, which meant switching theme repainted nothing.
    theme: crate::config::Theme,
    runtime: Arc<tokio::runtime::Runtime>,
    ctx: Option<Context>,
    tabs: Vec<Tab>,
    active: usize,
    /// The tab held by a drag in either strip. Indices are positions in
    /// `self.tabs` for this frame; the reorder is applied when the drag ends.
    tab_drag: Option<TabDrag>,
    sidebar: Sidebar,
    queue: Queue,
    prompter: Prompter,
    prompts: mpsc::UnboundedReceiver<Request>,
    pending: Option<Pending>,
    editor: Option<dialogs::SessionEditor>,
    /// The bookmark the editor was opened on, as it was then.
    ///
    /// A position in the list can change while the editor is open; deleting a
    /// bookmark above it makes the old index name the wrong one. Saving looks
    /// the bookmark up by identity, never by position.
    editor_origin: Option<Session>,
    /// A finished edit whose original bookmark was deleted while the editor
    /// was open. Asking is safer than silently dropping the edit or turning it
    /// into a second copy with the same name.
    editor_deleted: Option<Session>,
    confirm_close: Option<usize>,
    /// A folder whose deletion is waiting for confirmation, with the number of
    /// bookmarks inside it. Deleting one takes every session under it with no
    /// undo, so it asks first.
    confirm_folder_delete: Option<(String, usize)>,
    /// A restart asked for by a view's notice while a sibling view is still
    /// running. The restart is per-tab, so it would hang up the sibling too.
    confirm_restart_tab: Option<usize>,
    /// A password typed at a prompt, waiting for the connection it was typed
    /// for to actually come up.
    ///
    /// Saving on submit was wrong: an authentication failure re-prompts, so the
    /// first typo was written over a password that worked, and the next launch
    /// dialled with the wrong one. The bookmark is only updated once the
    /// transport is running.
    pending_password: Option<(u64, Session, String)>,
    name_prompt: Option<NamePrompt>,
    workspace_runner: Option<WorkspaceRunner>,
    show_settings: bool,
    /// Whether a floating App window was open last frame, so closing the last
    /// one can give the keyboard back to the terminal.
    dialog_was_open: bool,
    security: Option<super::security::SecurityDialog>,
    deferred_startup: Option<Startup>,
    /// An export waiting for the user to choose a file, holding the text so it
    /// is captured at the moment the menu was used.
    saving_log: Option<SavingLog>,
    storage_error: Option<String>,
    show_transfers: bool,
    /// The send-to-terminals bar, while it is open.
    send_bar: Option<send_bar::SendBar>,
    /// Commands waiting for their moment, so the delay between them does not
    /// block the interface. Each entry is a command and the shells it goes to.
    send_queue: std::collections::VecDeque<send_bar::Pending>,
    /// When the next queued command is due.
    send_due: Option<std::time::Instant>,
    show_about: bool,
    /// Whether F11 has put the window into borderless fullscreen.
    fullscreen: bool,
    /// The panel visibilities stashed when focus mode was entered, restored
    /// on exit. `None` unless focus mode is on.
    focus_saved: Option<FocusSaved>,
    /// Whether the pointer is currently over the auto-collapsing side strip.
    /// One frame behind by design: the panel has to be drawn before egui can
    /// answer what the pointer is over.
    tab_side_hovered: bool,
    /// Whether focus mode is forcing the status bar away.
    ///
    /// A flag of its own rather than a write to `config.show_statusbar`: that
    /// field is saved to disk, so a crash or a `kill` while focus mode was on
    /// left the status bar gone for good, with no switch anywhere to bring it
    /// back.
    focus_hides_statusbar: bool,
    /// The terminal grid every tab shares.
    grid: Grid,
    /// The `line_spacing` `grid` was measured against, so a change to it is
    /// noticed without measuring the grid on every frame.
    spacing: f32,
    /// The scale factor `grid` was measured at: a window that moves to another
    /// monitor has its rows measured again, not only its font.
    scale: f32,
    font: FontId,
    cursor_on: bool,
    blink_at: f64,
    /// The last stable id handed out to a view, split or tab.
    uid: u64,

    /// Bumped once per frame, so the watchdog can tell a busy window from a
    /// frozen one and write a report before the user has to kill the process.
    heartbeat: Arc<crate::watchdog::Heartbeat>,

    /// Rate limit and change detection for the layout snapshot the watchdog
    /// restarts from.
    recovery_clock: std::cell::Cell<crate::recovery::PublishClock>,
    /// What the last published snapshot was made of: the layout signature and
    /// the per-tab liveness. Rebuilding the snapshot clones every session, so
    /// it only happens when one of these moved.
    recovery_signature: u64,
    recovery_live: Vec<bool>,
    /// The outcome of the watchdog restart, kept until dismissed.
    recovery_notice: Option<RecoveryNotice>,

    /// The command history every view writes to and reads from.
    ///
    /// One copy for the whole window rather than one per session: the same
    /// command is usually wanted on more than one host, and a per-host list
    /// would have the user typing it out again on the second one.
    history: Arc<Mutex<crate::history::History>>,
    /// This window may show the profile but must not persist it.
    read_only: bool,
    /// Whether local terminals live in the session daemon. Tests turn this
    /// off so they do not spawn a daemon per fixture; production leaves it on
    /// so a watchdog restart can reattach.
    #[cfg_attr(not(unix), allow(dead_code))]
    daemon_enabled: bool,
    /// Test fixtures share the process-wide persistence queue; another test's
    /// deliberate write failure must not pop a modal into this app and steal
    /// focus from the frame it is measuring.
    #[cfg(test)]
    suppress_storage_errors: bool,
    /// When the history was last written, so a busy shell does not rewrite the
    /// file on every command.
    history_saved: Option<std::time::Instant>,
    /// The history revision that was last written, so an idle window does not
    /// fsync a file nothing changed.
    history_written: Option<u64>,
    /// The history window, when it is open.
    show_history: bool,
    /// Its filter box, kept here so the text survives a redraw.
    history_query: String,
    /// The bookmark window, when it is open, and its filter box.
    show_bookmarks_window: bool,
    bookmarks_query: String,

    /// A short-lived message for the status bar: what happened, and when it
    /// was said, so it can fade on its own.
    notice: Option<(String, std::time::Instant)>,
    /// Set while the window is locked: the password typed so far, and whether
    /// the last attempt was wrong.
    ///
    /// Locking covers the window; it does not touch a connection. Every tab,
    /// every shell and every transfer keeps running underneath, which is the
    /// point - a lock that dropped the sessions would be a disconnect with
    /// extra steps.
    lock: Option<Lock>,
    /// The last time the pointer or the keyboard did anything, for the idle
    /// timer. Anything counts: a key, a click, a scroll.
    last_input: std::time::Instant,
    /// Set when the screen-lock password dialog should open, and the two fields
    /// being typed into it.
    lock_prompt: bool,
    lock_typed: String,
    lock_repeated: String,

    dirty: bool,
    /// When the settings were last written.
    ///
    /// `dirty` is set continuously while a settings slider is dragged (and on
    /// every wheel notch of a zoom), and writing stored it immediately: two
    /// `atomic_write` + `sync_all` cycles per frame, which is a disk flush on
    /// the UI thread sixty times a second - a visible stall on a busy or
    /// network disk, and pure waste everywhere.
    ///
    /// A short quiet period is enough: the value only has to survive a crash,
    /// and the final state is what gets written.
    settings_saved: Option<std::time::Instant>,
    /// When the layout was last written, and the shape it had then.
    ///
    /// The layout is saved on a quiet timer rather than only on exit: a
    /// terminal is exactly the program that gets killed - by a crash, a lost
    /// session, a `kill -9`, a power cut - and a layout written only on a clean
    /// quit would leave those users with nothing to restore, which is the
    /// feature they asked for. The signature keeps an unchanged window from
    /// rewriting the file every few seconds.
    layout_saved: Option<std::time::Instant>,
    layout_signature: u64,
    /// The user closed the last restorable tab, so an empty layout must be
    /// written even though the ordinary timer preserves empty windows.
    layout_clear_pending: bool,
    /// When background panes last drained. They are pumped at 10 Hz instead of
    /// once per frame: a hidden `yes` must not decide how often the visible
    /// terminal repaints.
    last_hidden_pump: std::time::Instant,
    /// Coalesces frames requested by streaming terminal output. Interaction
    /// repaints bypass this gate and stay immediate.
    output_repaint: OutputRepaint,
    /// Earliest time a failed config.toml.bak write should be tried again;
    /// without it a broken disk would retry the same backup every frame.
    backup_retry_at: Option<std::time::Instant>,
}

/// Spacing between frames requested by terminal output.
///
/// Streaming shells and TUI spinners often emit several chunks per frame.
/// Painting once per chunk burns a core without making the text easier to
/// read; 30 fps keeps animation smooth while interactive input, which egui
/// delivers as its own events, is never delayed by this gate.
const OUTPUT_REPAINT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(33);
/// Background panes are pumped on this slower cadence.
const HIDDEN_PUMP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
/// How long after sending shell input the pump may drain a full channel per
/// frame so the echo is not left behind a queued flood.
const INPUT_ECHO_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// A small shared scheduler for output-driven repaints.
///
/// `next` is an absolute instant anchored to the last output frame, so a burst
/// of chunks all schedule the same trailing frame. Once a frame has painted
/// output, the next slot moves forward from that frame; this is what keeps a
/// continuous stream at ~30 fps instead of allowing an immediate repaint right
/// after every trailing frame.
struct OutputRepaintState {
    next: Option<std::time::Instant>,
    /// egui subtracts `predicted_dt` from `request_repaint_after` before giving
    /// the delay to the backend, so add it back when scheduling the trailing
    /// frame; otherwise 30 fps degrades into near-immediate calls.
    predicted_dt: std::time::Duration,
    /// Shell input was sent and its echo has not painted yet; output wakes
    /// paint immediately while this reservation is live.
    typed_pending: bool,
    /// While this deadline is in the future, the input pump drains a full
    /// channel per frame so an echo cannot sit behind several 30 fps slots.
    echo_until: Option<std::time::Instant>,
}

impl Default for OutputRepaintState {
    fn default() -> Self {
        Self {
            next: None,
            predicted_dt: std::time::Duration::from_secs_f32(1.0 / 60.0),
            typed_pending: false,
            echo_until: None,
        }
    }
}

#[derive(Clone)]
struct OutputRepaint {
    state: Arc<Mutex<OutputRepaintState>>,
}

impl OutputRepaint {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(OutputRepaintState::default())),
        }
    }

    /// Record the frame duration egui will subtract from delayed repaint
    /// requests. Input priority is armed later, after the terminal widget has
    /// actually accepted and sent bytes to the shell.
    fn observe_frame(&self, ctx: &Context) {
        let predicted = ctx.input(|input| {
            std::time::Duration::try_from_secs_f32(input.predicted_dt).unwrap_or_default()
        });
        self.state.lock().unwrap().predicted_dt = predicted;
    }

    /// Arm the immediate paint and full-channel drain used for shell echo.
    fn note_input_sent(&self) {
        let now = std::time::Instant::now();
        let mut state = self.state.lock().unwrap();
        state.typed_pending = true;
        state.echo_until = Some(now + INPUT_ECHO_GRACE);
        state.next = None;
    }

    /// True while fresh user input is waiting for its shell echo. The output
    /// pump uses this to drain a queued flood so the echo is not stuck behind
    /// several 30 fps frames.
    fn has_pending_input(&self) -> bool {
        let now = std::time::Instant::now();
        let mut state = self.state.lock().unwrap();
        match state.echo_until {
            Some(until) if now <= until => true,
            Some(_) => {
                state.echo_until = None;
                state.typed_pending = false;
                false
            }
            None => false,
        }
    }

    fn schedule_request_at(
        &self,
        now: std::time::Instant,
    ) -> (Option<std::time::Duration>, std::time::Duration) {
        let mut state = self.state.lock().unwrap();
        if state.typed_pending {
            if state.echo_until.is_some_and(|until| now <= until) {
                // Keep the reservation alive until a visible frame drains
                // output; an unrelated wake callback must not steal it.
                return (None, state.predicted_dt);
            }
            state.typed_pending = false;
            state.echo_until = None;
        }
        let wait = match state.next {
            Some(at) if now < at => Some(at - now),
            _ => {
                state.next = Some(now + OUTPUT_REPAINT_INTERVAL);
                None
            }
        };
        (wait, state.predicted_dt)
    }

    /// Return `None` to paint now, or how long the trailing frame has left.
    #[cfg(test)]
    fn delay_at(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        self.schedule_request_at(now).0
    }

    fn request(&self, ctx: &Context) {
        match self.schedule_request_at(std::time::Instant::now()) {
            (Some(wait), predicted) => {
                // Compensate for egui subtracting predicted_dt internally.
                ctx.request_repaint_after(Self::compensated_delay(wait, predicted));
            }
            (None, predicted) => {
                // A raw zero delay makes egui request two paint passes. Send a
                // non-zero raw delay instead; subtracting predicted_dt turns
                // it into an immediate callback without the extra pass.
                ctx.request_repaint_after(Self::immediate_delay(predicted));
            }
        }
    }

    fn compensated_delay(
        wait: std::time::Duration,
        predicted_dt: std::time::Duration,
    ) -> std::time::Duration {
        wait.saturating_add(predicted_dt)
    }

    fn immediate_delay(predicted_dt: std::time::Duration) -> std::time::Duration {
        predicted_dt.max(std::time::Duration::from_nanos(1))
    }

    /// Anchor the next output slot to an actual frame that painted output.
    fn note_output_frame(&self, frame_at: std::time::Instant, drained_visible: bool) {
        if !drained_visible {
            return;
        }
        let mut state = self.state.lock().unwrap();
        state.typed_pending = false;
        let anchor = frame_at + OUTPUT_REPAINT_INTERVAL;
        state.next = Some(match state.next {
            Some(at) if at > anchor => at,
            _ => anchor,
        });
    }

    /// Schedule a follow-up frame for output that was already queued during
    /// this frame. Unlike `request`, this never asks for an immediate second
    /// paint just because the current frame landed on the slot boundary.
    fn request_later(&self, ctx: &Context) {
        let now = std::time::Instant::now();
        let (wait, predicted) = {
            let mut state = self.state.lock().unwrap();
            let next = match state.next {
                Some(at) if at > now => at,
                _ => {
                    let at = now + OUTPUT_REPAINT_INTERVAL;
                    state.next = Some(at);
                    at
                }
            };
            (next - now, state.predicted_dt)
        };
        ctx.request_repaint_after(Self::compensated_delay(wait, predicted));
    }

    fn request_hidden(&self, ctx: &Context, wait: std::time::Duration) {
        let predicted = self.state.lock().unwrap().predicted_dt;
        ctx.request_repaint_after(Self::compensated_delay(wait, predicted));
    }
}

/// Width of the side tab strip while it is collapsed to icons.
const TAB_SIDE_COLLAPSED_WIDTH: f32 = 48.0;

impl App {
    /// Build the shell from the eframe creation context.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::with_startup(cc, Startup::default())
    }

    /// Build the shell and queue whatever the command line asked for.
    pub fn with_startup(cc: &eframe::CreationContext<'_>, startup: Startup) -> Self {
        #[cfg(target_os = "windows")]
        super::windows_caption::initialize(cc);
        // main decides this from the lock/pipe ownership. A Windows pipe owner
        // that started as JumpServer is still the sole writer; OR-ing the
        // connection flag here made all later ordinary tabs read-only.
        let read_only = startup.read_only;
        let mut store = if read_only {
            Store::load_read_only()
        } else {
            Store::load()
        };
        if read_only {
            store.make_read_only();
        }
        let initial_theme = store.config.theme;
        i18n::set(resolve_lang(&store.config.language));
        let palette = store.config.palette();
        let font = FontId::monospace(store.config.font_size);
        setup_fonts(cc, &store.config.font_family, store.config.font_size);
        // The font atlas only exists after the first `Context::run`, so the
        // cell metrics are measured on the first frame instead of here.
        let grid = Grid::default();
        let spacing = 0.0;
        let scale = 0.0;
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(4)
                .build()
                .expect("tokio runtime"),
        );
        let (prompter, prompts) = Prompter::channel();
        // A read-only window cannot apply an encryption offer; only the
        // unlock page (needed to read the bookmarks) is useful.
        let security = if read_only && !store.sessions_locked() {
            None
        } else {
            super::security::SecurityDialog::initial(&store)
        };
        let deferred_startup =
            (store.sessions_locked() && startup.session.is_some()).then(|| startup.clone());
        let storage_error = store.config_error_text().or_else(|| {
            store.session_error.as_ref().map(|_| {
                t!("Cannot read sessions.toml; the file will not be overwritten").to_string()
            })
        });
        // An encrypted history stays locked until the vault is unlocked. The
        // app adopts the key below, after the security dialog reports success.
        let history_key = store.history_key();
        // Locked and unreadable session stores both forbid history writes.
        let history_locked = !store.sessions_writable();
        let history_dir = store.directory().to_path_buf();
        let mut app = Self {
            #[cfg(windows)]
            instance: None,
            #[cfg(unix)]
            handoff: None,
            store,
            palette,
            theme: initial_theme,
            runtime,
            ctx: Some(cc.egui_ctx.clone()),
            tabs: Vec::new(),
            active: 0,
            tab_drag: None,
            sidebar: Sidebar::default(),
            queue: Queue::new(),
            prompter,
            prompts,
            pending: None,
            editor: None,
            editor_origin: None,
            editor_deleted: None,
            confirm_close: None,
            confirm_folder_delete: None,
            confirm_restart_tab: None,
            pending_password: None,
            name_prompt: None,
            workspace_runner: None,
            show_settings: false,
            dialog_was_open: false,
            security,
            deferred_startup,
            saving_log: None,
            storage_error,
            show_transfers: false,
            send_bar: None,
            send_queue: Default::default(),
            send_due: None,
            show_about: false,
            history: Arc::new(Mutex::new(
                crate::history::History::load_from_with_key_locked(
                    &history_dir,
                    history_key.as_ref(),
                    history_locked,
                ),
            )),
            read_only,
            // The X11/IME acceptance scripts opt out: they are about the
            // window, and a daemon left behind by a killed test is noise.
            daemon_enabled: std::env::var_os("MYTERM_DISABLE_DAEMON").is_none(),
            #[cfg(test)]
            suppress_storage_errors: false,
            history_saved: None,
            history_written: None,
            show_history: false,
            history_query: String::new(),
            show_bookmarks_window: false,
            bookmarks_query: String::new(),
            fullscreen: false,
            focus_saved: None,
            tab_side_hovered: false,
            focus_hides_statusbar: false,
            grid,
            spacing,
            scale,
            font,
            cursor_on: true,
            blink_at: 0.0,
            uid: 0,
            heartbeat: crate::watchdog::start(),
            recovery_clock: std::cell::Cell::new(crate::recovery::PublishClock::default()),
            recovery_signature: 0,
            recovery_live: Vec::new(),
            recovery_notice: None,

            notice: None,
            lock: None,
            last_input: std::time::Instant::now(),
            lock_prompt: false,
            lock_typed: String::new(),
            lock_repeated: String::new(),
            dirty: false,
            settings_saved: None,
            layout_saved: None,
            layout_signature: 0,
            layout_clear_pending: false,
            last_hidden_pump: std::time::Instant::now(),
            output_repaint: OutputRepaint::new(),
            backup_retry_at: None,
        };
        app.apply_theme(&cc.egui_ctx);
        if app.deferred_startup.is_none() && !startup.recover {
            app.startup(&startup);
        }
        // A `--recover` launch is the watchdog restarting a frozen window: the
        // layout and the sessions that were connected come from
        // `recover.toml`, whatever the ordinary arguments say. The file is
        // consumed here so a later restart cannot replay it.
        if startup.recover && !read_only {
            app.recover();
        } else if startup.recover {
            log::warn!("read-only window: not consuming the shared recovery file");
        }
        // The startup guard can retry without XIM, and the startup probe can
        // disable it after a wedged input method. Neither is a silent change:
        // this banner says the launch is safe-mode so the user knows why
        // Chinese input stopped working.
        if startup.safe_mode || startup.ime_disabled {
            if let Some(notice) = app.recovery_notice.as_mut() {
                notice.safe_mode |= startup.ime_disabled;
                notice.restarted |= startup.safe_mode;
            } else {
                app.recovery_notice = Some(RecoveryNotice {
                    restarted: startup.safe_mode,
                    safe_mode: startup.ime_disabled,
                    ..Default::default()
                });
            }
        }
        // A session named on the command line is a request for that session,
        // not for yesterday's window: only an unexplained launch restores.
        if app.tabs.is_empty()
            && !startup.recover
            && app.deferred_startup.is_none()
            && app.store.config.restore_tabs
        {
            if let Some(state) = crate::session_state::WindowState::load() {
                let had = state.tabs.len();
                let _ = app.restore(state);
                // Everything in the file was unusable - a layout written by a
                // build that saved hostless tabs, or one hand-edited into
                // nonsense. Nothing was restored, so the file is dropped rather
                // than kept: the save path refuses to overwrite an empty
                // layout, which means it would otherwise sit there forever
                // being skipped.
                if !read_only && had > 0 && app.tabs.is_empty() {
                    if let Err(err) = crate::session_state::WindowState::discard() {
                        log::warn!("removing an unusable window layout: {err}");
                    }
                }
            }
        }
        // Everything the stall report would otherwise have to ask a server
        // that is not answering this client: GL, WM, screen geometry.
        if let Some(gl) = cc.gl.as_ref() {
            use eframe::glow::HasContext as _;
            // SAFETY: creation happens on the thread that owns the context.
            unsafe {
                if let Some(renderer) = gl.get_parameter_string(eframe::glow::RENDERER).into() {
                    if !renderer.trim().is_empty() {
                        crate::watchdog::record_fact("GL renderer", renderer);
                    }
                }
                if let Some(version) = gl.get_parameter_string(eframe::glow::VERSION).into() {
                    if !version.trim().is_empty() {
                        crate::watchdog::record_fact("GL version", version);
                    }
                }
            }
        }
        // Publish the layout before the synchronous X diagnostics below. If
        // those hang, the watchdog's recovery file must already contain the
        // tabs it is about to replace.
        app.publish_recovery();
        crate::watchdog::record_startup_facts();
        cc.egui_ctx.request_repaint();
        app
    }

    #[cfg(unix)]
    pub fn with_handoff(mut self, handoff: Option<crate::handoff::Server>) -> Self {
        self.handoff = handoff;
        self
    }

    #[cfg(unix)]
    fn poll_handoff(&mut self, ctx: &Context) {
        let mut launches = Vec::new();
        if let Some(handoff) = &self.handoff {
            handoff.attach(ctx);
            while let Some(args) = handoff.try_recv() {
                launches.push(args);
            }
        }
        for args in launches {
            self.startup(&args.into_startup(&self.store.config));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    #[cfg(windows)]
    pub fn with_instance(mut self, instance: Option<crate::instance::Instance>) -> Self {
        if let (Some(instance), Some(ctx)) = (&instance, &self.ctx) {
            instance.attach(ctx);
        }
        self.instance = instance;
        self
    }

    #[cfg(windows)]
    fn poll_launches(&mut self, ctx: &Context) {
        while let Some(args) = self
            .instance
            .as_ref()
            .and_then(|instance| instance.try_recv())
        {
            // Resolve defaults in the receiving window and preserve the runtime
            // JumpServer flag (Session serialization deliberately omits it).
            self.startup(&args.into_startup(&self.store.config));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn startup(&mut self, startup: &Startup) {
        if let Some(session) = &startup.connection {
            self.launch(session.clone());
            return;
        }
        if let Some(name) = &startup.session {
            if let Some(index) = self.store.sessions.iter().position(|s| &s.name == name) {
                let session = self.store.sessions[index].clone();
                self.launch(session);
                return;
            }
            log::warn!("no saved session called {name}");
        }
        if let Some(destination) = &startup.host {
            let mut session = self.store.config.new_session(Protocol::Ssh);
            if let Some((user, host)) = destination.split_once('@') {
                session.username = user.to_string();
                session.host = host.to_string();
            } else {
                session.host = destination.clone();
            }
            session.name = session.target();
            self.launch(session);
            return;
        }
    }

    // -----------------------------------------------------------------------
    // Tabs
    // -----------------------------------------------------------------------

    fn new_tab(&mut self, session: Session) -> usize {
        // A drag index is only meaningful for the tab list it started in.
        self.tab_drag = None;
        let scrollback = self.store.config.scrollback;
        let show_sidebar_default = self.store.config.show_sidebar;
        // Read before the tab is built: `fresh_browser` needs `&self`, and the
        // tab below borrows `self.tabs`.
        let seed = (
            self.store.config.sftp_follow_cwd,
            self.store.config.browser_name_width,
            self.store.config.browser_size_width,
            crate::ui::browser::Sort::from_config(
                &self.store.config.browser_sort_remote,
                self.store.config.browser_sort_remote_desc,
            ),
            crate::ui::browser::Sort::from_config(
                &self.store.config.browser_sort_local,
                self.store.config.browser_sort_local_desc,
            ),
        );
        let uid = self.next_uid();
        let pane = Pane::new(
            uid,
            &session,
            scrollback,
            &self.palette,
            self.history.clone(),
            self.store.config.history_suggest,
        );
        let tab = Tab {
            kind: match session.protocol {
                Protocol::Sftp => TabKind::Sftp,
                Protocol::Scp => TabKind::Scp,
                _ => TabKind::Terminal,
            },
            panes: vec![pane],
            splits: Vec::new(),
            root: Node::Pane(0),
            focused: 0,
            title_override: None,
            conn: Arc::new(Mutex::new(None)),
            connect_error: Arc::new(Mutex::new(None)),
            monitor: Monitor::new(),
            browser: match session.protocol {
                Protocol::Sftp | Protocol::Scp => {
                    let mut browser = Browser::new();
                    browser.follow_cwd = seed.0;
                    browser.set_column_widths(seed.1, seed.2);
                    browser.set_columns(self.store.config.browser_column_kinds());
                    // The same seed `fresh_browser` installs: a browser made
                    // here must not come back in a different order.
                    browser.set_sorts(seed.3, seed.4);
                    if session.remote_path.starts_with('/') {
                        browser.path = session.remote_path.clone();
                    }
                    Some(browser)
                }
                _ => None,
            },
            // The panel is a preference for when there is something to show.
            // Opening it on a tab that has not connected yet spends a third of
            // the window on an empty pane, so it is deferred until the tab is
            // live; `poll_connections` opens it then.
            show_browser: false,
            // Remember the preference separately: `show_browser` is the state
            // on screen, this is what the session asked for.
            wants_browser: session.sftp_panel && session.protocol.is_remote(),
            broadcast: false,
            find: None,
            // The stored preference is what a new tab starts with; from then on
            // the tab keeps its own, so hiding the list for one session does
            // not hide it for the next.
            show_sidebar: show_sidebar_default,
            // A fresh tab has shown nothing yet, so whatever its shell prints
            // from now on counts as news once the tab is in the background.
            seen_output: 0,
            session,
        };
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.active
    }

    /// Add a view beside the focused one and connect it.
    ///
    /// Remote sessions reuse the tab's existing SSH connection, so a split
    /// opens a second shell over the same transport rather than another
    /// handshake. A tab whose connection is not up yet starts one for the new
    /// view as well, the same way the first view does.
    fn split_tab(&mut self, index: usize, stacked: bool) {
        let scrollback = self.store.config.scrollback;
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        if !matches!(tab.kind, TabKind::Terminal) {
            return;
        }
        // Each view is a shell and an emulator, and each split halves the room
        // the others have. Past a handful there is nothing left to read, and a
        // held shortcut would otherwise keep adding shells with no way to see
        // them. The number matches the cap the restore path enforces.
        if tab.panes.len() >= MOST_VIEWS {
            log::warn!("not splitting: this tab already has {MOST_VIEWS} views");
            return;
        }
        // Only once the split is going to happen: a uid burned on a refused
        // split is harmless, but taking them here keeps the counter meaningful.
        //
        // The counter is bumped directly rather than through `next_uid`,
        // because `tab` above already borrows `self.tabs` mutably and calling a
        // `&mut self` method now would not compile.
        self.uid += 1;
        let split_uid = self.uid;
        self.uid += 1;
        let uid = self.uid;
        tab.panes.push(Pane::new(
            uid,
            &tab.session,
            scrollback,
            &self.palette,
            self.history.clone(),
            self.store.config.history_suggest,
        ));
        let at = tab.focused.min(tab.panes.len().saturating_sub(2));
        let old = tab.focused;
        let created = tab.panes.len() - 1;
        tab.insert_split(at, created, stacked, split_uid);
        tab.focused = created;
        // With a transport up the new view opens its shell now; while the tab
        // is still handshaking, `pump_panes` starts it the moment the
        // connection is published.
        self.start_pane(index, created);
        self.cancel_follow_for(index, old);
    }

    /// Start the shell for one view of a tab, when the tab has a connection
    /// for it to ride on.
    ///
    /// A view made while the tab is still handshaking keeps `wants_shell` set;
    /// `pump_panes` tries again on a later frame, so a split never strands a
    /// view that arrived before the transport did.
    fn start_pane(&mut self, index: usize, pane: usize) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        let Some(view) = tab.panes.get_mut(pane) else {
            return;
        };
        if !view.wants_shell {
            return;
        }
        // Keys typed while the pane was idle or closed belong to no shell.
        // Drop them before a fresh attempt; keys typed after this point, while
        // the attach is in flight, are kept and flushed when it finishes.
        {
            let status = view.status.lock().unwrap();
            if !status.is_live() {
                view.pending_input.lock().unwrap().clear();
            }
        }
        let session = tab.session.clone();
        let conn = tab.conn.lock().unwrap().clone();
        let connect_error = tab.connect_error.lock().unwrap().clone();
        let handles = PaneHandles {
            backend: view.backend.clone(),
            pending_input: view.pending_input.clone(),
            status: view.status.clone(),
            alive: view.alive.clone(),
            generation: view.generation.clone(),
            backend_token: view.backend_token.clone(),
            startup_script_owed: view.startup_script_owed.clone(),
        };
        let token = view
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);
        let Some(ctx) = self.ctx.clone() else { return };
        let (sink, term_rx) =
            Self::term_sink(&ctx, view.visible.clone(), self.output_repaint.clone());
        view.term_rx = Some(term_rx);

        match conn {
            Some(conn) => {
                view.wants_shell = false;
                let runtime = self.runtime.clone();
                runtime.spawn(async move {
                    let command = non_empty(&session.startup_command);
                    match conn
                        .shell(session.cols, session.rows, &session.term, command, sink)
                        .await
                    {
                        Ok(handle) => {
                            if let Some(script) = non_empty(&session.startup_script) {
                                let _ = handle.send(format!("{script}\r").into_bytes());
                            }
                            // The same generation gate as a local attach:
                            // a reconnect that started while this channel was
                            // opening owns the pane now.
                            let _ = install_backend(&handles, token, Backend::Ssh(handle));
                        }
                        Err(err) => {
                            if handles.is_current(token) {
                                let mut status = handles.status.lock().unwrap();
                                if !matches!(*status, Status::Failed(_)) {
                                    *status = Status::Failed(format!("{err:#}"));
                                }
                            }
                        }
                    }
                    ctx.request_repaint();
                });
            }
            // Nothing to ride on yet: a tab that failed says why, and one that
            // is still connecting gets another try on a later frame.
            None => {
                if let Some(err) = connect_error {
                    view.wants_shell = false;
                    *handles.status.lock().unwrap() = Status::Failed(err);
                } else {
                    *handles.status.lock().unwrap() = Status::Connecting;
                }
            }
        }
    }

    /// Start every view that is still waiting for its shell and whose tab now
    /// has a connection: a split made mid-handshake joins the session as soon
    /// as the transport is up.
    /// Upload files dropped on the window when the browser was not there to
    /// take them.
    ///
    /// The SFTP panel handles drops itself while it is open. With the panel
    /// closed there is nothing behind the grid to catch them, so a drag onto
    /// the terminal would do nothing at all - the one case where dropping a
    /// file is most likely to be attempted, since that is where the user is
    /// looking. It opens the panel and copies into the directory it shows.
    fn take_dropped_files(&mut self, ctx: &Context) {
        let dropped: Vec<std::path::PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_path_buf())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }
        // Built before `self.tabs` is borrowed: the seed reads the config, and
        // it is only used when the tab turns out to have no browser.
        let fallback_browser = seeded_browser(&self.store.config);
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        // A tab with no browser open has no remote directory to copy into;
        // opening it here gives the upload a destination.
        let conn = tab.conn.lock().unwrap().clone();
        let Some(conn) = conn else {
            return;
        };
        if tab.browser.is_none() {
            tab.browser = Some(fallback_browser);
        }
        if tab.show_browser {
            // The panel is on screen and its own handler has the drop.
            return;
        }
        // The events are consumed here. Without this the panel that this very
        // frame opens reads the same drop and queues every file a second time:
        // `logic` runs before `ui`, so the list was still there when the
        // browser looked at it.
        ctx.input_mut(|i| i.raw.dropped_files.clear());
        // A fresh dock starts at "/", which is usually not writable. A drop on
        // the terminal means "here", so seed it from the focused shell before
        // the upload is queued.
        let shell_cwd = {
            let pane = tab.panes.get(tab.focused).or_else(|| tab.panes.first());
            pane.and_then(|pane| {
                pane.emu
                    .lock()
                    .unwrap()
                    .cwd
                    .clone()
                    .or_else(|| pane.probed_cwd.clone())
            })
        };
        if let Some(cwd) = shell_cwd {
            if let Some(browser) = tab.browser.as_mut() {
                browser.seed_remote_path(cwd);
            }
        }
        let count = dropped.len();
        for path in dropped {
            if let Some(browser) = tab.browser.as_mut() {
                browser.upload_dropped(&conn, &self.queue, path);
            }
        }
        tab.show_browser = true;
        tab.wants_browser = true;
        let remote = tab
            .browser
            .as_ref()
            .map(|browser| browser.path.clone())
            .unwrap_or_default();
        self.notice = Some((
            t!("Uploading {0} file(s) to {1}", count, remote).to_string(),
            std::time::Instant::now(),
        ));
    }

    /// Drain shell output into the emulators on the UI thread.
    ///
    /// Every pane is pumped, including background tabs and views that are not
    /// currently visible: they share the SSH connection, and leaving one
    /// channel full would eventually stall the reader for the others. The
    /// visible tab runs every frame; background panes run at 10 Hz, so a
    /// hidden `yes` cannot decide how often the terminal on screen repaints.
    /// The per-pane chunk cap keeps one reader from starving the rest.
    fn pump_term_output(&mut self) {
        const MAX_CHUNKS_PER_PANE: usize = 16;
        // A background pane runs ten times a second; draining more per pass
        // keeps a build's output moving without giving it a per-frame wakeup.
        const MAX_HIDDEN_CHUNKS: usize = 64;
        // On an input frame one pane holds at most the 256-chunk channel
        // capacity. Drain it so an echo queued behind a flood paints on the
        // very next frame rather than several 30 fps slots later.
        const MAX_INPUT_CHUNKS_PER_PANE: usize = 256;
        let active = self.active;
        // Read before pumping: the output pump uses this grace window to drain
        // a whole queued channel when shell input just went out.
        let input_frame = self.output_repaint.has_pending_input();
        let now = std::time::Instant::now();
        let window_visible = self.lock.is_none()
            && self
                .ctx
                .as_ref()
                .is_none_or(|ctx| ctx.input(|input| input.viewport().visible().unwrap_or(true)));
        let pump_hidden = now.saturating_duration_since(self.last_hidden_pump) >= HIDDEN_PUMP_INTERVAL;
        let mut pumped_hidden = false;
        let mut visible_drained = false;
        let mut visible_backlog = false;
        let mut hidden_backlog = false;
        let mut hidden_pending = false;
        // Data drained here is painted by the `ui` call that follows this
        // `logic` pass in the same frame. New chunks arriving later use their
        // `TermSink` wake callback, which coalesces output repaints.
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            for pane in &mut tab.panes {
                let visible = window_visible && index == active;
                pane.visible
                    .store(visible, std::sync::atomic::Ordering::Relaxed);
                if !visible {
                    if !pump_hidden {
                        if pane.term_rx.as_ref().is_some_and(|rx| !rx.is_empty()) {
                            hidden_pending = true;
                        }
                        continue;
                    }
                    pumped_hidden = true;
                }
                // The tab on screen is marked seen every frame and does not
                // need this. A background pane takes one snapshot for the
                // whole batch: a control sequence can be split across network
                // chunks, and a chunk of only parameters (`38;5;1m`) contains
                // no control byte at all.
                let mut visible_before: Option<String> = None;
                let mut finished = false;
                {
                    let Some(rx) = pane.term_rx.as_mut() else {
                        continue;
                    };
                    let limit = if visible {
                        if input_frame {
                            MAX_INPUT_CHUNKS_PER_PANE
                        } else {
                            MAX_CHUNKS_PER_PANE
                        }
                    } else {
                        MAX_HIDDEN_CHUNKS
                    };
                    let mut reached_limit = true;
                    for _ in 0..limit {
                        match rx.try_recv() {
                            Ok(TermEvent::ReplayData(bytes)) => {
                                let mut emu = pane.emu.lock().unwrap();
                                if !visible && visible_before.is_none() {
                                    visible_before = Some(emu.visible_text());
                                }
                                emu.feed_replay(&bytes);
                                drop(emu);
                                if visible {
                                    visible_drained = true;
                                }
                            }
                            Ok(TermEvent::Replay { data, truncated }) => {
                                let mut emu = pane.emu.lock().unwrap();
                                if !visible && visible_before.is_none() {
                                    visible_before = Some(emu.visible_text());
                                }
                                if truncated {
                                    log::warn!("the session daemon truncated the screen replay");
                                }
                                // Query replies from the replay are dropped: the
                                // original shell already received them.
                                emu.replay(&data, truncated);
                                drop(emu);
                                if visible {
                                    visible_drained = true;
                                }
                            }
                            Ok(TermEvent::Data(bytes)) => {
                                let mut emu = pane.emu.lock().unwrap();
                                if !visible && visible_before.is_none() {
                                    visible_before = Some(emu.visible_text());
                                }
                                let responses = emu.feed_untracked(&bytes);
                                drop(emu);
                                if !responses.is_empty() {
                                    if let Some(backend) = pane.backend.lock().unwrap().as_ref() {
                                        backend.send(responses);
                                    }
                                }
                                if visible {
                                    visible_drained = true;
                                }
                            }
                            Ok(TermEvent::Closed { exit }) => {
                                // A transport error may already have been
                                // recorded by `poll_connections`; the channel
                                // ending is a consequence, not a better
                                // explanation. Do not overwrite the cause.
                                {
                                    let mut status = pane.status.lock().unwrap();
                                    if !matches!(*status, Status::Failed(_)) {
                                        *status = Status::Closed(exit);
                                    }
                                }
                                pane.pending_input.lock().unwrap().clear();
                                // A shell that has exited has no backend left
                                // to drive. Taking it here releases the daemon
                                // handler, pty fds and connection instead of
                                // retaining them until the tab is closed.
                                if let Some(backend) = pane.backend.lock().unwrap().take() {
                                    backend.close();
                                }
                                if visible {
                                    visible_drained = true;
                                }
                                finished = true;
                                reached_limit = false;
                                break;
                            }
                            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                                reached_limit = false;
                                break;
                            }
                            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                                finished = true;
                                reached_limit = false;
                                break;
                            }
                        }
                    }
                    if reached_limit && !finished && !rx.is_empty() {
                        if visible {
                            visible_backlog = true;
                        } else {
                            hidden_backlog = true;
                        }
                    }
                }
                if finished {
                    pane.term_rx = None;
                }
                if let Some(before) = visible_before {
                    pane.emu.lock().unwrap().note_visible_if_changed(&before);
                }
            }
        }
        if pumped_hidden {
            self.last_hidden_pump = now;
        }
        self.output_repaint.note_output_frame(now, visible_drained);
        if let Some(ctx) = &self.ctx {
            if visible_backlog {
                // The residue is already queued; keep the trailing frame
                // scheduled even though no new wake callback may arrive.
                self.output_repaint.request_later(ctx);
            }
            if hidden_backlog {
                self.output_repaint.request_hidden(ctx, HIDDEN_PUMP_INTERVAL);
            } else if hidden_pending {
                // A frame arrived before the 10 Hz hidden-pane deadline (for
                // example due to input or another pane). Keep the remaining
                // wait scheduled instead of dropping the queued output.
                let waited = now.saturating_duration_since(self.last_hidden_pump);
                let remaining = HIDDEN_PUMP_INTERVAL.saturating_sub(waited);
                self.output_repaint.request_hidden(ctx, remaining);
            }
        }
    }

    fn pump_panes(&mut self) {
        let mut pending = Vec::new();
        let mut local = Vec::new();
        for (index, tab) in self.tabs.iter().enumerate() {
            for (pane, view) in tab.panes.iter().enumerate() {
                if !view.wants_shell {
                    continue;
                }
                // A local view has no transport to wait for: it is started
                // here, straight away. It used to be skipped entirely, because
                // this loop only looked at tabs whose SSH connection slot was
                // filled - and a local tab never fills one.
                if matches!(tab.session.protocol, Protocol::Local) {
                    local.push((index, pane));
                } else if tab.conn.lock().unwrap().is_some()
                    || tab.connect_error.lock().unwrap().is_some()
                {
                    // A split made while the handshake was running has no
                    // connection to ride on yet. It still has to hear about a
                    // failed handshake; otherwise it stays "connecting" for
                    // ever. `start_pane` turns the stored error into Failed.
                    pending.push((index, pane));
                }
            }
        }
        for (index, pane) in pending {
            self.start_pane(index, pane);
        }
        for (index, pane) in local {
            self.start_local_pane(index, pane);
        }
    }

    /// Give one view of a local tab its own shell.
    fn start_local_pane(&mut self, index: usize, pane: usize) {
        #[cfg(unix)]
        let daemon_enabled = self.daemon_enabled;
        // A new local pane gets its daemon id before the first frame. Save it
        // on the next autosave instead of waiting up to five seconds, which is
        // exactly the window in which a crash would lose the shell.
        self.layout_saved = None;
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        let Some(view) = tab.panes.get_mut(pane) else {
            return;
        };
        if !view.wants_shell {
            return;
        }
        view.wants_shell = false;
        // Idempotent: a second caller must not replace a running shell, which
        // would strand the first one with no way to be typed into.
        if view.backend.lock().unwrap().is_some() {
            return;
        }
        // A local restart sets Connecting before calling us, so the `is_live`
        // check in `start_pane` cannot catch keys typed into the dead shell.
        view.pending_input.lock().unwrap().clear();
        let shell = tab.session.local_shell.clone();
        let (cols, rows) = (tab.session.cols, tab.session.rows);
        let script = crate::ui::app::non_empty(&tab.session.startup_script);
        #[cfg(unix)]
        let daemon_id = view.daemon_id.clone();
        let token = view
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);
        let handles = PaneHandles {
            backend: view.backend.clone(),
            pending_input: view.pending_input.clone(),
            status: view.status.clone(),
            alive: view.alive.clone(),
            generation: view.generation.clone(),
            backend_token: view.backend_token.clone(),
            startup_script_owed: view.startup_script_owed.clone(),
        };
        let Some(ctx) = self.ctx.clone() else { return };
        *handles.status.lock().unwrap() = Status::Connecting;
        let (sink, term_rx) =
            Self::term_sink(&ctx, view.visible.clone(), self.output_repaint.clone());
        view.term_rx = Some(term_rx);

        // Attaching to the daemon can wait for a process to start or a socket
        // to answer; it does not belong on the UI thread. The old direct pty
        // stays as the fallback when the daemon cannot be reached. A worker
        // whose pane was restarted or closed while it waited sees a stale
        // token and closes whatever it created instead of installing it.
        #[cfg(unix)]
        if daemon_enabled {
            let thread_sink = sink.clone();
            let thread_ctx = ctx.clone();
            let thread_shell = shell.clone();
            let thread_script = script.clone();
            let thread_handles = handles.clone();
            let spawned = std::thread::Builder::new()
                .name("myterm-local-attach".into())
                .spawn(move || {
                    match crate::daemon::DaemonHandle::attach(
                        &daemon_id,
                        &thread_shell,
                        cols,
                        rows,
                        thread_sink.clone(),
                    ) {
                        Ok(handle) => {
                            if !thread_handles.is_current(token) {
                                abandon_backend(Backend::Daemon(handle));
                                return;
                            }
                            let owed = thread_handles
                                .startup_script_owed
                                .swap(false, std::sync::atomic::Ordering::SeqCst);
                            if handle.created() || owed {
                                if let Some(script) = &thread_script {
                                    handle.send(format!("{script}\r").into_bytes());
                                }
                            }
                            let _ =
                                install_backend(&thread_handles, token, Backend::Daemon(handle));
                        }
                        Err(err) => {
                            if !thread_handles.is_current(token) {
                                return;
                            }
                            log::warn!("session daemon unavailable ({err}); using a direct pty");
                            // The failed attach may already have queued a
                            // replay (and replay chunks). Clear it before the
                            // direct shell paints its own screen.
                            let _ = thread_sink.blocking_send(TermEvent::Replay {
                                data: Vec::new(),
                                truncated: false,
                            });
                            start_direct_local(
                                &thread_shell,
                                cols,
                                rows,
                                thread_script.as_deref(),
                                thread_sink,
                                &thread_handles,
                                token,
                            );
                        }
                    }
                    thread_ctx.request_repaint();
                });
            if spawned.is_err() {
                start_direct_local(&shell, cols, rows, script.as_deref(), sink, &handles, token);
                ctx.request_repaint();
            }
            return;
        }

        start_direct_local(&shell, cols, rows, script.as_deref(), sink, &handles, token);
        ctx.request_repaint();
    }

    /// Open the bookmark editor on a new, unsaved session.
    ///
    /// Every "new bookmark" entry point goes through here: the protocol is
    /// picked inside the dialog, so the caller only decides which one to start
    /// on. Keeping one function means the four menus cannot drift into
    /// different titles for the same dialog.
    fn open_new_bookmark(&mut self, protocol: Protocol) {
        self.editor_origin = None;
        let session = self.store.config.new_session(protocol);
        self.editor = Some(
            dialogs::SessionEditor::new(session, t!("New bookmark"))
                .with_store_passwords(self.store.config.store_passwords),
        );
    }

    /// Start a session exactly like a double-click in the sidebar.
    fn launch(&mut self, mut session: Session) {
        // Nothing to connect to.
        //
        // A remote session with no host is a bookmark that was never filled in.
        // Launching it dialled "", failed, and left a tab behind that the
        // layout saved as if it were a real session - the ghost tab that showed
        // "restored from the previous session" and could not be brought back
        // with Enter.
        if session.protocol.is_remote() && session.host.trim().is_empty() {
            log::warn!("not launching {:?}: no host", session.name);
            return;
        }
        // A bookmark saved before its password was known - or a session whose
        // password was cleared - finds it here. `reconnect` has always done
        // this; `launch` not doing it is why the first connect after opening a
        // bookmark asked for a password the file already held.
        if session.password.is_empty() {
            if let Some(password) = self.store.saved_password(&session) {
                session.password = zeroize::Zeroizing::new(password);
            }
        }
        let index = self.new_tab(session.clone());
        match session.protocol {
            // A local tab has no transport to wait for: the shell starts here
            // and is live by the time this returns, so it must not go through
            // `start_ssh` and try to dial an empty hostname.
            Protocol::Local => self.start_local(index),
            Protocol::Scp => self.start_scp(index),
            _ => self.start_ssh(index),
        }
    }

    /// Open a shell on this machine for a local tab.
    ///
    /// The shell is live by the time this returns - there is no transport to
    /// dial - so unlike `start_ssh` it does not go through the runtime.
    ///
    /// Each view gets its own shell. An SSH split can share one transport and
    /// open a second channel over it, but a local split has no transport to
    /// share: two views onto one pty would show the same screen twice, which
    /// is not what a split is for.
    fn start_local(&mut self, index: usize) {
        let count = match self.tabs.get(index) {
            Some(tab) => tab.panes.len(),
            None => return,
        };
        // One path for every view, so `wants_shell` is cleared in exactly one
        // place. This used to spawn the shells itself and leave the flag set,
        // and `pump_panes` - which now also handles local tabs - spawned a
        // second shell for every view on the next frame. The first pty's
        // output thread kept reading, so that shell lived on with nothing
        // able to type into it and its output going to the same screen: one
        // leaked process, thread and fd per view, per launch.
        for pane in 0..count {
            self.start_local_pane(index, pane);
        }
    }

    /// What is on screen right now, in the shape [`session_state`] keeps.
    fn window_state(&self) -> crate::session_state::WindowState {
        let tabs: Vec<crate::session_state::TabState> = self
            .tabs
            .iter()
            .filter(|tab| Self::is_saved_tab(tab))
            .map(|tab| {
                let mut session = tab.session.clone();
                // The layout is a convenience, not a credential store. The
                // password belongs in sessions.toml, which can be encrypted;
                // this file is plain text on disk, and a saved tab comes back
                // asking for the password like any other reconnect would.
                // Startup scripts and commands are runtime instructions that
                // can carry tokens, so they stay out of the plaintext layout
                // as well.
                session.password.clear();
                session.startup_script.clear();
                session.startup_command.clear();
                // Each view's own orientation, taken from the split that
                // created it. The first view is never a split, so it is flat.
                let panes = (0..tab.panes.len())
                    .map(|index| crate::session_state::PaneState {
                        stacked: index > 0 && split_is_stacked(&tab.splits, index),
                        daemon_id: tab.panes[index].daemon_id.clone(),
                    })
                    .collect();
                crate::session_state::TabState {
                    session,
                    panes,
                    focused: tab.focused,
                    title: tab.title_override.clone(),
                    // The preference, not the frame's state: an idle tab has
                    // the panel closed by design, and saving that would forget
                    // the layout the user actually set up.
                    show_browser: tab.wants_browser,
                    show_sidebar: tab.show_sidebar,
                }
            })
            .collect();
        // The position in what was just saved, not in `self.tabs`.
        //
        // The list above drops tabs that are not worth restoring, so an active
        // tab sitting after one of those was restored one place too far - the
        // keyboard went to a different session than the one on screen. Both
        // sides go through `is_saved_tab`, because a filter that only one of
        // them knew about reintroduced exactly that bug.
        let active = self
            .tabs
            .iter()
            .take(self.active)
            .filter(|tab| Self::is_saved_tab(tab))
            .count()
            .min(tabs.len().saturating_sub(1));
        crate::session_state::WindowState { tabs, active }
    }

    /// Whether a tab is part of the layout that is written to disk.
    ///
    /// One predicate for both the saved list and the saved active index: when
    /// these drifted apart the keyboard landed on a neighbouring session.
    fn is_saved_tab(tab: &Tab) -> bool {
        // A JumpServer tab carries a gateway token in `password`, and the
        // sessions file deliberately never saves those; the layout file must
        // not become the way around that.
        !tab.session.jumpserver
            // A remote tab with no host is not a session: it cannot be
            // connected, so saving it only manufactures a ghost on the next
            // launch. Local tabs have no host by design and pass.
            && (!tab.session.protocol.is_remote() || !tab.session.host.trim().is_empty())
    }

    /// Publish what the watchdog needs to restart into this window.
    ///
    /// Cheap: the same layout builder the five-second autosave uses, plus one
    /// liveness check per tab. Rate-limited because a frozen UI cannot publish
    /// anything, and the snapshot from a second earlier is what a restart
    /// needs - not a fresh one per frame.
    fn publish_recovery(&mut self) {
        if self.read_only {
            return;
        }
        let mut clock = self.recovery_clock.get();
        let due = clock.due();
        self.recovery_clock.set(clock);
        if !due {
            return;
        }
        // Liveness first: it is one lock per tab, while `window_state` clones
        // every session. The comment on `layout_now` notes that this clone is
        // the largest recurring allocation an idle window makes, so it must not
        // happen on the two-second recovery clock as well as on the layout
        // autosave.
        //
        // `window_state` drops tabs the layout will not keep, so liveness has
        // to be collected by the same filter or the flags land on the wrong
        // tabs.
        let live: Vec<bool> = self
            .tabs
            .iter()
            .filter(|tab| Self::is_saved_tab(tab))
            .map(|tab| tab.is_live())
            .collect();
        let signature = self.layout_now();
        if signature == self.recovery_signature && live == self.recovery_live {
            return;
        }
        let state = self.window_state();
        self.recovery_signature = signature;
        self.recovery_live = live.clone();
        crate::recovery::publish(state, live);
    }

    /// Put back the window the watchdog restarted, and reconnect what was
    /// connected.
    ///
    /// The layout is the same `window.toml` shape the ordinary restore uses,
    /// so splits, titles and panel preferences all come back. What differs is
    /// the session state: a tab whose session was live reconnects on its own
    /// instead of waiting for a click, because the user never asked for it to
    /// stop. A tab with no stored password stays idle - a restart must not
    /// turn into a password prompt storm.
    fn recover(&mut self) {
        let Some(file) = crate::recovery::take_requested_recovery() else {
            // Nothing to recover (a manual `--recover`): behave like a normal
            // launch and restore the ordinary layout.
            if let Some(state) = crate::session_state::WindowState::load() {
                let _ = self.restore(state);
            }
            return;
        };
        self.restore_recovery(file);
    }

    fn restore_recovery(&mut self, file: crate::recovery::RecoveryFile) {
        let mut notice = RecoveryNotice {
            report: file.report,
            restarted: true,
            safe_mode: file.safe_mode,
            ..Default::default()
        };
        let mut live: Vec<bool> = file.tabs.iter().map(|tab| tab.live).collect();
        let mut state = crate::session_state::WindowState {
            tabs: file.tabs.into_iter().map(|tab| tab.state).collect(),
            active: file.active,
        };
        if state.tabs.is_empty() {
            // The window that froze had nothing open. `restore` appends, so
            // calling it twice would duplicate everything; pick one source
            // instead. The last layout `window.toml` holds is what the user
            // would expect to come back, and an empty window would read as
            // recovery having lost it.
            if let Some(saved) = crate::session_state::WindowState::load() {
                state = saved;
                // Those tabs were not the ones that froze, so nothing in them
                // is known to have been connected. Sizing this to the state
                // that is actually restored is what keeps the flags aligned
                // with `landed`; leaving the old (empty) list here only
                // happened to work because the loop then ran zero times.
                live = vec![false; state.tabs.len()];
            }
        }
        // A recovery file written by a version before this migration still
        // carries the old interval setting in its tab sessions.
        for tab in &mut state.tabs {
            tab.session.adopt_legacy_keepalive();
        }
        let wanted_active = state.active;
        let landed = self.restore(state);

        for (position, was_live) in live.into_iter().enumerate() {
            let Some(tab) = landed
                .get(position)
                .copied()
                .flatten()
                .and_then(|index| self.tabs.get(index).map(|tab| (index, tab)))
            else {
                notice.unrestored += 1;
                continue;
            };
            let (index, tab) = tab;
            if !was_live {
                continue;
            }
            if tab.session.protocol == Protocol::Local {
                let focused = tab.focused;
                if let Some(tab) = self.tabs.get_mut(index) {
                    for pane in &mut tab.panes {
                        pane.wants_shell = true;
                    }
                }
                self.start_local_pane(index, focused);
                notice.attempted += 1;
                continue;
            }
            if !tab.session.protocol.is_remote() {
                continue;
            }
            if tab.session.password.is_empty()
                && tab.session.private_key.is_empty()
                && !tab.session.use_agent
            {
                notice.no_password += 1;
            } else if self.restart_tab_with(index, false) {
                notice.attempted += 1;
            } else {
                notice.not_started += 1;
            }
        }
        // `restore` already put the keyboard where the layout said; the
        // reconnects above must not have moved it. Re-assert it so the window
        // comes back on the tab the user was looking at - through `landed`,
        // because `restore` may have dropped tabs before that position and a
        // raw index would then select a different session.
        if let Some(Some(index)) = landed.get(wanted_active) {
            self.active = *index;
        } else {
            // The recorded tab was unusable; stay on whatever `restore` chose
            // rather than jumping to a neighbour that happens to share its
            // position.
            self.active = self.active.min(self.tabs.len().saturating_sub(1));
        }
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.pane_mut().view.want_focus = true;
        }
        log::warn!(
            "recovered after a UI stall: {} reconnect attempts started, {} without a saved password, {} tabs not restored, {} reconnect attempts could not start",
            notice.attempted,
            notice.no_password,
            notice.unrestored,
            notice.not_started,
        );
        self.recovery_notice = Some(notice);
    }

    fn show_recovery_banner(&mut self, ui: &mut Ui) {
        if let Some(notice) = &self.recovery_notice {
            if notice.show(ui).clicked() {
                self.recovery_notice = None;
                ui.ctx().request_repaint();
            }
        }
    }

    /// Put back the tabs that were open when the program last closed.
    ///
    /// The tabs come back idle: nothing is dialled until the user asks. A
    /// window restored with eight tabs would otherwise open eight connections
    /// behind a blank window, and a machine that has been off for a week
    /// should not try to reach hosts that may have moved.
    /// Returns one entry per input tab: `Some(index)` where it landed in
    /// `self.tabs`, `None` when the tab was unusable and dropped.
    ///
    /// The recovery path carries a "was connected" flag per tab, and it must
    /// land on the same tab it was recorded for. Addressing by position in
    /// `self.tabs` would be wrong the moment `restore` drops one - the flags
    /// would shift and the window would dial the *next* session instead, which
    /// is worse than not reconnecting at all.
    fn restore(&mut self, state: crate::session_state::WindowState) -> Vec<Option<usize>> {
        let mut landed = Vec::new();
        let wanted_active = state.active;
        for tab_state in state.tabs {
            // A remote tab with no host cannot be connected, so restoring it
            // only brings back something that reads "restored from the previous
            // session" and ignores Enter. Older builds wrote those; they are
            // dropped here rather than kept alive by the next save.
            if tab_state.session.protocol.is_remote() && tab_state.session.host.trim().is_empty() {
                landed.push(None);
                continue;
            }
            // The layout never carried a password - it is plain text - so a
            // restored tab would otherwise ask for one it already has. The
            // saved session with the same host, port and user supplies it, and
            // clicking Connect then just connects.
            let mut session = tab_state.session;
            // Older layouts may still carry a startup script/command. Do not
            // execute it on restore or watchdog recovery; reading the file is
            // as important as writing it cleanly.
            session.startup_script.clear();
            session.startup_command.clear();
            // The layout's id is only a copy, and older builds minted it
            // separately from the sessions file. Resolve it against the store
            // and adopt the store's identity, so the password lookup - and
            // every later write-back - goes to the bookmark the user has.
            if let Some(saved) = self.store.resolve_restored(&session) {
                session.id = saved.id.clone();
            }
            if session.password.is_empty() {
                if let Some(password) = self.store.saved_password(&session) {
                    session.password = zeroize::Zeroizing::new(password);
                }
            }
            let index = self.new_tab(session);
            landed.push(Some(index));
            let Some(tab) = self.tabs.get_mut(index) else {
                continue;
            };
            // A local pane reattaches to the daemon session it had before the
            // restart. Old layouts have no id; a fresh one is generated by
            // `Pane::new` and will be saved with the next snapshot.
            if let Some(first) = tab_state.panes.first() {
                if !first.daemon_id.is_empty() {
                    tab.panes[0].daemon_id = first.daemon_id.clone();
                }
            }
            tab.title_override = tab_state.title;
            // A restored tab is idle, so the panel it had open waits for a
            // connection like the prompt does; the preference is kept so that
            // connecting brings back the layout the user left.
            tab.show_browser = false;
            tab.wants_browser = tab_state.show_browser;
            tab.show_sidebar = tab_state.show_sidebar;
            // One view on the way in, matching `panes`; a tab that had been
            // split gets its extra views back without any of their screens.
            //
            // The tree is rebuilt with `insert_split`, the same helper a live
            // split uses: it wraps the leaf it is given, so three views nest as
            // (0, (1, 2)) and every leaf stays reachable. Building the splits by
            // hand put every one of them at `first = Pane(0)`, which left all
            // the middle views orphaned and undrawn.
            //
            // The count is capped: this file is on disk and plain text, so a
            // truncated or hand-edited one could otherwise ask for thousands of
            // emulators before a single frame is drawn. The cap is the same one
            // a live split obeys.
            for pane in 1..tab_state.panes.len().min(MOST_VIEWS) {
                let scrollback = self.store.config.scrollback;
                let uid = self.uid + 1;
                self.uid = uid;
                let mut restored = Pane::new(
                    uid,
                    &tab.session,
                    scrollback,
                    &self.palette,
                    self.history.clone(),
                    self.store.config.history_suggest,
                );
                if let Some(saved) = tab_state.panes.get(pane) {
                    if !saved.daemon_id.is_empty() {
                        restored.daemon_id = saved.daemon_id.clone();
                    }
                }
                tab.panes.push(restored);
                // The direction it was split in, not always "beside".
                let stacked = tab_state.panes.get(pane).is_some_and(|pane| pane.stacked);
                tab.insert_split(pane - 1, pane, stacked, uid);
            }
            // After the views exist: clamping to the old count would pin the
            // focus at 0 and lose which view the user was actually in.
            tab.focused = tab_state.focused.min(tab.panes.len() - 1);
            if tab.panes.len() > 1 {
                tab.panes[tab.focused].view.want_focus = true;
            }
            // Every view waits for the user: nothing is dialled until the
            // notice's button says so. An SCP tab has no shell to put in that
            // state, so it stays as it was.
            if matches!(tab.kind, TabKind::Terminal) {
                for pane in &mut tab.panes {
                    *pane.status.lock().unwrap() = Status::Idle;
                    pane.wants_shell = false;
                }
            } else {
                *tab.pane().status.lock().unwrap() = Status::Idle;
            }
        }
        if !self.tabs.is_empty() {
            // Resolve the saved active tab through the landing table: a dropped
            // hostless tab before it would otherwise shift the keyboard onto
            // the next tab, not the one the user was looking at.
            let active = landed
                .get(wanted_active)
                .copied()
                .flatten()
                .or_else(|| landed.iter().flatten().copied().next())
                .unwrap_or(0)
                .min(self.tabs.len() - 1);
            self.active = active;
            self.tabs[self.active].pane_mut().view.want_focus = true;
        }
        landed
    }

    /// A bounded output channel for one view.
    ///
    /// The reader waits when the UI has not drained; it never takes the
    /// emulator lock on the connection task. 256 chunks is several megabytes
    /// of headroom while still bounding a runaway `yes`.
    fn term_sink(
        ctx: &Context,
        visible: Arc<std::sync::atomic::AtomicBool>,
        output_repaint: OutputRepaint,
    ) -> (TermSink, tokio::sync::mpsc::Receiver<TermEvent>) {
        let ctx = ctx.clone();
        TermSink::bounded_with_wake(256, move || {
            if visible.load(std::sync::atomic::Ordering::Relaxed) {
                output_repaint.request(&ctx);
            } else {
                // A background pane is drained on the app's 10 Hz timer; asking
                // for a frame per chunk would let it repaint the visible tab at
                // the speed of a hidden `yes`.
                output_repaint.request_hidden(&ctx, HIDDEN_PUMP_INTERVAL);
            }
        })
    }

    /// Connect the tab's transport.
    ///
    /// The first shell rides on the connection from here; any other views the
    /// user split off meanwhile are started by `pump_panes` once the
    /// connection is published.
    fn start_ssh(&mut self, index: usize) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        let session = tab.session.clone();
        let monitor = tab.monitor.clone();
        let conn_slot = tab.conn.clone();
        let error_slot = tab.connect_error.clone();
        let want_shell = matches!(session.protocol, Protocol::Ssh);
        let Some(ctx) = self.ctx.clone() else { return };
        let output_repaint = self.output_repaint.clone();
        // The first view starts as soon as the transport is up.
        let first = tab.panes.first_mut().map(|pane| {
            pane.wants_shell = false;
            let (sink, rx) =
                Self::term_sink(&ctx, pane.visible.clone(), output_repaint.clone());
            pane.term_rx = Some(rx);
            let token = pane
                .generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .wrapping_add(1);
            (
                PaneHandles {
                    backend: pane.backend.clone(),
                    pending_input: pane.pending_input.clone(),
                    status: pane.status.clone(),
                    alive: pane.alive.clone(),
                    generation: pane.generation.clone(),
                    backend_token: pane.backend_token.clone(),
                    startup_script_owed: pane.startup_script_owed.clone(),
                },
                sink,
                token,
            )
        });
        let runtime = self.runtime.clone();
        let prompter = self.prompter.clone();
        let persist_host_keys = !self.read_only;
        runtime.spawn(async move {
            let mut opts = ConnectOptions::from_session(&session, prompter);
            opts.persist_host_keys = persist_host_keys;
            let conn = match Connection::connect(opts).await {
                Ok(conn) => conn,
                Err(err) => {
                    let message = format!("{err:#}");
                    if let Some((pane, _, token)) = &first {
                        if !pane.is_current(*token) {
                            ctx.request_repaint();
                            return;
                        }
                        *pane.status.lock().unwrap() = Status::Failed(message.clone());
                    }
                    *error_slot.lock().unwrap() = Some(message);
                    ctx.request_repaint();
                    return;
                }
            };
            // A restart may have replaced this attempt while the handshake was
            // in flight. Do not publish an old transport over the new tab.
            if let Some((pane, _, token)) = &first {
                if !pane.is_current(*token) {
                    conn.close().await;
                    ctx.request_repaint();
                    return;
                }
            }
            // Publish the authenticated SSH connection before setting up the
            // optional workspace. Workspace forwarding may be unavailable or
            // slow, but must never make the SSH session look disconnected.
            if session.auto_tunnels {
                for tunnel in session.tunnels.clone() {
                    if let Err(err) = conn.start_tunnel(&tunnel).await {
                        log::warn!("tunnel {}: {err}", tunnel.describe());
                    }
                }
            }
            *conn_slot.lock().unwrap() = Some(conn.clone());
            let repaint = ctx.clone();
            if !session.jumpserver {
                monitor.attach(conn.clone(), DEFAULT_INTERVAL, move || {
                    repaint.request_repaint();
                });
            }
            ctx.request_repaint();

            if session.workspace.enabled {
                let workspace_conn = conn.clone();
                let workspace_config = session.workspace.clone();
                let workspace_ctx = ctx.clone();
                tokio::spawn(async move {
                    if let Err(err) = workspace_conn.start_workspace(&workspace_config).await {
                        log::warn!("workspace setup failed; keeping SSH connected: {err:#}");
                    }
                    workspace_ctx.request_repaint();
                });
            }

            if !want_shell {
                // A tab that is only a file browser has no shell to open, but
                // its transport is up - which is what everything else looks at.
                // Leaving the status at `Connecting` made an SFTP tab read as
                // never connected: no live dot, no close confirmation, and
                // `poll_connections` could not notice the transport dying
                // because it only ever demotes a `Running` tab.
                if let Some((pane, _, token)) = &first {
                    if pane.is_current(*token) {
                        *pane.status.lock().unwrap() = Status::Running;
                    }
                }
                ctx.request_repaint();
                return;
            }
            let Some((pane, sink, token)) = first else {
                return;
            };
            let command = non_empty(&session.startup_command);
            match conn
                .shell(session.cols, session.rows, &session.term, command, sink)
                .await
            {
                Ok(handle) => {
                    if let Some(script) = non_empty(&session.startup_script) {
                        let _ = handle.send(format!("{script}\r").into_bytes());
                    }
                    // Install through the same generation gate the local
                    // attach uses: a reconnect started during the handshake
                    // owns the pane and this channel must close instead.
                    let _ = install_backend(&pane, token, Backend::Ssh(handle));
                }
                Err(err) => {
                    if pane.is_current(token) {
                        let mut status = pane.status.lock().unwrap();
                        if !matches!(*status, Status::Failed(_)) {
                            *status = Status::Failed(format!("{err:#}"));
                        }
                    }
                }
            }
            ctx.request_repaint();
        });
    }

    /// Connect and queue the configured SCP transfer.
    fn start_scp(&mut self, index: usize) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        let session = tab.session.clone();
        let monitor = tab.monitor.clone();
        let conn_slot = tab.conn.clone();
        let error_slot = tab.connect_error.clone();
        let status = tab.pane().status.clone();
        // A transfer is not a shell: `pump_panes` would otherwise open one on
        // the connection this task is about to publish.
        for pane in &mut tab.panes {
            pane.wants_shell = false;
        }
        let runtime = self.runtime.clone();
        let prompter = self.prompter.clone();
        let queue = self.queue.clone();
        let persist_host_keys = !self.read_only;
        let Some(ctx) = self.ctx.clone() else { return };

        runtime.spawn(async move {
            let mut opts = ConnectOptions::from_session(&session, prompter);
            opts.persist_host_keys = persist_host_keys;
            let conn = match Connection::connect(opts).await {
                Ok(conn) => conn,
                Err(err) => {
                    let message = format!("{err:#}");
                    *status.lock().unwrap() = Status::Failed(message.clone());
                    *error_slot.lock().unwrap() = Some(message);
                    ctx.request_repaint();
                    return;
                }
            };
            *conn_slot.lock().unwrap() = Some(conn.clone());
            *status.lock().unwrap() = Status::Running;
            let repaint = ctx.clone();
            monitor.attach(conn.clone(), DEFAULT_INTERVAL, move || {
                repaint.request_repaint();
            });
            ctx.request_repaint();
            if session.workspace.enabled {
                let workspace_conn = conn.clone();
                let workspace_config = session.workspace.clone();
                let workspace_ctx = ctx.clone();
                tokio::spawn(async move {
                    if let Err(err) = workspace_conn.start_workspace(&workspace_config).await {
                        log::warn!("workspace setup failed; keeping SSH connected: {err:#}");
                    }
                    workspace_ctx.request_repaint();
                });
            }
            let remote = session.remote_path.clone();
            let local = PathBuf::from(&session.local_path);
            if local.as_os_str().is_empty() || remote.is_empty() {
                ctx.request_repaint();
                return;
            }
            match session.scp_direction {
                crate::config::ScpDirection::Download => {
                    // A local path can live on a hung NFS/CIFS mount. `is_dir`
                    // is blocking I/O, so keep it off this async worker.
                    let local_for_check = local.clone();
                    let is_dir = tokio::task::spawn_blocking(move || local_for_check.is_dir())
                        .await
                        .unwrap_or(false);
                    let dir = if is_dir {
                        local
                    } else {
                        local
                            .parent()
                            .map(PathBuf::from)
                            .unwrap_or_else(|| PathBuf::from("."))
                    };
                    queue.download(conn.clone(), remote, dir, true);
                }
                crate::config::ScpDirection::Upload => {
                    queue.upload(conn.clone(), local, remote, true);
                }
            }
            ctx.request_repaint();
        });
    }

    fn close_tab(&mut self, index: usize) {
        if let Some(tab) = self.tabs.get_mut(index) {
            tab.monitor.stop();
            for pane in &tab.panes {
                if let Some(backend) = pane.backend.lock().unwrap().as_ref() {
                    backend.close();
                }
            }
            if let Some(conn) = tab.conn.lock().unwrap().as_ref() {
                let conn = conn.clone();
                self.runtime.spawn(async move { conn.close().await });
            }
        }
        let closed = self.tabs.remove(index);
        // The confirmation holds an index into `tabs`, and every tab after the
        // one just closed has shifted down. Keeping the old index would close
        // whichever tab is in that slot now, so it is dropped with the tab it
        // was asked about.
        self.confirm_close = None;
        // The drag index points into the list that just changed.
        self.tab_drag = None;
        // Keep the open dialogs bound to the same session, even when the
        // user closes an earlier tab while deciding what to do.
        let remaining_index = |target: usize| match target.cmp(&index) {
            std::cmp::Ordering::Less => Some(target),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(target - 1),
        };
        self.confirm_restart_tab = self.confirm_restart_tab.and_then(remaining_index);
        if let Some(NamePrompt {
            kind: NameKind::RenameTab(target),
            ..
        }) = &mut self.name_prompt
        {
            if let Some(updated) = remaining_index(*target) {
                *target = updated;
            } else {
                self.name_prompt = None;
            }
        }
        self.active = remaining_index(self.active)
            .unwrap_or_else(|| index.min(self.tabs.len().saturating_sub(1)));
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.view.want_focus = true;
        }
        // Closing the last restorable tab explicitly clears the saved layout.
        // The timer and exit paths still preserve it during an empty startup.
        if !self.read_only
            && self.store.config.restore_tabs
            && Self::is_saved_tab(&closed)
            && !self.tabs.iter().any(Self::is_saved_tab)
        {
            // Queue the empty layout through the same writer as every other
            // snapshot. A synchronous write here could finish before an older
            // non-empty snapshot still in the queue, which then restored the
            // tabs the user had just closed.
            self.layout_clear_pending = true;
            match self.window_state().save_to_async(self.store.directory()) {
                Ok(()) => {
                    // The empty layout is queued. If the writer fails, the
                    // error handler turns the pending bit back on.
                    self.layout_clear_pending = false;
                    self.layout_signature = self.layout_now();
                    self.layout_saved = Some(std::time::Instant::now());
                }
                Err(err) => log::warn!("saving the empty window layout: {err}"),
            }
        }
    }

    /// The next stable id for a view, split or tab.
    fn next_uid(&mut self) -> u64 {
        self.uid += 1;
        self.uid
    }

    /// Close one view of a tab; the tab itself goes when its last view does.
    /// Close one view of a split.
    ///
    /// `deliberate` marks a click on the view's own close chip, which is the
    /// confirmation; the shortcut and the menu still ask, because neither is
    /// aimed at a particular view.
    fn close_view(&mut self, index: usize, pane: usize, deliberate: bool) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        let Some(view) = tab.panes.get(pane) else {
            return;
        };
        let live = view.status.lock().unwrap().is_live();
        let last = tab.panes.len() == 1;
        if live && last && self.store.config.confirm_close && !deliberate {
            self.confirm_close = Some(index);
            return;
        }
        // `close_pane` refuses when the view is the only one *or* when the
        // split tree cannot be repaired. Only the first case means the tab
        // should go: treating a refused removal as "last view" would hang up
        // every shell in a tab that still has several.
        if !tab.close_pane(pane) {
            if last {
                self.close_tab(index);
            } else {
                log::warn!("cannot remove view {pane} of tab {index}: split tree is inconsistent");
            }
            return;
        }
        let focused = tab.focused.min(tab.panes.len().saturating_sub(1));
        tab.panes[focused].view.want_focus = true;
        if let Some(ctx) = self.ctx.clone() {
            ctx.request_repaint();
        }
    }

    /// Close every view of a tab except `keep`.
    ///
    /// The survivor is lifted out first and the rest are hung up behind it: a
    /// loop that closed by index while the vector shrank underneath would
    /// close the wrong view whenever the survivor was not the last one.
    fn close_other_views(&mut self, index: usize, keep: usize) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        if keep >= tab.panes.len() {
            return;
        }
        let survivor = tab.panes.swap_remove(keep);
        for pane in tab.panes.drain(..) {
            if let Some(backend) = pane.backend.lock().unwrap().as_ref() {
                backend.close();
            }
        }
        tab.panes.push(survivor);
        // One view means no splits at all - and nothing to broadcast to, so the
        // toggle would be stuck on with no control able to turn it off.
        tab.splits.clear();
        tab.root = Node::Pane(0);
        tab.broadcast = false;
        tab.focused = 0;
        tab.panes[0].view.want_focus = true;
    }

    /// Close every view that sits after `from` in the tab.
    ///
    /// Views are created left to right, so the ones with a higher index are
    /// the part of the layout the user sees to the right of - or below - the
    /// view clicked. The clicked view survives and keeps the keyboard.
    /// Closing from the end backwards is what keeps the indices still to be
    /// closed from moving underneath the loop.
    fn close_views_after(&mut self, index: usize, from: usize) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        if from + 1 >= tab.panes.len() {
            return;
        }
        for pane in (from + 1..tab.panes.len()).rev() {
            // `close_pane` refuses a tree it cannot repair; stopping there
            // keeps the loop from hanging up more shells than it removes.
            if !tab.close_pane(pane) {
                break;
            }
        }
        if tab.panes.is_empty() {
            return;
        }
        tab.focused = from.min(tab.panes.len() - 1);
        tab.panes[tab.focused].view.want_focus = true;
    }
}

/// What a right click on a tab strip entry offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabMenuAction {
    Reconnect,
    Duplicate,
    Edit,
    Rename,
    ToggleBrowser,
    SplitRight,
    SplitDown,
    /// Close from the tab's own X: the click is the confirmation.
    CloseTabHere,
    /// Close from the context menu, which asks first.
    CloseTab,
    CloseOtherTabs,
    CloseTabsRight,
}

/// The menu behind a right click on a tab.
///
/// It carries what a user reaches for while looking at a tab: reopening the
/// connection, a second session on the same host, the session's own settings,
/// splitting the tab into more views, and closing this tab or the ones beside
/// it.
///
/// "Copy SSH connection" is deliberately not here. It writes a command line to
/// the clipboard, which is not what any other entry does, and next to
/// "Duplicate tab" it reads like the same thing twice. The Session menu keeps
/// it for the rare case where the line is wanted in a terminal.
fn tab_menu(ui: &mut Ui, index: usize, action: &mut Option<(usize, TabMenuAction)>) {
    let item = |ui: &mut Ui,
                label: &str,
                action_id: TabMenuAction,
                click: &mut Option<(usize, TabMenuAction)>| {
        if ui.button(label).clicked() {
            *click = Some((index, action_id));
            ui.close();
        }
    };
    item(
        ui,
        t!("Reconnect\tCtrl+Shift+R"),
        TabMenuAction::Reconnect,
        action,
    );
    ui.separator();
    item(ui, t!("Duplicate tab"), TabMenuAction::Duplicate, action);
    item(ui, t!("Edit session"), TabMenuAction::Edit, action);
    item(ui, t!("Rename tab"), TabMenuAction::Rename, action);
    ui.separator();
    item(
        ui,
        t!("Split right\tCtrl+Shift+D"),
        TabMenuAction::SplitRight,
        action,
    );
    item(
        ui,
        t!("Split down\tCtrl+Shift+E"),
        TabMenuAction::SplitDown,
        action,
    );
    item(
        ui,
        t!("Toggle SFTP browser\tCtrl+Shift+B"),
        TabMenuAction::ToggleBrowser,
        action,
    );
    ui.separator();
    item(
        ui,
        t!("Close tab\tCtrl+Shift+W"),
        TabMenuAction::CloseTab,
        action,
    );
    item(
        ui,
        t!("Close other tabs"),
        TabMenuAction::CloseOtherTabs,
        action,
    );
    item(
        ui,
        t!("Close tabs to the right"),
        TabMenuAction::CloseTabsRight,
        action,
    );
}

/// What a terminal says about a session that is no longer running.
///
/// The status bar goes grey and the grid stops moving, which looks a great deal
/// like a session that is still thinking. One that has ended says so where the
/// user is looking instead, and hands over the way back.
fn closed_notice(ui: &Ui, status: &Status, local: bool) -> Option<term_widget::Notice> {
    let (_, warn, bad, idle) = theme::tones(ui);
    let (text, tone) = match status {
        Status::Connecting | Status::Running => return None,
        // A tab brought back from the last run has not dialled anything yet, so
        // it says so where the prompt will appear rather than looking like a
        // session that died.
        Status::Idle => (t!("Restored from the previous session").to_string(), idle),
        // A shell that exits is a courtesy; a peer that hangs up is not.
        Status::Closed(None) if local => (t!("The shell has exited").to_string(), idle),
        Status::Closed(None) => (t!("The connection was closed").to_string(), warn),
        Status::Closed(Some(code)) => (
            t!("The session ended - exit code {0}", code).to_string(),
            if *code == 0 { idle } else { warn },
        ),
        Status::Failed(err) => (err.clone(), bad),
    };
    let again = if local {
        t!("reopen")
    } else if matches!(status, Status::Idle) {
        t!("connect")
    } else {
        t!("reconnect")
    };
    // The whole strip is the target, so the hint says what to do rather than
    // naming a button that is no longer there.
    Some(term_widget::Notice {
        text: t!("{0} - press Enter to {1}", text, again),
        action: Some(again.to_string()),
        tone,
    })
}

fn non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// A cheap fingerprint of the layout, for deciding whether it is worth saving.
///
/// Only what a save would actually change goes in: the tab count, each tab's
/// session name, view count, focused view, title, browser flag and active tab.
/// The signature has to be stable across frames for an unchanged window, so it
/// mixes sources rather than hashing the serialised file, which would allocate
/// a string every five seconds for a window nobody touched.
/// The colour a status dot takes in the theme.
fn status_tone(ui: &Ui, status: &Status) -> Color32 {
    let (good, warn, bad, idle) = theme::tones(ui);
    match status {
        Status::Running => good,
        Status::Connecting => warn,
        Status::Idle => idle,
        Status::Failed(_) => bad,
        Status::Closed(_) => idle,
    }
}

/// One view of a split tab: a focus outline around the well, and a small chip
/// in its corner that names the view and closes it.
///
/// The chip is painted over the well rather than stacked above it: in a split
/// every row is scarce, and a header strip per view would cost four of them.
/// A tab with a single view gets neither - the chrome would only steal pixels
/// from the grid - so this only runs when there is something to tell one view
/// from another.
fn pane_overlay(
    ui: &Ui,
    rect: Rect,
    outline: Color32,
    focused: bool,
    label: &str,
    tone: Color32,
    close_response: &Response,
) {
    let painter = ui.painter();
    if focused {
        painter.rect_stroke(
            rect.shrink(1.0),
            CornerRadius::same(11),
            egui::Stroke::new(1.0, outline),
            StrokeKind::Inside,
        );
    }
    // The chip: a rounded plate with the view's number, its status dot, and the
    // box that closes it. Laid out from the top-right corner inwards.
    let chip = Rect::from_min_size(
        Pos2::new(rect.right() - 62.0, rect.top() + 5.0),
        Vec2::new(56.0, 18.0),
    );
    let (muted, text) = (theme::muted(ui), ui.visuals().text_color());
    painter.rect_filled(chip, CornerRadius::same(9), ui.visuals().window_fill);
    painter.circle_filled(Pos2::new(chip.left() + 9.0, chip.center().y), 3.0, tone);
    painter.text(
        Pos2::new(chip.left() + 16.0, chip.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(10.5),
        if focused { text } else { muted },
    );
    let hovered = close_response.hovered();
    if hovered {
        painter.circle_filled(close_response.rect.center(), 8.0, theme::accent_dim(ui));
    }
    painter.text(
        close_response.rect.center(),
        Align2::CENTER_CENTER,
        "\u{2715}",
        FontId::proportional(9.5),
        if hovered { text } else { muted },
    );
}

/// The hit target of the close box on a view's chip.
fn pane_close_rect(rect: Rect) -> Rect {
    Rect::from_center_size(
        Pos2::new(rect.right() - 16.0, rect.top() + 14.0),
        Vec2::splat(16.0),
    )
}
// ---------------------------------------------------------------------------
// Fonts, metrics and theme
// ---------------------------------------------------------------------------

/// The ranges a terminal grid is painted from.
///
/// A face that lacks one of them hands that cell to a fallback whose advance
/// matches the terminal's only by luck, and everything right of it slides along
/// the row. The Consolas that ships with Windows has no eighth blocks and no
/// braille at all, which is enough to tear apart the boxes and bars a
/// monitoring program paints.
const GRID_RANGES: [(u32, u32); 5] = [
    (0x2500, 0x257F), // box drawing: the panels every dashboard is built from
    (0x2580, 0x259F), // blocks, eighths and shades: bars and sparklines
    (0x25A0, 0x25DF), // geometric shapes: bullets, triangles, quadrants
    (0x2190, 0x2193), // the arrows a status line points with
    (0x2800, 0x28FF), // braille: what btop and friends chart with
];

/// The grid characters outside those ranges: the middle dot, degree sign and
/// plus-minus sign that the DEC special graphics set stands in for.
const GRID_STRAYS: [char; 3] = ['\u{00b7}', '\u{00b0}', '\u{00b1}'];

/// Terminal fonts to try, the most complete first.
///
/// Cascadia Mono ships with Windows Terminal and covers the grid on its own, as
/// do Menlo on macOS and the DejaVu family on Linux. Consolas comes last: it is
/// on every Windows, but it is not a complete terminal face.
const TERMINAL_FONTS: [(&str, &str); 9] = [
    ("Cascadia Mono", r"C:\Windows\Fonts\CascadiaMono.ttf"),
    ("Cascadia Code", r"C:\Windows\Fonts\CascadiaCode.ttf"),
    ("Menlo", "/System/Library/Fonts/Menlo.ttc"),
    ("SF Mono", "/System/Library/Fonts/SFMono-Regular.otf"),
    (
        "DejaVu Sans Mono",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ),
    (
        "Liberation Mono",
        "/usr/share/fonts/liberation-mono/LiberationMono-Regular.ttf",
    ),
    (
        "Noto Sans Mono",
        "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf",
    ),
    (
        "Ubuntu Mono",
        "/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf",
    ),
    ("Consolas", r"C:\Windows\Fonts\consola.ttf"),
];

/// Build the font table: one monospace face that owns the whole grid, then the
/// symbol and East Asian fallbacks, then hand the lot to egui.
fn setup_fonts(cc: &eframe::CreationContext<'_>, family: &str, size: f32) {
    let mut fonts = FontDefinitions::default();
    install_terminal_font(&mut fonts, family, size);
    add_symbol_fallback(&mut fonts);
    if let Some(cjk) = add_cjk_fallback(&mut fonts) {
        tune_cjk_scale(&mut fonts, &cjk, size);
    }
    cc.egui_ctx.set_fonts(fonts);
}

/// Put the chosen monospace face at the head of the terminal family.
///
/// The family named in `config.toml` is tried first, then the candidates in
/// coverage order. A face that owns the whole grid needs nothing else; one that
/// only lacks the glyphs which never meet a neighbour - the eighth blocks, the
/// shades and the braille patterns a chart is drawn from - keeps the row when it
/// is the face that was asked for, and borrows those few from a complete partner
/// scaled onto its column (see `install_grid_partner`). A face that has to borrow
/// box drawing gives way to the next candidate: those meet their neighbours, so
/// a borrowed dash puts a seam through every panel. When nothing installed
/// covers the grid, egui's own embedded Hack heads the family: it needs no file,
/// and its metrics are the same on every machine, which is what a grid wants.
fn install_terminal_font(fonts: &mut FontDefinitions, family: &str, size: f32) {
    let wanted = family.trim().to_lowercase();
    let preferred = TERMINAL_FONTS
        .iter()
        .find(|(name, _)| name.to_lowercase() == wanted);
    if !wanted.is_empty() && preferred.is_none() {
        log::info!("no font file for {wanted} among the terminal candidates");
    }
    let ordered = preferred.into_iter().chain(
        TERMINAL_FONTS
            .iter()
            .filter(move |face| Some(*face) != preferred),
    );
    let grid = grid_glyphs();
    let joined = joined_glyphs();
    let needed = grid.len();
    for face in ordered {
        let (name, path) = *face;
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let data = FontData::from_owned(bytes);
        let covered = face_coverage(name, &data, &grid);
        if covered == needed {
            install_head(fonts, name, data);
            log::info!("terminal font: {name}");
            return;
        }
        let borrowed = needed - covered;
        // The family named in `config.toml` is the one that was asked for, so it
        // keeps the row as long as it can paint every glyph that touches its
        // neighbours; say out loud which few are borrowed rather than leaving it
        // to a debug line nobody enables.
        if Some(*face) == preferred.copied() && face_coverage(name, &data, &joined) == joined.len()
        {
            install_head(fonts, name, data);
            match install_grid_partner(fonts, name, size) {
                Some(partner) => {
                    log::info!("terminal font: {name}, {borrowed} grid glyphs from {partner}")
                }
                None => {
                    log::info!(
                        "terminal font: {name}, {borrowed} grid glyphs left to egui's fallbacks"
                    )
                }
            }
            return;
        }
        let level = if Some(face) == preferred {
            log::Level::Info
        } else {
            log::Level::Debug
        };
        log::log!(
            level,
            "{name} is missing {borrowed} of the {needed} grid glyphs"
        );
    }
    log::info!("terminal font: Hack (embedded)");
}

/// Every character a terminal grid is painted from.
fn grid_glyphs() -> Vec<char> {
    GRID_RANGES
        .iter()
        .flat_map(|(first, last)| *first..=*last)
        .filter_map(char::from_u32)
        .chain(GRID_STRAYS)
        .collect()
}

/// The grid characters a face has to own outright: the box drawing that meets a
/// neighbour across a cell boundary, and the DEC stand-ins, which are painted a
/// cell at a time in the same run as the letters beside them. The rest of the
/// grid - blocks, shades, braille, the odd triangle - sits alone in its cell, so
/// a face may borrow those as long as the borrow costs exactly one column.
fn joined_glyphs() -> Vec<char> {
    (GRID_RANGES[0].0..=GRID_RANGES[0].1)
        .filter_map(char::from_u32)
        .chain(GRID_STRAYS)
        .collect()
}

/// Register `name` as the face the terminal grid is painted from.
fn install_head(fonts: &mut FontDefinitions, name: &str, data: FontData) {
    fonts.font_data.insert(name.to_string(), Arc::new(data));
    let list = fonts.families.entry(FontFamily::Monospace).or_default();
    if !list.iter().any(|face| face.as_str() == name) {
        list.insert(0, name.to_string());
    }
}

/// The size the coverage probe measures a glyph at, in points.
const PROBE_SIZE: f32 = 16.0;

/// How many of `glyphs` `data` paints on its own, with no fallback to lean on.
/// A face that has to borrow a glyph charges nothing for it, so a nonzero
/// advance is what "this face owns this cell" means.
///
/// `FontsView::has_glyph` cannot say. It answers by comparing the face holding
/// the glyph against the face holding the replacement glyph, and a family built
/// from a single face only ever has the second: every glyph the face can paint
/// comes back reported as missing, which once left the terminal on its embedded
/// fallback no matter what was installed.
///
/// A private atlas stands in for the one egui builds, because
/// `Context::set_fonts` only takes effect at the start of the next pass and
/// this has to be settled before the first frame is laid out.
fn face_coverage(name: &str, data: &FontData, glyphs: &[char]) -> usize {
    let font = FontId::monospace(PROBE_SIZE);
    measure(&lone_face(name, data), |fonts| {
        glyphs
            .iter()
            .filter(|ch| fonts.glyph_width(&font, **ch) > 0.0)
            .count()
    })
}

/// A font table holding nothing but `data`, so a probe has no fallback to lean
/// on. See [`face_coverage`] for why the probe has to be a table of one.
fn lone_face(name: &str, data: &FontData) -> FontDefinitions {
    let mut definitions = FontDefinitions::default();
    definitions.font_data.clear();
    definitions.families.clear();
    definitions
        .font_data
        .insert(name.to_string(), Arc::new(data.clone()));
    definitions
        .families
        .insert(FontFamily::Monospace, vec![name.to_string()]);
    definitions
}

/// Queue a complete face behind `head` to paint the grid glyphs it cannot.
///
/// A borrowed glyph is laid out at the fallback's own advance, while one column
/// is worth exactly the advance of the face that owns the row: Consolas charges
/// 0.55 em for a glyph where Cascadia charges 0.59 em, so every borrow lands a
/// twentieth of a column off the grid, and a bar built of eighth blocks turns
/// into a staircase. `FontTweak::scale` moves the whole partner face onto the
/// head's column, which is the only way a borrowed cell sits where the grid put
/// it; the vertical cost of the same scale is a few pixels on a glyph that has
/// no neighbour to line up with.
///
/// Returns the partner's name, or `None` when nothing complete is to be had -
/// a machine with a single font installed, say.
fn install_grid_partner(fonts: &mut FontDefinitions, head: &str, size: f32) -> Option<String> {
    let (name, data) = grid_partner(fonts, head)?;
    let column = advance(fonts, 'M', size);
    let own = advance(&lone_face(&name, &data), 'M', size);
    if column <= 0.0 || own <= 0.0 {
        return None;
    }
    let mut data = data;
    data.tweak = FontTweak {
        scale: (column / own).clamp(0.6, 1.6),
        ..Default::default()
    };
    // Under a name of its own: the same face heads the family outright wherever
    // it covers the grid, and that copy has to keep its own scale.
    let registered = format!("{name} grid");
    fonts.font_data.insert(registered.clone(), Arc::new(data));
    let list = fonts.families.entry(FontFamily::Monospace).or_default();
    if !list.iter().any(|face| face == &registered) {
        let after = list
            .iter()
            .position(|face| face == head)
            .map_or(0, |head| head + 1);
        list.insert(after, registered);
    }
    Some(name)
}

/// The first face able to paint the whole terminal grid, other than `skip`.
///
/// An installed face reads better than a scaled one, so the candidates are
/// walked in coverage order; egui's embedded Hack answers when a machine has
/// nothing else, because it needs no file.
fn grid_partner(fonts: &FontDefinitions, skip: &str) -> Option<(String, FontData)> {
    let needed = grid_glyphs().len();
    for (name, path) in TERMINAL_FONTS {
        if name.eq_ignore_ascii_case(skip) {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let data = FontData::from_owned(bytes);
        if face_coverage(name, &data, &grid_glyphs()) == needed {
            return Some((name.to_string(), data));
        }
    }
    let hack = fonts.font_data.get("Hack")?;
    Some(("Hack".to_string(), hack.as_ref().clone()))
}

/// Run `probe` against a throwaway font atlas built from `definitions`.
fn measure<T>(definitions: &FontDefinitions, probe: impl FnOnce(&mut epaint::FontsView) -> T) -> T {
    let mut atlas = epaint::Fonts::new(epaint::TextOptions::default(), definitions.clone());
    probe(&mut atlas.with_pixels_per_point(1.0))
}

/// The width one character has in `definitions`, in points.
fn advance(definitions: &FontDefinitions, ch: char, size: f32) -> f32 {
    let font = FontId::monospace(size);
    measure(definitions, |fonts| fonts.glyph_width(&font, ch))
}

/// egui's bundled proportional font has no arrows, triangles or dingbats, so
/// every toolbar button using one rendered as an empty box. Segoe UI Symbol
/// covers them all in monochrome; DejaVu is the fallback on Linux.
fn add_symbol_fallback(fonts: &mut FontDefinitions) {
    let candidates: [(&str, &str); 3] = [
        ("Segoe UI Symbol", r"C:\Windows\Fonts\seguisym.ttf"),
        (
            "DejaVu Sans",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ),
        ("Apple Symbols", "/System/Library/Fonts/Apple Symbols.ttf"),
    ];
    install_fallback(fonts, &candidates);
}

/// Chinese dates, file names and program messages need an East Asian face, and
/// its metrics have to be known before it can be kept inside the grid.
fn add_cjk_fallback(fonts: &mut FontDefinitions) -> Option<String> {
    // Cover the layouts used by Kylin, UOS, Debian, Fedora and Arch before
    // falling back to fontconfig. Hard-coding one path meant a missing Noto
    // file turned every Chinese label into a row of boxes.
    let candidates: &[(&str, &str)] = &[
        ("Microsoft YaHei", r"C:\Windows\Fonts\msyh.ttc"),
        ("SimHei", r"C:\Windows\Fonts\simhei.ttf"),
        (
            "Noto Sans CJK SC",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        ),
        (
            "Noto Sans CJK SC",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        ),
        (
            "Noto Sans CJK SC",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        ),
        (
            "Source Han Sans SC",
            "/usr/share/fonts/opentype/source-han-sans/SourceHanSansSC-Regular.otf",
        ),
        (
            "WenQuanYi Micro Hei",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ),
        (
            "WenQuanYi Micro Hei",
            "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        ),
        (
            "WenQuanYi Zen Hei",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        ),
        (
            "Hiragino Sans GB",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
        ),
    ];
    for &(name, path) in candidates {
        if std::path::Path::new(path).exists() && install_fallback_file(fonts, name, path) {
            return Some(name.to_string());
        }
    }
    // Last resort: ask fontconfig for the face it would use for Chinese. The
    // command is local and fast, but it is still a subprocess on the startup
    // path: never let a wedged fontconfig delay the first frame for ever.
    let path = fc_match_cjk_path()?;
    if !std::path::Path::new(&path).exists() {
        log::warn!("no Chinese font was found; labels may show as boxes");
        return None;
    }
    install_fallback_file(fonts, "System CJK", &path).then(|| "System CJK".to_string())
}

/// Keep the East Asian fallback from overflowing the two cells an ideograph is
/// charged, shrinking a face whose glyphs are too wide to fit them.
///
/// The Latin side comes from the terminal face that now heads the family, so
/// both are measured on one scale. A face that fits is left exactly as it is:
/// `FontTweak::scale` is uniform, so scaling an ideograph up to fill its pair
/// of cells stretches it taller as well as wider, and lines of Chinese end up
/// crowded both ways - the characters touching their neighbours and pressing on
/// the rows above and below. Narrower than two cells is not a problem: the pen
/// is snapped back onto the grid after every glyph anyway (see `append_cells`),
/// so the leftover space is simply left where it falls.
fn tune_cjk_scale(fonts: &mut FontDefinitions, name: &str, size: f32) {
    let latin = advance(fonts, 'M', size);

    let mut probe = fonts.clone();
    probe
        .families
        .insert(FontFamily::Monospace, vec![name.to_string()]);
    let cjk = advance(&probe, '\u{7528}', size);

    let scale = (2.0 * latin / cjk).min(1.0);
    if latin <= 0.0 || cjk <= 0.0 || scale >= 1.0 {
        return;
    }
    let Some(current) = fonts.font_data.get(name) else {
        return;
    };
    let mut tweaked = (**current).clone();
    tweaked.tweak = FontTweak {
        scale,
        ..Default::default()
    };
    fonts.font_data.insert(name.to_string(), Arc::new(tweaked));
}

/// Load the first font that exists and queue it behind the UI fonts.
/// Returns its name so callers can tweak it further.
/// Ask fontconfig for the Chinese face, with a hard one-second deadline.
fn fc_match_cjk_path() -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("myterm-fc-match".into())
        .spawn(move || {
            let output = std::process::Command::new("fc-match")
                .args(["-f", "%{file}", "sans-serif:lang=zh-cn"])
                .output();
            let path = output
                .ok()
                .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                .unwrap_or_default();
            let _ = tx.send(path);
        })
        .ok()?;
    match rx.recv_timeout(std::time::Duration::from_secs(1)) {
        Ok(path) => Some(path),
        Err(_) => {
            log::warn!("fc-match did not answer within 1s; continuing without a CJK fallback");
            None
        }
    }
}

fn install_fallback(
    fonts: &mut FontDefinitions,
    candidates: &[(&'static str, &'static str)],
) -> Option<&'static str> {
    let &(name, path) = candidates
        .iter()
        .find(|(_, path)| std::path::Path::new(path).exists())?;
    install_fallback_file(fonts, name, path).then_some(name)
}

/// Load one face and put it behind the UI fonts, ahead of emoji and Noto.
fn install_fallback_file(fonts: &mut FontDefinitions, name: &str, path: &str) -> bool {
    if !fonts.font_data.contains_key(name) {
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        fonts
            .font_data
            .insert(name.to_string(), Arc::new(FontData::from_owned(bytes)));
    }
    for family in [FontFamily::Monospace, FontFamily::Proportional] {
        let list = fonts.families.entry(family).or_default();
        if list.iter().any(|f| f == name) {
            continue;
        }
        // Ahead of the colour-emoji fonts: the emoji-icon font hides most of its
        // shapes behind OpenType ligatures, so egui draws a box for them.
        let at = list
            .iter()
            .position(|f| f.starts_with("Noto") || f.starts_with("emoji"))
            .unwrap_or(list.len());
        list.insert(at, name.to_string());
    }
    true
}

impl App {
    /// Repaint the whole shell with the tokens of the chosen theme.
    fn apply_theme(&self, ctx: &Context) {
        let t = theme::tokens(self.store.config.theme);
        log::info!(
            "theme {:?} dark={} surface={:?} panel_fill={:?}",
            self.store.config.theme,
            t.dark,
            t.surface,
            ctx.global_style().visuals.panel_fill
        );
        theme::apply(
            ctx,
            self.store.config.theme,
            &self.palette,
            self.store.config.font_size,
        );
        // The native caption follows the theme too, through DWM rather than
        // winit or a self-drawn frame.
        #[cfg(target_os = "windows")]
        super::windows_caption::follow(ctx, &theme::tokens(self.store.config.theme));
    }

    /// The shortcut table, defaults plus the user's overrides.
    ///
    /// Rebuilt on demand rather than cached: it is a few dozen string
    /// comparisons, and a cached copy would need invalidating from the settings
    /// window, the config loader and the tests alike.
    fn bindings(&self) -> crate::shortcuts::Bindings {
        crate::shortcuts::Bindings::resolve(&self.store.config.shortcuts)
    }

    fn sync_config(&mut self, ctx: &Context) {
        let lang = resolve_lang(&self.store.config.language);
        if lang != i18n::current() {
            i18n::set(lang);
            ctx.request_repaint();
        }
        let palette = self.store.config.palette();
        let theme = self.store.config.theme;
        let palette_changed = palette != self.palette || theme != self.theme;
        let font = FontId::monospace(self.store.config.font_size);
        let font_changed = font != self.font;
        if palette_changed {
            for tab in &self.tabs {
                for pane in &tab.panes {
                    let mut emu = pane.emu.lock().unwrap();
                    emu.set_palette_colors(palette.foreground, palette.background);
                }
            }
            self.palette = palette;
            self.theme = theme;
        }
        // The font atlas only exists once a frame is being laid out, which is
        // why the grid is measured here rather than in `with_startup`: the
        // first pass takes it, and so does any pass where the face, its size,
        // the requested line spacing or the scale the rows are drawn at has moved.
        let spacing = self.store.config.line_spacing;
        let scale = ctx.pixels_per_point();
        if font_changed || spacing != self.spacing || scale != self.scale || self.grid.cell.y <= 0.0
        {
            self.grid = Grid::measure(ctx, &font, spacing);
            self.spacing = spacing;
            self.scale = scale;
            self.font = font;
            ctx.request_repaint();
        }
        if palette_changed || font_changed {
            self.apply_theme(ctx);
            ctx.request_repaint();
        }
    }
}

// ---------------------------------------------------------------------------
// eframe::App
// ---------------------------------------------------------------------------

impl eframe::App for App {
    /// The colour the window is cleared to before anything is drawn.
    ///
    /// eframe's default is a translucent near-black, which is right for a dark
    /// look and shows through as system grey under a light one - the panels
    /// looked painted on a slab of `#939496` while the dialogs were correctly
    /// light. Clearing to the look's own surface makes the whole window one
    /// ground, and makes the gaps a resized window shows the right colour.
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        // Not `tokens(...).surface.to_normalized_gamma_f32()`: on the glow
        // backend this Mesa build declares ARB_framebuffer_sRGB, and the clear
        // value is then treated as linear while egui paints in gamma space.
        // The two disagree by exactly the sRGB curve - `#F2F4F7` arrived on
        // screen as `#939496` - which is invisible on a dark look and obvious
        // on a light one.
        //
        // Taking the value from `visuals` keeps the clear in step with what
        // egui is actually painting, whichever path the backend takes.
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        // Count UI-thread progress even when eframe skips drawing a frame.
        self.heartbeat.beat();
        #[cfg(target_os = "linux")]
        if let Some(status) = winit::platform::x11::take_xim_notice() {
            use winit::platform::x11::XimNotice;
            if self.terminal_owns_focus(ctx) {
                if let Some(tab) = self.tabs.get_mut(self.active) {
                    tab.pane_mut().view.want_focus = true;
                }
            }
            match status {
                XimNotice::Restored => {
                    if let Some(notice) = self.recovery_notice.as_mut() {
                        notice.ime_failure = None;
                        if !notice.restarted && !notice.safe_mode {
                            self.recovery_notice = None;
                        }
                    }
                }
                XimNotice::Retrying(reason) => {
                    self.recovery_notice.get_or_insert_with(Default::default).ime_failure =
                        Some(format!("{} · {reason}", chrono::Local::now().format("%F %T")));
                }
                XimNotice::StartupUnavailable => {
                    let notice = self.recovery_notice.get_or_insert_with(Default::default);
                    notice.safe_mode = true;
                    notice.ime_failure = Some(format!("{} · startup probe", chrono::Local::now().format("%F %T")));
                }
            }
            ctx.request_repaint();
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            crate::watchdog::request_exit();
        }
        // Everything that starts a transfer spawns onto the runtime, and a drop
        // handled here is one of them: `take_dropped_files` queues an upload
        // the moment a file lands on the window. Tokio panics outside a runtime
        // context, so the guard belongs here as well as in `ui`.
        let _guard = self.runtime.enter();
        self.output_repaint.observe_frame(ctx);
        self.ctx = Some(ctx.clone());
        #[cfg(windows)]
        self.poll_launches(ctx);
        #[cfg(unix)]
        self.poll_handoff(ctx);
        self.poll_prompts();
        if self.poll_connections() {
            // A session that went away is worth announcing now rather than the
            // next time the window is touched.
            ctx.request_repaint();
        }
        // A view split off while its tab was still handshaking joins the
        // session once there is a transport to ride on.
        self.pump_panes();
        self.pump_term_output();
        self.take_dropped_files(ctx);
        self.tick_lock(ctx);
        // Worker answers are not tied to a painted dock. A hidden browser, a
        // tab that is not on screen, or a drop that arrived in `logic` still
        // has to finish; poll every browser here and keep a frame scheduled
        // while something is in flight.
        let queue = self.queue.clone();
        for tab in &mut self.tabs {
            if let Some(browser) = tab.browser.as_mut() {
                browser.poll_background(&queue);
            }
        }
        #[cfg(test)]
        let mut save_errors = if self.suppress_storage_errors {
            Vec::new()
        } else {
            crate::persist::take_errors()
        };
        #[cfg(not(test))]
        let mut save_errors = crate::persist::take_errors();
        #[cfg(test)]
        let conflicts = if self.suppress_storage_errors {
            Vec::new()
        } else {
            crate::persist::take_conflicts()
        };
        #[cfg(not(test))]
        let conflicts = crate::persist::take_conflicts();
        for path in conflicts {
            if path == self.store.sessions_file()
                || path.file_name().and_then(|name| name.to_str()) == Some("history.toml")
            {
                self.store.note_write_conflict();
            }
        }
        if !save_errors.is_empty() {
            let mut shown = Vec::new();
            for (path, error) in save_errors.drain(..) {
                match path.file_name().and_then(|name| name.to_str()) {
                    Some("history.toml") => self.history_written = None,
                    Some("config.toml.bak") => {
                        // The backup has its own timer; marking settings dirty
                        // would also rewrite sessions for an unrelated file.
                        self.backup_retry_at =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
                    }
                    Some("window.toml") => {
                        // The snapshot was submitted but not written. Let the
                        // layout timer build and submit it again, including an
                        // explicit empty layout after the last tab was closed
                        // (the timer otherwise preserves it).
                        self.layout_signature = 0;
                        self.layout_saved = Some(std::time::Instant::now());
                        if !self.tabs.iter().any(Self::is_saved_tab) {
                            self.layout_clear_pending = true;
                        }
                    }
                    _ => self.dirty = true,
                }
                shown.push(format!("{}: {error}", path.display()));
            }
            self.storage_error = Some(format!(
                "{}: {}",
                t!("Could not save settings or sessions"),
                shown.join("; ")
            ));
            ctx.request_repaint();
        }
        if let Some(at) = self.backup_retry_at {
            let now = std::time::Instant::now();
            if now >= at {
                if self.store.retry_config_backup() {
                    let next = now + std::time::Duration::from_secs(30);
                    self.backup_retry_at = Some(next);
                    ctx.request_repaint_after(next - now);
                } else {
                    self.backup_retry_at = None;
                }
            } else {
                ctx.request_repaint_after(at - now);
            }
        }
        if self.background_work() {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
        if let Some(at) = self.follow_retry_at() {
            ctx.request_repaint_after(at.saturating_duration_since(std::time::Instant::now()));
        }
        if self.queue.active() > 0 && !self.show_transfers {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        // A session that is supposed to be running is worth another look even
        // while nobody types: a peer that dies outright can leave the shell
        // waiting for a message that will never arrive, and nothing else would
        // ask for the frame that notices it has gone.
        if self.tabs.iter().any(Tab::is_live) {
            ctx.request_repaint_after(std::time::Duration::from_millis(1_000));
        }
        self.autosave_layout(ctx);
        let vault_busy = self
            .security
            .as_ref()
            .is_some_and(|dialog| dialog.blocks_persistence());
        if !vault_busy && !self.store.sessions_conflicted() {
            self.autosave_history();
        }
        // Keep the watchdog's restart snapshot in step with the window. Done
        // after the layout autosave so a restart and a clean quit agree on what
        // the window looked like.
        self.publish_recovery();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Browser and transfer jobs call `tokio::spawn` straight from the UI.
        let _guard = self.runtime.enter();
        let ctx = ui.ctx().clone();

        // The look is installed on this `Ui` before anything is drawn.
        //
        // eframe builds the root `Ui` from a style it took *before* this call,
        // so writing the style to the context alone dressed the dialogs -
        // which read `ctx.global_style()` - while the panels went on painting
        // with the snapshot the root `Ui` still held. That was the grey slab:
        // `from_gray(148)`, egui's untouched default, beside a correctly
        // themed dialog. Panels inherit a style from their parent `Ui`, so
        // setting it here reaches every one of them.
        let style = theme::style_for(self.store.config.theme, self.store.config.font_size);
        // The root `Ui` covers the panels; dialogs are `Window`s drawn on the
        // `Context` and otherwise keep egui's default dark scroll bars and
        // widget colours beside a light window (the black scrollbar in
        // Settings). Set both.
        ui.set_style(style.clone());
        ctx.set_style_of(egui::Theme::Dark, style.clone());
        ctx.set_style_of(egui::Theme::Light, style);

        self.poll_export_dialog();
        self.sync_config(&ctx);
        self.record_window_size(&ctx);
        self.tick_blink(&ctx);

        // The active tab is the one being looked at, whichever way the user got
        // there - a click, a shortcut, a close. Marking it here means the tab
        // strip never shows a "new output" mark on the tab on screen, and the
        // mark survives only for tabs genuinely in the background.
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.mark_seen();
        }

        // Only a modal that is really blocking takes the keyboard. An error
        // notice is a message, not a lockout: gating shortcuts on it meant one
        // failed save silently killed every shortcut for the rest of the
        // session, with nothing on screen to explain why.
        if self.security.is_none() && !self.lock.is_some() {
            let shortcuts = self.take_shortcuts(&ctx);
            self.run_shortcuts(shortcuts, &ctx);
        }

        // Only the session on screen is worth polling; the others keep their
        // last sample until they come back into view.
        for (index, tab) in self.tabs.iter().enumerate() {
            let idle = index != self.active
                || !self.store.config.show_statusbar
                || self.focus_hides_statusbar
                || !self.store.config.show_server_monitor
                || tab.session.jumpserver;
            tab.monitor.set_paused(idle);
        }

        // The window has no decorations, so the edges that resize it are ours
        // to register. Done before the panels so an edge press is not eaten by
        // a panel border drawn over it.
        caption::resize_margins(&ctx);
        self.menu_bar(ui);
        self.show_recovery_banner(ui);
        if self.store.config.show_statusbar && !self.focus_hides_statusbar {
            self.status_bar(ui);
        }
        // Above the status bar, so the connection state stays the last line on
        // screen while a command is typed.
        self.send_bar_ui(ui);
        // A queued command may be due this frame whatever the bar is doing.
        self.pump_send_queue();
        if self.sidebar_visible() {
            let width = self.store.config.sidebar_width;
            let panel = if self.store.config.sidebar_on_right {
                egui::Panel::right("sidebar")
            } else {
                egui::Panel::left("sidebar")
            };
            // The frame is set explicitly, and from the tokens rather than
            // from `ui.visuals()`: that is the same stale-style trap the
            // central panel fell into.
            let surface = theme::tokens(self.store.config.theme).surface;
            // The width the user dragged to is written back. It was only ever
            // read - `default_size` on every launch - so a resized panel reset
            // itself at the next start, and `sidebar_width` was effectively a
            // constant.
            let shown = panel
                .frame(egui::Frame::new().fill(surface).inner_margin(Margin {
                    top: 0,
                    bottom: 0,
                    left: 0,
                    right: 0,
                }))
                .resizable(true)
                .min_size(160.0)
                .default_size(width)
                .show(ui, |ui| {
                    if self.store.sessions_locked() {
                        ui.label(t!(
                            "Without unlocking, new sessions are temporary and will not be saved."
                        ));
                        if ui.button(tl!("Unlock")).clicked() {
                            self.security =
                                Some(super::security::SecurityDialog::manage(&self.store));
                        }
                        ui.separator();
                    }
                    // Sessions with a live tab light up in the tree.
                    let live: Vec<String> = self
                        .tabs
                        .iter()
                        .filter(|tab| tab.is_live())
                        .map(|tab| tab.session.target())
                        .collect();
                    crate::ui::fill_available(ui, |ui| {
                        let actions =
                            self.sidebar
                                .ui(ui, &self.store.sessions, &self.store.folders, &live);
                        self.apply_sidebar_actions(actions);
                    });
                });
            // The width the user dragged to is written back, but only when the
            // drag ends.
            //
            // Two things go wrong with a per-frame write. The difference from
            // the stored width exceeds 2 px on every frame of a drag, so
            // `dirty` fired continuously and `dialogs()` then wrote
            // config.toml and sessions.toml - each an `atomic_write` with
            // `sync_all` - about sixty times a second. And egui clamps a panel
            // to the space available, so shrinking the window wrote the
            // *clamped* width back and the user's chosen one was gone for good
            // instead of returning when the window widened again.
            let dragging = ui.input(|i| i.pointer.any_down());
            let released = ui.input(|i| i.pointer.any_released());
            let dragged = shown.response.rect.width();
            let room = ui.available_width() + dragged;
            let clamped = dragged + 1.0 >= room && dragged < self.store.config.sidebar_width;
            if !dragging
                && (released || !clamped)
                && (dragged - self.store.config.sidebar_width).abs() > 2.0
            {
                self.store.config.sidebar_width = dragged;
                self.dirty = true;
            }
        }

        // The tokens, not `ui.visuals()`: the outer `Ui` can still be holding
        // the style from before this frame's `sync_config` applied the look,
        // which is what left the panels at egui's default grey while the
        // dialogs were correctly painted.
        let surface = theme::tokens(self.store.config.theme).surface;
        // The vertical strip docks on the same side as the session list, on
        // the inside of it: the two panels then read as one column of chrome
        // instead of the list sliding between the tabs and the terminal.
        let mut tab_side_overlay: Option<Rect> = None;
        if self.side_strip_visible() {
            // Clamped here as well as at the drag: `config.toml` is a text
            // file a hand edit can put anything into, and a width of 4000
            // would leave the terminal a sliver.
            let expanded_width = if self.store.config.tab_side_width.is_finite() {
                self.store.config.tab_side_width.clamp(120.0, 320.0)
            } else {
                168.0
            };
            let auto_collapse = self.store.config.tab_side_auto_collapse;
            // A dock on the same side sits between the strip and the content.
            // Expanding the overlay there would cover the browser and make its
            // right-hand controls unclickable, so the compact strip stays
            // compact until the dock is closed or moved to the other side.
            let dock_on_same_side = self.tabs.get(self.active).is_some_and(|tab| {
                tab.show_browser
                    && tab.kind == TabKind::Terminal
                    && tab.session.protocol.is_remote()
                    && self.store.config.tab_side_on_right == !self.store.config.sftp_on_left
            });
            // Docked inside the session list when both are shown, so the two
            // read as one column. With the list hidden the strip still has to
            // appear - otherwise there would be no way left to change tabs.
            // Its own edge, not the session list's: the list can be hidden,
            // and following it meant the strip could not be moved once the
            // list was gone.
            //
            // The two modes get separate panel ids. egui remembers a panel's
            // last width by id; sharing one would leave the 48px collapsed
            // width behind and clamp the expanded panel to its 120px minimum
            // when auto-collapse is turned off.
            let panel_id = if auto_collapse {
                "tab-side-collapsed"
            } else {
                "tab-side-expanded"
            };
            let panel = if self.store.config.tab_side_on_right {
                egui::Panel::right(panel_id)
            } else {
                egui::Panel::left(panel_id)
            };
            let frame = egui::Frame::new().fill(surface).inner_margin(Margin {
                top: 6,
                bottom: 6,
                left: 4,
                right: 4,
            });
            let shown = if auto_collapse {
                // The panel keeps its collapsed width even while hovered. The
                // expanded strip is an overlay: letting a hover change the
                // layout width resized the terminal PTY, reflowed its lines and
                // made a shell redraw its prompt just because the pointer
                // crossed the tab strip.
                panel
                    .frame(frame)
                    .exact_size(TAB_SIDE_COLLAPSED_WIDTH)
                    .show(ui, |ui| self.tab_side_bar(ui, true))
            } else {
                panel
                    .frame(frame)
                    .resizable(true)
                    .min_size(120.0)
                    .default_size(expanded_width)
                    .show(ui, |ui| self.tab_side_bar(ui, false))
            };
            if auto_collapse {
                if dock_on_same_side {
                    self.tab_side_hovered = false;
                } else {
                    let panel_rect = shown.response.rect;
                    let expanded_rect = if self.store.config.tab_side_on_right {
                        Rect::from_min_size(
                            Pos2::new(panel_rect.right() - expanded_width, panel_rect.top()),
                            Vec2::new(expanded_width, panel_rect.height()),
                        )
                    } else {
                        Rect::from_min_size(
                            panel_rect.min,
                            Vec2::new(expanded_width, panel_rect.height()),
                        )
                    };
                    // Use the layer under the pointer, not raw geometry: a
                    // dialog can cover the strip, and expanding over it would
                    // let the overlay paint and eat clicks above the dialog. A
                    // context menu opened from a tab row is a popup and has to
                    // keep the overlay alive while the pointer is on the menu.
                    let pointer = ui.ctx().pointer_hover_pos();
                    let layer = pointer.and_then(|pos| ui.ctx().layer_id_at(pos));
                    let overlay_layer =
                        egui::LayerId::new(egui::Order::Middle, egui::Id::new("tab-side-overlay"));
                    let over_panel = shown.response.hovered()
                        && layer.is_some_and(|under| under == shown.response.layer_id);
                    let over_overlay = layer == Some(overlay_layer);
                    let hovered = if self.tab_side_hovered {
                        over_panel
                            || over_overlay
                            || ui.ctx().any_popup_open()
                            || (pointer.is_some_and(|pos| expanded_rect.contains(pos))
                                && layer == Some(shown.response.layer_id))
                    } else {
                        over_panel
                    };
                    if hovered != self.tab_side_hovered {
                        self.tab_side_hovered = hovered;
                        ui.ctx().request_repaint();
                    }
                    if hovered {
                        tab_side_overlay = Some(expanded_rect);
                    }
                }
            } else {
                self.tab_side_hovered = false;
                // Same rule as the session list: write the width when the drag
                // ends, never while it is in progress. A width that changes for
                // any other reason is not a choice, so only a release counts.
                let dragged = shown.response.rect.width().clamp(120.0, 320.0);
                if ui.input(|i| i.pointer.any_released())
                    && (dragged - self.store.config.tab_side_width).abs() > 2.0
                {
                    self.store.config.tab_side_width = dragged;
                    self.dirty = true;
                }
            }
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(surface).inner_margin(Margin {
                top: 0,
                bottom: 8,
                left: 8,
                right: 8,
            }))
            .show(ui, |ui| {
                if self.store.config.tab_bar_position == crate::config::TabBarPosition::Top {
                    self.tab_bar(ui);
                }
                // With the tabs on the side there is deliberately no strip
                // here: the menu bar already drags the window, and the old
                // empty band only cost the terminal a row.
                self.tab_content(ui);
            });

        if let Some(rect) = tab_side_overlay {
            self.tab_side_overlay(&ctx, rect, surface);
        }

        self.dialogs(&ctx);
        // Last, so it covers everything the panels and the dialogs drew. A
        // modal already swallows input; drawing it here means the session
        // underneath cannot be read either.
        self.lock_screen(&ctx);
        // A worker started by a click in this frame will not be polled by
        // `logic` again unless something asks for another frame. Schedule one
        // here as well; `logic` covers workers started outside `ui`.
        if self.background_work() {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
        // A floating window takes the keyboard when it opens (so Escape and the
        // first typed characters reach it, not the shell). When the last one
        // closes, hand the keyboard back instead of making the user click the
        // terminal to type again.
        let dialog_open = self.show_settings
            || self.show_transfers
            || self.show_about
            || self.show_history
            || self.show_bookmarks_window
            || self.editor.is_some()
            || self.editor_deleted.is_some()
            || self.name_prompt.is_some()
            || self.send_bar.is_some()
            || self.confirm_close.is_some()
            || self.confirm_folder_delete.is_some()
            || self.confirm_restart_tab.is_some()
            || self.security.is_some()
            || self.lock.is_some();
        if self.dialog_was_open && !dialog_open {
            if let Some(tab) = self.tabs.get_mut(self.active) {
                tab.pane_mut().view.want_focus = true;
            }
        }
        self.dialog_was_open = dialog_open;
        crate::watchdog::mark_first_drawn();
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Stop the watchdog before the synchronous saves below. A slow fsync on
        // a network home must not make the watcher exec `--recover` and reopen
        // the window the user just closed.
        crate::watchdog::request_exit();
        // A normal quit ends daemon-owned local shells. A crash or a watchdog
        // restart never reaches `on_exit`, which is exactly what leaves those
        // shells alive for the next window to reattach to.
        for tab in &self.tabs {
            for pane in &tab.panes {
                if let Some(backend) = pane.backend.lock().unwrap().as_ref() {
                    // A daemon CLOSE must be on the socket before the process
                    // exits, or the daemon sees EOF and keeps the shell alive.
                    backend.close_and_wait(std::time::Duration::from_millis(100));
                }
            }
        }
        // A quit from inside focus mode would otherwise persist the hidden
        // panels, and the next launch would start with everything gone.
        if self.focus_saved.is_some() {
            self.toggle_focus_mode();
        }
        if self.read_only {
            log::debug!("read-only window: not writing the shared profile");
            return;
        }
        let vault_busy = self
            .security
            .as_ref()
            .is_some_and(|dialog| dialog.blocks_persistence());
        if vault_busy {
            // The worker may not have written anything yet; a snapshot from
            // here is still in the old format. The process may exit with the
            // vault unchanged, which is the safe outcome.
            log::debug!("vault change in progress: not writing the old session format");
        } else {
            if self.store.encryption_pending() && !self.store.sessions_conflicted() {
                if let Err(err) = self.store.finish_encryption_pending() {
                    log::warn!("finishing the encryption change: {err}");
                }
            }
            if let Err(err) = self.store.save_async() {
                log::warn!("saving settings: {err}");
            }
        }
        // Both are already written on timers while the window is open; this is
        // the last chance to catch the seconds since the last tick.
        //
        // Skipped when the layout is empty, for the same reason the timer
        // skips it: a window holding only JumpServer tabs produces an empty
        // list, and writing that would erase the layout the user set up.
        // The same rule as the timer: a window that will not restore its tabs
        // does not record them either. Otherwise turning the setting off and
        // back on later brought back whatever was open at the last quit rather
        // than what was there when the setting was turned off.
        if self.store.config.restore_tabs {
            let state = self.window_state();
            if !state.tabs.is_empty() || self.layout_clear_pending {
                if let Err(err) = state.save_to_async(self.store.directory()) {
                    log::warn!("saving the window layout: {err}");
                }
            }
        }
        // A partial encryption migration may have left the vault unlocked but
        // history still in its old cipher state. Adopt the key before the last
        // save, or closing the window would write one plaintext snapshot.
        if !vault_busy && !self.store.sessions_conflicted() {
            self.sync_history_cipher();
            if let Err(err) = self
                .history
                .lock()
                .unwrap()
                .save_async_to(self.store.directory())
            {
                log::warn!("saving the command history: {err}");
            }
        }
        // The writer thread is detached; give it a bounded chance to finish
        // rather than either waiting forever on a dead disk or dropping the
        // last snapshot on every normal quit.
        if !crate::persist::flush(std::time::Duration::from_secs(3)) {
            log::warn!("persistence did not finish within 3s; exiting anyway");
        }
    }
}
// ---------------------------------------------------------------------------
// Background state -> UI
// ---------------------------------------------------------------------------

/// Snapshot of the restart outcome. Translate when drawn so language changes
/// also reach a banner that is already on screen.
#[derive(Default)]
struct RecoveryNotice {
    ime_failure: Option<String>,
    attempted: usize,
    no_password: usize,
    unrestored: usize,
    not_started: usize,
    report: Option<String>,
    /// This launch was restarted after a stall (rather than merely started
    /// without the input method).
    restarted: bool,
    /// The desktop input method was disabled for this launch.
    safe_mode: bool,
}

impl RecoveryNotice {
    fn show(&self, ui: &mut Ui) -> egui::Response {
        egui::Panel::top("recovery-banner")
            .frame(
                egui::Frame::new()
                    .fill(ui.visuals().window_fill)
                    .stroke((1.0, theme::border(ui)))
                    .inner_margin(Margin::symmetric(10, 5)),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let dismiss = ui
                    .with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                        let dismiss = ui.add(egui::Button::new(tl!("Dismiss")).small());
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            let accent = theme::accent(ui);
                            let title = if self.restarted {
                                tl!("Restarted after the window stopped responding")
                            } else if self.ime_failure.is_some() && !self.safe_mode {
                                tl!("Reconnecting to the desktop input method")
                            } else {
                                tl!("Running without the desktop input method")
                            };
                            ui.add(egui::Label::new(RichText::new(title).strong().color(accent)).wrap().selectable(false));
                            if self.safe_mode && self.restarted {
                                ui.add(egui::Label::new(
                                    RichText::new(t!("Input method disabled for this launch"))
                                        .small()
                                        .color(theme::muted(ui)),
                                ).wrap().selectable(false));
                            }
                            if self.restarted {
                                let mut summary = t!("Reconnect attempts started: {0}", self.attempted);
                                for item in [
                                    (self.no_password > 0).then(|| t!("No saved password: {0}", self.no_password)),
                                    (self.unrestored > 0).then(|| t!("Tabs not restored: {0}", self.unrestored)),
                                    (self.not_started > 0).then(|| t!("Reconnect attempts not started: {0}", self.not_started)),
                                ].into_iter().flatten() {
                                    summary.push_str(" · ");
                                    summary.push_str(&item);
                                }
                                ui.add(egui::Label::new(RichText::new(summary).small()).wrap().selectable(false));
                                ui.add(egui::Label::new(
                                    RichText::new(t!(
                                        "Transfers that were in progress were not restored."
                                    ))
                                    .small()
                                    .color(theme::muted(ui)),
                                ).wrap().selectable(false));
                            } else if self.safe_mode {
                                ui.add(egui::Label::new(
                                    RichText::new(t!(
                                        "The input method did not answer. It is disabled for this launch; restart myterm after fixing it to use Chinese input again."
                                    ))
                                    .small(),
                                ).wrap().selectable(false));
                            }
                            if self.ime_failure.is_some() && !self.safe_mode {
                                ui.label(t!("Using local keyboard input while reconnecting to the desktop input method."));
                            }
                        });
                        dismiss
                    })
                    .inner;
                if let Some(detail) = &self.ime_failure {
                    ui.label(RichText::new(detail).small());
                }
                if let Some(path) = &self.report {
                    let report = t!("Report: {0}", path);
                    egui::ScrollArea::vertical()
                        .max_height(42.0)
                        .show(ui, |ui| {
                            ui.add(egui::Label::new(RichText::new(report).monospace().small())
                                .wrap()
                                .selectable(true));
                        });
                }
                dismiss
            })
            .inner
    }
}

/// The text of a log export, captured on a worker while the save dialog is up.
///
/// `all_text_stamped` walks the whole scrollback and mutates the vt100
/// scrollback offset as it goes; doing that on the UI thread held the emulator
/// lock for hundreds of milliseconds (a second at the maximum history size)
/// and stopped the SSH reader at the same time.
struct SavingLog {
    body: Option<Result<String, String>>,
    rx: std::sync::mpsc::Receiver<Result<String, String>>,
    pending: crate::ui::file_dialog::Pending,
    /// The dialog answer, kept while the buffer worker is still busy. Polling
    /// the dialog only when the body was ready meant a cancel waited for the
    /// whole walk.
    answer: Option<crate::ui::file_dialog::Answer>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The file write runs on a worker too; a large log on a dead mount must
    /// not freeze the frame anymore than the buffer walk did.
    writer: Option<std::sync::mpsc::Receiver<(String, Result<(), String>)>>,
}

impl Drop for SavingLog {
    fn drop(&mut self) {
        // Cancelled dialog, closed tab or a second export: stop walking the
        // scrollback. Without this the worker kept taking the emulator lock in
        // 256-row chunks for a file nobody would ever write.
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The screen-lock prompt: what has been typed, and whether it was refused.
struct Lock {
    /// The password typed so far. Cleared after a wrong attempt.
    typed: String,
    /// Set when the last attempt was refused, cleared when typing resumes.
    refused: bool,
}

impl Default for Lock {
    fn default() -> Self {
        Self {
            typed: String::new(),
            refused: false,
        }
    }
}

struct FocusSaved {
    /// One entry per tab that was open when focus mode started, keyed by the
    /// tab's first view. Tabs can be opened and closed while focus mode is on,
    /// and a plain index would then hand a tab someone else's layout.
    tabs: Vec<(u64, bool, bool)>,
    statusbar: bool,
}

/// An application-wide keyboard shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shortcut {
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
    GotoTab(usize),
    Reconnect,
    Settings,
    Transfers,
    Fullscreen,
    FocusMode,
    SendBar,
    History,
    About,
}

/// Application shortcuts.
///
/// A shell swallows most bare `Ctrl` chords (`Ctrl+A` beginning of line,
/// `Ctrl+W` delete word, `Ctrl+T` transpose, `Ctrl+L` clear line, ...),
/// so everything the application owns is `Ctrl+Shift` or `Alt` based and
/// plain `Ctrl` chords are always forwarded to the remote side untouched.
/// The exceptions are `F11`, which no shell wants, and nothing else.
/// What a keypress means to the application.
///
/// The bindings are data now ([`crate::shortcuts`]) so the settings window can
/// change them; what stays here is the positional part - `Alt+1` reaching the
/// first tab - which is a property of the strip rather than a command the user
/// would rename.
fn match_shortcut(
    bindings: &crate::shortcuts::Bindings,
    key: egui::Key,
    m: egui::Modifiers,
) -> Option<Shortcut> {
    use crate::shortcuts::Command;
    // `Alt+digit` is positional: the number *is* the tab.
    if m.alt && !m.ctrl && !m.shift {
        if let Some(shortcut) = tab_number(key) {
            return Some(shortcut);
        }
    }
    let command = bindings.command_for(key, m)?;
    Some(match command {
        Command::NewTab => Shortcut::NewTab,
        Command::NewSession => Shortcut::NewSession,
        Command::CloseTab => Shortcut::CloseTab,
        Command::CloseView => Shortcut::CloseView,
        Command::SplitRight => Shortcut::SplitRight,
        Command::SplitDown => Shortcut::SplitDown,
        Command::Broadcast => Shortcut::Broadcast,
        Command::Find => Shortcut::Find,
        Command::ZoomIn => Shortcut::ZoomIn,
        Command::ZoomOut => Shortcut::ZoomOut,
        Command::ZoomReset => Shortcut::ZoomReset,
        Command::NextView => Shortcut::NextView,
        Command::PrevView => Shortcut::PrevView,
        Command::ToggleBrowser => Shortcut::ToggleBrowser,
        Command::ToggleSidebar => Shortcut::ToggleSidebar,
        Command::Copy => Shortcut::Copy,
        Command::Paste => Shortcut::Paste,
        Command::NextTab => Shortcut::NextTab,
        Command::PrevTab => Shortcut::PrevTab,
        Command::Reconnect => Shortcut::Reconnect,
        Command::Settings => Shortcut::Settings,
        Command::Transfers => Shortcut::Transfers,
        Command::Fullscreen => Shortcut::Fullscreen,
        Command::FocusMode => Shortcut::FocusMode,
        Command::SendBar => Shortcut::SendBar,
        Command::History => Shortcut::History,
        Command::About => Shortcut::About,
    })
}

/// `Alt+1` .. `Alt+9` jump straight to a tab, `Alt+0` to the tenth.
///
/// `Alt` plus a letter is deliberately absent: bash and zsh use `Alt+B`,
/// `Alt+F` and friends to move by word.
fn tab_number(key: egui::Key) -> Option<Shortcut> {
    use egui::Key as K;
    let index = match key {
        K::Num1 => 0,
        K::Num2 => 1,
        K::Num3 => 2,
        K::Num4 => 3,
        K::Num5 => 4,
        K::Num6 => 5,
        K::Num7 => 6,
        K::Num8 => 7,
        K::Num9 => 8,
        K::Num0 => 9,
        _ => return None,
    };
    Some(Shortcut::GotoTab(index))
}

impl App {
    /// When the active view's cwd-probe backoff expires, if following is on.
    fn follow_retry_at(&self) -> Option<std::time::Instant> {
        let tab = self.tabs.get(self.active)?;
        if !tab.show_browser || !tab.follow_cwd_enabled() || !tab.is_live() {
            return None;
        }
        tab.pane().probe_retry_at
    }

    /// Whether a worker or transfer still has an answer to deliver.
    ///
    /// Browser dialogs, local reads, drop checks and transfers all finish on
    /// another thread. Both `logic` and `ui` must keep a frame scheduled, or
    /// the answer waits for the next click.
    fn background_work(&self) -> bool {
        // Only the active tab's focused pane can advance follow. Counting a
        // background pane's probe kept an idle window repainting for ever once
        // the user switched away before the answer arrived.
        let follow_pending = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.panes.get(tab.focused))
            .is_some_and(|pane| {
                pane.cwd_check.is_some() || pane.probe_rx.is_some() || pane.force_probe
            });
        self.saving_log.is_some()
            || self
                .tabs
                .iter()
                .any(|tab| tab.browser.as_ref().is_some_and(Browser::has_pending_work))
            || follow_pending
    }

    fn poll_prompts(&mut self) {
        if let Some(pending) = &self.pending {
            // The engine stopped waiting for this answer (auth timeout or a
            // cancelled connection). Keep the dialog from outliving it.
            if pending.request.reply.is_closed() {
                self.pending = None;
            } else {
                return;
            }
        }
        while self.pending.is_none() {
            let Ok(request) = self.prompts.try_recv() else {
                break;
            };
            // The engine may have given up between queueing the request and
            // this frame; do not draw a dialog whose answer has nowhere to go.
            if request.reply.is_closed() {
                continue;
            }
            let mut request = request;
            if let Some(displayed) = request.displayed.take() {
                // The engine gave up between the closed check above and here.
                if displayed.send(()).is_err() {
                    continue;
                }
            }
            self.pending = Some(Pending {
                request,
                buffer: ChallengeBuffer::default(),
            });
            if let Some(ctx) = self.ctx.clone() {
                ctx.request_repaint();
            }
            break;
        }
    }

    /// Notice a connection that died without saying so, and report whether a
    /// session has just ended.
    ///
    /// A transport killed outright - a laptop closed, a server rebooted, a cable
    /// pulled - can leave the shell channel waiting for a message that will never
    /// come, so no event ever tells the interface the session is over. The
    /// transport itself knows, and it is asked here.
    fn poll_connections(&mut self) -> bool {
        let mut ended = false;
        // Taken out of `self` before the loop borrows `self.tabs`, and put back
        // if no connection turned out to be the one it was typed for.
        let pending_password = self.pending_password.take();
        // Read before the loop borrows `self.tabs`: focus mode hides the panels
        // on purpose, and the reopen below must not fight it.
        let focusing = self.focus_saved.is_some();
        let runtime = self.runtime.clone();
        let mut password_landed = false;
        for tab in &mut self.tabs {
            let slot = tab.conn.lock().unwrap().clone();
            let alive = slot.as_ref().is_some_and(Connection::is_alive);
            // `alive` is false both before the handshake and after the
            // transport dies, and the two mean opposite things: the first must
            // leave the status alone, the second must close it. Only a tab that
            // had a connection to lose can lose it.
            let lost = slot.is_some() && !alive;
            // The SFTP panel a session asked for opens once there is a
            // transport to fill it: a tab that is still dialling, or one that
            // failed, keeps the whole width for the explanation.
            // Not while focus mode is on: it hides the panels deliberately and
            // puts them back on exit. Reopening here made the dock impossible to
            // hide with `Ctrl+Shift+F` on any connected tab.
            if alive && tab.wants_browser && !tab.show_browser && !focusing {
                tab.show_browser = true;
                for pane in &mut tab.panes {
                    pane.follow_checked = false;
                }
            }
            // The transport is up, so a password typed at a prompt for this
            // session is the password that works - this is the first moment
            // that is known to be true, and the reason the save waited.
            if alive {
                // Only the tab that asked. Scanning every tab meant a second
                // connection to the same host - common: two tabs on one machine
                // - counted as success the moment it was alive, so a password
                // typed for a *failing* connection was saved and overwrote one
                // that worked.
                if let Some((uid, _, _)) = &pending_password {
                    if tab.panes.first().is_some_and(|pane| pane.uid == *uid) {
                        password_landed = true;
                    }
                }
            }
            if !lost {
                continue;
            }
            // The transport is gone. Take it out of the slot so the Connect
            // card can appear and a split cannot open a shell on the corpse;
            // ask the actor to hang up, and drop the remote listing/dialog
            // state that belonged to it.
            let reason = slot.as_ref().and_then(Connection::error);
            if let Some(dead) = tab.conn.lock().unwrap().take() {
                let _ = runtime.spawn(async move {
                    dead.close().await;
                });
            }
            if let Some(browser) = tab.browser.as_mut() {
                browser.reset_after_reconnect();
            }
            for pane in &mut tab.panes {
                let mut status = pane.status.lock().unwrap();
                // A shell channel can report its own close before this poll
                // runs. That event has no reason, so upgrade it when the
                // transport knows why it died; a real exit code stays.
                let unexplained_close = matches!(*status, Status::Closed(None)) && reason.is_some();
                if status.is_live() || unexplained_close {
                    // A transport that was killed outright leaves every shell
                    // on it waiting for a message that will never come, and a
                    // file browser with nothing left to list.
                    *status = match &reason {
                        Some(err) => Status::Failed(err.clone()),
                        None => Status::Closed(None),
                    };
                    ended = true;
                }
            }
        }
        if let Some((uid, wanted, secret)) = pending_password {
            // A tab that closed, or whose connection failed, drops the secret:
            // keeping it meant a later successful connection to the same host
            // could still land it.
            let still_dialling = self
                .tabs
                .iter()
                .any(|tab| tab.panes.first().is_some_and(|pane| pane.uid == uid) && !tab.is_live());
            if password_landed {
                self.remember_password(&wanted, &secret);
            } else if still_dialling {
                self.pending_password = Some((uid, wanted, secret));
            }
        }
        ended
    }

    /// Lock the screen when the window has been idle long enough.
    ///
    /// Idle means no key, click or scroll anywhere in the window. Locking hides
    /// what is on screen; it does not close a shell, stop a transfer or touch a
    /// connection, so unlocking returns to exactly the session that was left.
    fn tick_lock(&mut self, ctx: &Context) {
        let minutes = self.store.config.lock_after_minutes;
        if minutes == 0 || self.lock.is_some() {
            return;
        }
        // Locking needs a password to unlock with; without one the screen
        // could never be opened again. A hash whose salt will not decode is
        // the same trap, so the test is "could this lock be opened at all",
        // not "is there a hash".
        if !crate::config::lock_configured(&self.store.config) {
            return;
        }
        let busy = ctx.input(|i| {
            i.pointer.any_down()
                || i.pointer.is_moving()
                || i.events.iter().any(|event| {
                    matches!(
                        event,
                        egui::Event::Key { .. }
                            | egui::Event::Text(_)
                            | egui::Event::MouseWheel { .. }
                            | egui::Event::PointerButton { .. }
                    )
                })
        });
        if busy {
            self.last_input = std::time::Instant::now();
        }
        let idle = self.last_input.elapsed();
        let deadline = std::time::Duration::from_secs(minutes.saturating_mul(60));
        if idle >= deadline {
            self.lock = Some(Lock::default());
            ctx.request_repaint();
            return;
        }
        // Wake up when the deadline arrives rather than polling: a window
        // nothing is happening in should not repaint every frame.
        ctx.request_repaint_after(deadline.saturating_sub(idle));
    }

    /// Draw the lock screen, and open it when the password is right.
    fn lock_screen(&mut self, ctx: &Context) {
        if self.lock.is_none() {
            return;
        }
        // A modal swallows input but leaves the session readable behind it. A
        // lock has to hide the screen as well, so the whole window is painted
        // over first.
        let screen = ctx.content_rect();
        let cover = ctx.global_style().visuals.panel_fill;
        egui::Area::new(egui::Id::new("screen-lock-cover"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                ui.painter().rect_filled(screen, 0.0, cover);
            });
        let mut attempt = false;
        let mut quit = false;
        egui::Modal::new(egui::Id::new("screen-lock")).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.add_space(6.0);
            ui.vertical_centered(|ui| {
                theme::logo(ui, 40.0);
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(tl!("Locked"))
                        .size(18.0)
                        .strong()
                        .color(ui.visuals().text_color()),
                );
                ui.label(
                    egui::RichText::new(tl!("Sessions keep running while the screen is locked"))
                        .size(11.0)
                        .color(theme::muted(ui)),
                );
            });
            ui.add_space(14.0);
            let mut typed = self
                .lock
                .as_ref()
                .map(|l| l.typed.clone())
                .unwrap_or_default();
            let field = ui.add_sized(
                [ui.available_width(), theme::field_height(ui)],
                theme::field(&mut typed).password(true),
            );
            if let Some(lock) = self.lock.as_mut() {
                if typed != lock.typed {
                    // Typing again clears the warning, the way every login box
                    // does - and tells the idle timer the window is in use.
                    lock.typed = typed;
                    lock.refused = false;
                    self.last_input = std::time::Instant::now();
                }
            }
            if !field.has_focus() {
                field.request_focus();
            }
            let refused = self.lock.as_ref().is_some_and(|l| l.refused);
            if refused {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(tl!("Wrong password"))
                        .size(11.0)
                        .color(theme::tones(ui).2),
                );
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if theme::primary(ui, t!("Unlock")).clicked() {
                    attempt = true;
                }
                // A way out that does not need the password. A lock with no
                // escape but the process killer is a lock that can strand a
                // user for good - a forgotten password, or a configuration
                // edited by hand - and closing the window is what they would do
                // anyway.
                if theme::ghost(ui, t!("Quit"))
                    .on_hover_text(t!("Closes myterm; the sessions end"))
                    .clicked()
                {
                    quit = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(tl!("The password is set in Settings"))
                            .size(10.0)
                            .color(theme::faint(ui)),
                    );
                });
            });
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
            if enter && field.has_focus() {
                attempt = true;
                ui.input_mut(|i| {
                    i.events.retain(|event| {
                        !matches!(
                            event,
                            egui::Event::Key {
                                key: egui::Key::Enter,
                                pressed: true,
                                ..
                            }
                        )
                    });
                });
            }
        });
        if attempt {
            let typed = self
                .lock
                .as_ref()
                .map(|l| l.typed.clone())
                .unwrap_or_default();
            if crate::config::lock_accepts(&self.store.config, &typed) {
                self.lock = None;
                self.last_input = std::time::Instant::now();
            } else if let Some(lock) = self.lock.as_mut() {
                lock.refused = true;
                lock.typed.clear();
            }
        }
        if quit {
            // A clean quit: the layout and the saved sessions are written on
            // the way out, exactly as the window's own close button does.
            crate::watchdog::request_exit();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn tick_blink(&mut self, ctx: &Context) {
        let config = &self.store.config;
        if !config.cursor_blink {
            self.cursor_on = true;
            return;
        }
        let now = ctx.input(|i| i.time);
        let interval = config.blink_ms.max(100) as f64 / 1000.0;
        if now - self.blink_at >= interval {
            self.blink_at = now;
            self.cursor_on = !self.cursor_on;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(config.blink_ms));
    }

    fn record_window_size(&mut self, ctx: &Context) {
        let rect = ctx.content_rect();
        self.store.config.window_width = rect.width().max(400.0);
        self.store.config.window_height = rect.height().max(300.0);
    }

    fn take_shortcuts(&self, ctx: &Context) -> Vec<Shortcut> {
        // Whoever holds the keyboard owns it. A terminal wants every keystroke -
        // that is what it is for - but any other focused widget (the send bar's
        // field, a dialog's text box, a search box) is being typed into, and
        // taking `Ctrl+Shift+V` away from it would paste into the remote shell
        // instead. The send bar and the dialogs draw their own shortcuts.
        if ctx.egui_wants_keyboard_input() && !self.terminal_owns_focus(ctx) {
            return Vec::new();
        }
        let bindings = self.bindings();
        let mut found = Vec::new();
        // The chord that was taken, so the `Text` event it also produced can be
        // dropped with it.
        //
        // egui-winit emits `Text` for alt chords too, and by the time the
        // terminal reads the event list the shortcut has already been removed -
        // leaving a bare `Text("[")` whose modifier state is no longer in
        // `i.modifiers`. The terminal's own alt filter therefore never saw it,
        // and every tab switch still typed a bracket into the shell (and into
        // the command history). The two events are one press; both go.
        let mut taken_text: Vec<char> = Vec::new();
        ctx.input_mut(|i| {
            let mut index = 0;
            while index < i.events.len() {
                let hit = match i.events[index] {
                    // A held key repeats; splitting a tab twenty times because
                    // the chord was held for a second is not what anyone meant.
                    egui::Event::Key {
                        key,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } => match_shortcut(&bindings, key, modifiers),
                    _ => None,
                };
                if let Some(shortcut) = hit {
                    if let egui::Event::Key { key, modifiers, .. } = &i.events[index] {
                        if modifiers.alt || modifiers.ctrl || modifiers.command {
                            if let Some(ch) = crate::ui::terminal::printable_of(*key) {
                                taken_text.push(ch);
                            }
                        }
                    }
                    found.push(shortcut);
                    i.events.remove(index);
                } else {
                    index += 1;
                }
            }
            if !taken_text.is_empty() {
                i.events.retain(|event| match event {
                    egui::Event::Text(text) => {
                        !(text.chars().count() == 1
                            && taken_text.contains(&text.chars().next().unwrap_or('\0')))
                    }
                    _ => true,
                });
            }
        });
        found
    }

    /// Whether the focused widget is a terminal grid.
    ///
    /// Each grid records the id its response was given, so this asks the grids
    /// rather than guessing at how egui derives it - a guess was wrong once and
    /// silently disabled every application shortcut while a terminal held the
    /// keyboard.
    fn terminal_owns_focus(&self, ctx: &Context) -> bool {
        let Some(focused) = ctx.memory(|mem| mem.focused()) else {
            return false;
        };
        self.tabs.iter().any(|tab| {
            tab.panes
                .iter()
                .any(|pane| pane.view.focused_id == Some(focused))
        })
    }

    fn run_shortcuts(&mut self, shortcuts: Vec<Shortcut>, ctx: &Context) {
        for shortcut in shortcuts {
            match shortcut {
                Shortcut::NewTab => {
                    // A blank session has no host, so launching it dialled an
                    // empty hostname, failed, and left a tab reading "restored
                    // from the previous session" that the layout then saved -
                    // which is where the ghost tab came from. The shortcut
                    // opens the editor: a tab exists once there is something to
                    // connect to.
                    self.open_new_bookmark(Protocol::Ssh);
                }
                Shortcut::NewSession => self.open_new_bookmark(self.store.config.default_protocol),
                Shortcut::CloseTab => self.close_active_tab(),
                Shortcut::CloseView => self.close_focused_view(),
                Shortcut::SplitRight => self.split_tab(self.active, false),
                Shortcut::SplitDown => self.split_tab(self.active, true),
                Shortcut::Broadcast => {
                    if let Some(tab) = self.tabs.get_mut(self.active) {
                        // Only a tab with more than one view has anything to
                        // broadcast to, so the toggle is inert until then.
                        if tab.panes.len() > 1 {
                            tab.broadcast = !tab.broadcast;
                        }
                    }
                }
                Shortcut::Find => self.toggle_find(),
                Shortcut::ZoomIn => self.zoom_font(1),
                Shortcut::ZoomOut => self.zoom_font(-1),
                Shortcut::ZoomReset => {
                    self.store.config.font_size = crate::config::Config::default().font_size;
                    self.dirty = true;
                }
                Shortcut::NextView => self.cycle_view(1),
                Shortcut::PrevView => self.cycle_view(-1),
                Shortcut::ToggleBrowser => self.toggle_browser(),
                Shortcut::ToggleSidebar => {
                    self.toggle_sidebar();
                }
                Shortcut::Copy => self.copy_selection(ctx),
                Shortcut::Paste => self.paste_clipboard(),
                Shortcut::NextTab => self.cycle_tab(1),
                Shortcut::PrevTab => self.cycle_tab(-1),
                Shortcut::GotoTab(index) => self.goto_tab(index),
                Shortcut::Reconnect => self.reconnect_active(),
                Shortcut::Settings => self.show_settings = true,
                Shortcut::Transfers => self.show_transfers = true,
                Shortcut::Fullscreen => self.toggle_fullscreen(ctx),
                Shortcut::FocusMode => self.toggle_focus_mode(),
                Shortcut::SendBar => self.toggle_send_bar(),
                Shortcut::History => {
                    // One dialog at a time: they are both centred.
                    self.show_about = false;
                    self.show_history = !self.show_history;
                }
                Shortcut::About => {
                    self.show_history = false;
                    self.show_about = !self.show_about;
                }
            }
        }
    }

    /// `F11`: borderless fullscreen, remembered across the toggle.
    fn toggle_fullscreen(&mut self, ctx: &Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    /// `Ctrl+Shift+F`: hide everything but the terminal, and bring it all
    /// back - unchanged - on the next press.
    /// Whether the session list is on screen for the tab in front.
    ///
    /// The front tab carries its own flag so hiding the list for one session
    /// does not hide it for the next. A window with no tabs has no such flag,
    /// and falling through to `false` there hid the list on exactly the screen
    /// that needs it: a fresh install, where the welcome card says to create a
    /// session in a list that was not drawn. With nothing to ask, the stored
    /// preference decides.
    fn sidebar_visible(&self) -> bool {
        match self.tabs.get(self.active) {
            Some(tab) => tab.show_sidebar,
            None => self.store.config.show_sidebar,
        }
    }

    /// Whether the vertical tab strip belongs on screen.
    ///
    /// Gated on the position setting and on there being a tab to show, and
    /// deliberately not on `show_sidebar`: hiding the session list must not
    /// take away the only thing left that can switch tabs.
    fn side_strip_visible(&self) -> bool {
        self.store.config.tab_bar_position == crate::config::TabBarPosition::Side
            && !self.tabs.is_empty()
    }

    /// Show or hide the session list for the tab in front.
    ///
    /// With no tab open the toggle edits the stored preference, so the panel
    /// can be brought back on the welcome screen - the one place a first-run
    /// user has to get to the list from.
    fn toggle_sidebar(&mut self) {
        match self.tabs.get_mut(self.active) {
            Some(tab) => tab.show_sidebar = !tab.show_sidebar,
            None => self.store.config.show_sidebar = !self.store.config.show_sidebar,
        }
        self.dirty = true;
    }

    fn toggle_focus_mode(&mut self) {
        if let Some(saved) = self.focus_saved.take() {
            self.focus_hides_statusbar = false;
            let _ = saved.statusbar;
            // Restored by identity, not by position: tabs opened while focus
            // mode was on are new and have no saved layout, and tabs closed in
            // the meantime must not shift their neighbours' settings onto each
            // other.
            for (uid, browser, sidebar) in saved.tabs {
                if let Some(tab) = self.tab_by_uid_mut(uid) {
                    tab.show_browser = browser;
                    tab.show_sidebar = sidebar;
                    if browser {
                        for pane in &mut tab.panes {
                            pane.follow_checked = false;
                            pane.cwd_check = None;
                            pane.clear_probe();
                            pane.reset_probe_backoff();
                            pane.force_probe = false;
                            pane.probed_cwd = None;
                            pane.prefer_probe = false;
                        }
                    }
                }
            }
        } else {
            self.focus_saved = Some(FocusSaved {
                tabs: self
                    .tabs
                    .iter()
                    .map(|tab| (tab.panes[0].uid, tab.show_browser, tab.show_sidebar))
                    .collect(),
                statusbar: self.store.config.show_statusbar,
            });
            self.focus_hides_statusbar = true;
            for tab in &mut self.tabs {
                tab.show_browser = false;
                tab.show_sidebar = false;
            }
        }
        self.dirty = true;
    }

    /// The tab whose first view has `uid`.
    fn tab_by_uid_mut(&mut self, uid: u64) -> Option<&mut Tab> {
        self.tabs
            .iter_mut()
            .find(|tab| tab.panes.first().is_some_and(|pane| pane.uid == uid))
    }

    /// Start the tab over in place: fresh screens, one new transport, and a
    /// shell in every view the tab has.
    ///
    /// This is what "reconnect" does to a tab that is still on screen, and it
    /// keeps the split layout the user arranged instead of collapsing it into
    /// one view the way closing and reopening the tab would.
    fn restart_tab(&mut self, index: usize) {
        self.restart_tab_with(index, true);
    }

    /// Start a reconnect, optionally without moving the keyboard to the tab.
    /// The result reports whether a start was dispatched, not its outcome.
    fn restart_tab_with(&mut self, index: usize, activate: bool) -> bool {
        let scrollback = self.store.config.scrollback;
        let palette = self.palette.clone();
        let Some(tab) = self.tabs.get_mut(index) else {
            return false;
        };
        if tab.session.protocol.is_remote() && self.ctx.is_none() {
            return false;
        }
        // A transfer holds its own clone of this connection, so tearing the
        // transport down mid-flight would strand the job: it would fail and
        // stay in the queue with nothing to talk to. Refuse rather than
        // corrupt a transfer the user is watching.
        if self.queue.active() > 0 && matches!(tab.session.protocol, Protocol::Scp) {
            log::warn!("not restarting: a transfer is running on this session");
            return false;
        }
        // Hang up whatever was still running before the screens are cleared.
        // An idle restored tab has no backend: it is *connecting* to the
        // session it already had, so it must keep its daemon id. A pane that
        // really had a shell is starting over and gets a new one, which also
        // keeps it from racing the Close sent to the old daemon session.
        let local = tab.session.protocol == Protocol::Local;
        for pane in &mut tab.panes {
            // Invalidate any attach/shell worker still running for this pane,
            // local or SSH. Dropping the old receiver also makes a stale
            // replay write fail instead of leaving it with a sink nobody reads.
            pane.generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            pane.term_rx = None;
            // Keys typed into the shell that is going away must not reach the
            // replacement. The new attach buffers its own input from here on.
            pane.pending_input.lock().unwrap().clear();
            let had_backend = if let Some(backend) = pane.backend.lock().unwrap().take() {
                backend.close();
                true
            } else {
                false
            };
            if had_backend && local {
                pane.daemon_id = uuid::Uuid::new_v4().to_string();
            }
        }
        if let Some(old) = tab.conn.lock().unwrap().take() {
            let runtime = self.runtime.clone();
            runtime.spawn(async move { old.close().await });
        }
        tab.monitor.stop();
        tab.monitor = Monitor::new();
        if let Some(browser) = tab.browser.as_mut() {
            browser.reset_after_reconnect();
        }
        *tab.connect_error.lock().unwrap() = None;
        // A tab whose password came from the layout - which is to say, never -
        // or which was restored before the saved sessions were unlocked, picks
        // it up here: Connect should connect when the password is on file, not
        // ask for it again.
        if tab.session.password.is_empty() {
            if let Some(password) = self.store.saved_password(&tab.session) {
                tab.session.password = zeroize::Zeroizing::new(password);
            }
        }
        let session = tab.session.clone();
        for pane in &mut tab.panes {
            let mut emu = pane.emu.lock().unwrap();
            emu.reset_screen(session.rows.max(2), session.cols.max(2), scrollback);
            emu.set_palette_colors(palette.foreground, palette.background);
            drop(emu);
            *pane.status.lock().unwrap() = Status::Connecting;
            // The screen is new, but the session's settings are not: the
            // history it records into, whether it suggests, and whether the
            // clock gutter is on all belong to the user rather than to the
            // connection. A fresh `State` would drop all three, so the shell
            // would silently stop recording history after any reconnect.
            let keep_history = pane.view.history.clone();
            let keep_suggest = pane.view.suggest;
            let keep_marks = pane.view.show_marks;
            pane.view = term_widget::State::default();
            pane.view.history = keep_history;
            pane.view.suggest = keep_suggest;
            pane.view.show_marks = keep_marks;
            pane.bell_seen = 0;
            pane.probed_cwd = None;
            pane.probed_at = None;
            pane.clear_probe();
            pane.reset_probe_backoff();
            pane.cwd_check = None;
            pane.prefer_probe = false;
            pane.follow_checked = false;
            pane.force_probe = false;
            pane.probe_fallback_osc7 = false;
            pane.last_cwd_tick = 0;
            pane.last_cwd_at = None;
            pane.last_output_tick = 0;
            // Only a shell tab asks for a shell. An SCP tab is a transfer over
            // the same transport; leaving this set would have `pump_panes` open
            // a shell on it the moment the connection appeared - a session
            // nobody can see, reading into an emulator nobody draws.
            // A local view asks for a shell too - its "shell" is the pty
            // itself. SCP/SFTP ride a transport and want none.
            pane.wants_shell = matches!(session.protocol, Protocol::Ssh | Protocol::Local);
        }
        // A reconnect may have given a local pane a fresh daemon id.
        self.layout_saved = None;
        // Connecting a tab the user just clicked brings it to the front; a
        // recovery reconnect of several tabs must not move the keyboard, so
        // the caller says which it is.
        if activate {
            self.active = index;
        }
        match session.protocol {
            // A local tab has no transport to dial. Without this branch it fell
            // into `start_ssh` - after its shell had already been killed above -
            // and tried to connect to an empty hostname, so "reconnect" on a
            // local tab destroyed the shell and left the tab permanently
            // failed. `launch` has always had this branch; `restart_tab` is the
            // one that forgot.
            Protocol::Local => self.start_local(index),
            Protocol::Scp => self.start_scp(index),
            _ => self.start_ssh(index),
        }
        // Views other than the first are picked up by `pump_panes`.
        true
    }

    /// Start the tab on screen over again, in place.
    fn reconnect_active(&mut self) {
        let index = self.active;
        self.restart_tab(index);
    }

    /// Close the view the keyboard is in, on the tab on screen. Doing nothing
    /// when there is no tab is the whole point: this is reachable from a
    /// shortcut, and a fresh start has no tab to close.
    fn close_focused_view(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let pane = tab.focused;
        self.close_view(self.active, pane, false);
    }

    fn cycle_tab(&mut self, delta: isize) {
        if self.tabs.is_empty() {
            return;
        }
        let count = self.tabs.len() as isize;
        self.goto_tab((self.active as isize + delta).rem_euclid(count) as usize);
    }

    /// Step the keyboard between the views of the tab on screen. A tab with a
    /// single view has nothing to step through.
    fn cycle_view(&mut self, delta: isize) {
        let index = self.active;
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        let count = tab.panes.len() as isize;
        if count < 2 {
            return;
        }
        let next = (tab.focused as isize + delta).rem_euclid(count) as usize;
        let old = tab.focused;
        tab.focused = next;
        tab.panes[next].view.want_focus = true;
        self.cancel_follow_for(index, old);
    }

    /// Grow or shrink the terminal font by one point, within sane limits.
    fn zoom_font(&mut self, delta: i32) {
        let size = self.store.config.font_size + delta as f32;
        self.store.config.font_size = size.clamp(8.0, 32.0);
        self.dirty = true;
    }

    /// Write the focused view's whole buffer to a text file.
    ///
    /// The buffer lives only in memory and dies with the tab, so this is the
    /// only way a session outlives the window. Every command's time is written
    /// when the view is showing timestamps; the buffer itself is plain text
    /// either way, because that is what an editor or a `grep` can read.
    fn export_buffer(&mut self) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        // Read the name before borrowing the pane mutably: both live on the
        // same tab, and the borrow checker will not have them at once.
        let session_name = tab.session.name.clone();
        let pane = tab.pane_mut();
        let name = format!(
            "{}-{}.log",
            sanitize_for_filename(&session_name),
            timestamp_for_filename(),
        );
        // The buffer walk and the dialog both run on workers. `all_text_stamped`
        // mutates the vt100 scrollback while it reads it; on the UI thread it
        // held `emu` for the whole walk, stopping the SSH reader as well. The
        // text is captured at click time, as before.
        let emu = std::sync::Arc::clone(&pane.emu);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = std::sync::Arc::clone(&cancel);
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("myterm-export".into())
            .spawn(move || {
                let mut out = String::new();
                let mut cursor = None;
                loop {
                    if worker_cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let (chunk, stale) = match emu.lock() {
                        Ok(mut emu) => {
                            let chunk = emu.export_chunk(&mut cursor, 256);
                            let stale = cursor
                                .as_ref()
                                .is_some_and(|cursor| emu.export_stale(cursor));
                            (chunk, stale)
                        }
                        Err(_) => {
                            let _ =
                                tx.send(Err(t!("The terminal buffer is unavailable").to_string()));
                            return;
                        }
                    };
                    if stale {
                        let _ = tx
                            .send(Err(
                                t!("Terminal output changed during export; try again").to_string()
                            ));
                        return;
                    }
                    out.push_str(&chunk.0);
                    if chunk.1 {
                        let _ = tx.send(Ok(out));
                        return;
                    }
                    // Give the UI a chance to take the lock and draw.
                    std::thread::yield_now();
                }
            });
        if let Err(err) = spawned {
            log::warn!("could not start the export worker: {err}");
            self.notice = Some((
                t!("Could not read the terminal buffer: {0}", err.to_string()).to_string(),
                std::time::Instant::now(),
            ));
            return;
        }
        self.saving_log = Some(SavingLog {
            body: None,
            rx,
            pending: crate::ui::file_dialog::Pending::start(
                crate::ui::file_dialog::Request::Save {
                    title: t!("Export the terminal buffer").to_string(),
                    file_name: name,
                    extension: "log",
                },
            ),
            answer: None,
            cancel,
            writer: None,
        });
    }

    /// Write the buffer once both the worker and the export dialog have
    /// answered. Neither is allowed to block the frame.
    fn poll_export_dialog(&mut self) {
        let Some(mut saving) = self.saving_log.take() else {
            return;
        };
        if saving.writer.is_some() {
            let received = saving.writer.as_ref().expect("checked above").try_recv();
            match received {
                Ok((path, Ok(()))) => {
                    self.notice =
                        Some((t!("Saved {0}", path).to_string(), std::time::Instant::now()));
                    return;
                }
                Ok((path, Err(err))) => {
                    self.notice = Some((
                        t!("Could not write {0}: {1}", path, err).to_string(),
                        std::time::Instant::now(),
                    ));
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.saving_log = Some(saving);
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.notice = Some((
                        t!("The terminal buffer is unavailable").to_string(),
                        std::time::Instant::now(),
                    ));
                    return;
                }
            }
        }
        if saving.answer.is_none() {
            saving.answer = saving.pending.poll();
        }
        if matches!(saving.answer, Some(crate::ui::file_dialog::Answer::Save(_))) {
            // Wait for the buffer worker while keeping the answer.
        } else if saving.answer.is_some() {
            // Cancelled (or an answer that is not a save path): drop the
            // SavingLog, which sets the worker's cancel flag.
            return;
        }
        if saving.body.is_none() {
            match saving.rx.try_recv() {
                Ok(body) => saving.body = Some(body),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.saving_log = Some(saving);
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    saving.body = Some(Err(t!("The terminal buffer is unavailable").to_string()));
                }
            }
        }
        let Some(result) = saving.body.take() else {
            self.saving_log = Some(saving);
            return;
        };
        let body = match result {
            Ok(body) => body,
            Err(err) => {
                self.notice = Some((err, std::time::Instant::now()));
                return;
            }
        };
        let Some(crate::ui::file_dialog::Answer::Save(path)) = saving.answer.take() else {
            // The buffer finished before the dialog; wait for its answer.
            saving.body = Some(Ok(body));
            self.saving_log = Some(saving);
            return;
        };
        let target = path.display().to_string();
        let write_path = path.clone();
        let (write_tx, write_rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("myterm-export-write".into())
            .spawn(move || {
                // Atomic write: a cancelled/failed export must not truncate an
                // existing log.
                let result = crate::config::atomic_write(&write_path, body.as_bytes())
                    .map_err(|err| err.to_string());
                let _ = write_tx.send((target, result));
            });
        if let Err(err) = spawned {
            self.notice = Some((
                t!(
                    "Could not write {0}: {1}",
                    path.display().to_string(),
                    err.to_string()
                )
                .to_string(),
                std::time::Instant::now(),
            ));
        } else {
            saving.writer = Some(write_rx);
            self.saving_log = Some(saving);
        }
    }

    /// Show or hide one tab's SFTP dock, without moving the user to that tab.
    ///
    /// A tab menu can be opened on a tab that is not on screen; toggling its
    /// browser must not silently switch which tab the keyboard is in.
    fn toggle_marks(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            let pane = tab.pane_mut();
            pane.view.show_marks = !pane.view.show_marks;
        }
    }

    fn toggle_browser(&mut self) {
        self.toggle_browser_for(self.active);
    }

    fn toggle_browser_for(&mut self, index: usize) {
        let needs_browser = self
            .tabs
            .get(index)
            .is_some_and(|tab| tab.session.protocol.is_remote() && tab.browser.is_none());
        // Built before `self.tabs` is borrowed: `fresh_browser` reads the
        // config, and the tab borrow would otherwise overlap.
        let seeded = needs_browser.then(|| self.fresh_browser());
        if let Some(tab) = self.tabs.get_mut(index) {
            if tab.session.protocol.is_remote() {
                if let Some(browser) = seeded {
                    tab.browser = Some(browser);
                }
                let opening = !tab.show_browser;
                tab.show_browser = !tab.show_browser;
                if opening {
                    // Re-run the initial no-OSC7 lookup; a dock that was closed
                    // may have missed every directory report.
                    for pane in &mut tab.panes {
                        pane.follow_checked = false;
                    }
                }
                // The user has just said what they want, and that outranks the
                // session's stored preference: without this, closing the panel
                // on a live tab would have `poll_connections` open it again on
                // the next frame.
                tab.wants_browser = tab.show_browser;
            }
        }
    }

    fn copy_selection(&mut self, ctx: &Context) {
        self.copy_selection_of(self.active, ctx);
    }

    /// Copy the selection of one tab's focused view.
    ///
    /// The context menu knows which tab and view it was opened on, so the
    /// action is applied to that one rather than to whatever happens to be
    /// active when the menu closes.
    fn copy_selection_of(&mut self, index: usize, ctx: &Context) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if let Some(selection) = tab.view.selection {
            let text = tab
                .emu
                .lock()
                .unwrap()
                .text_between(selection.start, selection.end);
            if !text.is_empty() {
                ctx.copy_text(text);
            }
        }
    }

    fn paste_clipboard(&mut self) {
        self.paste_into(self.active);
    }

    /// Paste the clipboard into one tab's focused view.
    fn paste_into(&mut self, index: usize) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        // The read is asynchronous; `term_widget::show` polls it and sends
        // the bytes. Waiting here was the old two-second UI freeze.
        tab.pane_mut().view.request_clipboard();
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
    }

    fn close_active_tab(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let index = self.active;
        // Any live view makes the tab live, not only the one the keyboard is
        // in: `Tab` derefs to the focused pane, so asking that pane would hang
        // up a background view's live shell without a word.
        let live = self.tabs.get(index).is_some_and(|tab| tab.is_live());
        if live && self.store.config.confirm_close {
            self.confirm_close = Some(index);
            return;
        }
        self.close_tab(index);
    }

    /// The tab strip shortcuts, kept separate so the tests can prove that a
    /// bare `Ctrl` chord always reaches the shell.
    fn goto_tab(&mut self, index: usize) {
        if index < self.tabs.len() {
            if index != self.active {
                let old = self.tabs[self.active].focused;
                self.cancel_follow_for(self.active, old);
            }
            self.active = index;
            self.tabs[index].pane_mut().view.want_focus = true;
            // Looking at a tab is what clears its "something new" mark.
            self.tabs[index].mark_seen();
        }
    }

    fn apply_sidebar_actions(&mut self, actions: sidebar::Actions) {
        if actions.swap_side {
            self.store.config.sidebar_on_right = !self.store.config.sidebar_on_right;
            self.dirty = true;
        }
        if actions.hide {
            self.toggle_sidebar();
        }
        for index in actions.connect {
            if let Some(session) = self.store.sessions.get(index).cloned() {
                self.launch(session);
            }
        }
        if let Some(index) = actions.edit {
            if let Some(session) = self.store.sessions.get(index).cloned() {
                self.editor_origin = Some(session.clone());
                self.editor = Some(
                    dialogs::SessionEditor::new(session, t!("Session properties"))
                        .with_store_passwords(self.store.config.store_passwords),
                );
            }
        }
        if let Some(index) = actions.duplicate {
            if let Some(mut session) = self.store.sessions.get(index).cloned() {
                session.name = t!("{0} (copy)", session.name);
                session.id = crate::config::new_session_id();
                // A copy is a different bookmark, so it needs its own
                // identity. Sharing the id made the original and the copy the
                // same record as far as `is_same_session`, `password_slot` and
                // the editor were concerned - a password typed for the copy
                // could be written into the original - and `parse_sessions`
                // silently re-ided the second one on the next load, so the
                // relation changed across a restart.

                self.store.sessions.push(session);
                self.dirty = true;
            }
        }
        if let Some(index) = actions.delete {
            let editing = self.editor_origin.as_ref().is_some_and(|origin| {
                self.store
                    .sessions
                    .get(index)
                    .is_some_and(|saved| Store::is_same_session(saved, origin))
            });
            if editing {
                self.storage_error =
                    Some(t!("Close the bookmark editor before deleting this session").to_string());
            } else {
                self.store.remove(index);
                self.dirty = true;
            }
        }
        if let Some((protocol, folder)) = actions.new_session {
            self.open_new_bookmark(protocol);
            if let Some(editor) = &mut self.editor {
                editor.session.folder = folder;
            }
        }
        if let Some(folder) = actions.new_folder {
            let title = if folder.is_empty() {
                t!("New folder").to_string()
            } else {
                t!("New folder in {0}", folder)
            };
            let value = if folder.is_empty() {
                t!("New folder").to_string()
            } else {
                format!("{folder}/{}", t!("New folder"))
            };
            self.name_prompt = Some(NamePrompt {
                title,
                value,
                kind: NameKind::NewFolder,
            });
        }
        if let Some(folder) = actions.rename_folder {
            self.name_prompt = Some(NamePrompt {
                title: t!("Rename {0}", folder),
                value: folder.clone(),
                kind: NameKind::RenameFolder(folder),
            });
        }
        if let Some(folder) = actions.delete_folder {
            // Counted before asking: a folder with nothing in it needs no
            // warning, and one with twelve bookmarks needs the number.
            let inside = self.store.sessions_in(&folder).len();
            if inside == 0 {
                self.store.delete_folder(&folder);
                self.dirty = true;
            } else {
                self.confirm_folder_delete = Some((folder, inside));
            }
        }
        if let Some((index, folder)) = actions.move_to {
            if self.store.move_session(index, &folder) {
                self.dirty = true;
            }
        }
        if let Some((from, insert_before, folder)) = actions.reorder {
            if self
                .store
                .reorder_session(from, insert_before, Some(&folder))
            {
                self.dirty = true;
            }
        }
        if actions.open_settings {
            self.show_settings = true;
        }
    }
}
// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

impl App {
    fn menu_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        // The window is undecorated, so this strip is both the caption and the
        // menus: the app name, the menus, then the drag area and the window
        // buttons. One row instead of two.
        egui::Panel::top("menubar")
            .frame(theme::bar(ui).inner_margin(Margin {
                top: 0,
                bottom: 0,
                left: 0,
                right: 0,
            }))
            .show(ui, |ui| {
                let bar_height = caption::STRIP;
                let full = ui.available_rect_before_wrap();
                let bar = Rect::from_min_size(
                    full.min,
                    Vec2::new(full.width(), bar_height.min(full.height())),
                );
                let maximized = caption::is_maximized(&ctx);

                // The four zones are worked out in `caption::Zones`, which is
                // testable on its own; here they are only drawn into.
                let zones = caption::Zones::split(bar);
                let (title, menus, drag, buttons) =
                    (zones.title, zones.menus, zones.drag, zones.buttons);

                // The title zone holds only the logo now, and the whole of it
                // drags the window. The drag is registered after the logo is
                // drawn, so the press belongs to the strip rather than to a
                // painted glyph.
                crate::ui::fill_rect(
                    ui,
                    title,
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| caption::title(ui, maximized),
                );
                let logo = caption::drag_named(ui, title, "caption-title-drag");
                // Every stretch of the menu row that no title claimed drags the
                // window.
                //
                // The old code registered one strip from where the menus
                // *stopped* to the reserved drag area, which left the gaps
                // The menu row drags the window, and the titles still click.
                //
                // `hit_test_on_close` has exactly the case wanted here: a
                // pure-drag rect that contains a pure-click rect, with the drag
                // one registered *earlier*. That resolves to
                // `click: Some(title), drag: Some(strip)` - the button gets the
                // click, the bar gets the drag. Registered later, the same strip
                // is "a drag-only widget on top", and egui deliberately drops
                // the click underneath it (`click: None`), which is why the
                // menus stopped opening.
                //
                // Draw the menus, then start the drag handle where they end.
                //
                // Covering the whole row was tried and is wrong: egui hands the
                // press to whichever widget the hit test prefers, and a strip
                // over the titles either swallowed their clicks or, registered
                // the other way round, swallowed the drag. Neither the cursor
                // nor `min_rect()` could say where the titles stop because
                // `MenuBar::ui` stretches its child to `available_width`, so
                // `menu_entries` reports the buttons' own rects itself and
                // returns the right-most edge.
                let menus_right = crate::ui::fill_rect(
                    ui,
                    menus,
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        egui::MenuBar::new()
                            .ui(ui, |ui| self.menu_entries(ui))
                            .inner
                    },
                );
                let menus_blank = Rect::from_min_max(
                    Pos2::new(menus_right.max(menus.left()), menus.top()),
                    Pos2::new(drag.left(), menus.bottom()),
                );
                let blank = caption::drag_named(ui, menus_blank, "caption-menus-drag");
                let dragged = caption::drag_area(ui, drag);
                let actions = caption::buttons(ui, buttons, maximized);
                if logo.minimize || blank.minimize || dragged.minimize || actions.minimize {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                if logo.maximize || blank.maximize || dragged.maximize || actions.maximize {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
                if actions.close {
                    crate::watchdog::request_exit();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                ui.advance_cursor_after_rect(bar);
                caption::separator(ui, bar);
            });
    }

    /// The menus themselves, so the caption strip and any future home for them
    /// share one definition.
    /// Draw the menus and report where the last one ends, so the blank after
    /// them can be a drag handle without covering the titles.
    /// Open the settings window on one of its pages.
    ///
    /// The page index lives on the context (see `dialogs::settings_dialog`), so
    /// writing it here is enough: the window reads it on its next frame.
    fn open_settings_at(&mut self, ui: &Ui, page: usize) {
        self.show_settings = true;
        ui.ctx()
            .memory_mut(|mem| mem.data.insert_temp(egui::Id::new("settings-page"), page));
    }

    fn menu_entries(&mut self, ui: &mut Ui) -> f32 {
        let ctx = ui.ctx().clone();
        let mut right = ui.cursor().left();
        let (button, _) = egui::menu::MenuButton::new(tl!("Session")).ui(ui, |ui| {
            // The list first, and always reachable: it is where a saved
            // session is opened from, and on a window with no tabs it
            // was the one thing the menu did not offer.
            let listed = self.sidebar_visible();
            if ui
                .add(egui::Button::new(tl!("View bookmarks\tCtrl+Shift+H")).selected(listed))
                .on_hover_text(t!("Show or hide the list of saved sessions"))
                .clicked()
            {
                self.toggle_sidebar();
                ui.close();
            }
            if ui
                .button(tl!("Manage bookmarks..."))
                .on_hover_text(t!("Edit, duplicate or delete a saved session"))
                .clicked()
            {
                self.show_bookmarks_window = true;
                ui.close();
            }
            ui.separator();
            // One entry. The protocol - SSH, SFTP, SCP or a local
            // shell - is the first field of the dialog that follows,
            // so asking which kind first was a menu that only ever
            // opened the same form.
            if ui.button(tl!("New bookmark...\tCtrl+Shift+N")).clicked() {
                let session = self.store.config.new_session(Protocol::Ssh);
                self.editor_origin = None;
                self.editor = Some(
                    dialogs::SessionEditor::new(session, t!("New bookmark"))
                        .with_store_passwords(self.store.config.store_passwords),
                );
                ui.close();
            }
            ui.separator();
            if ui.button(tl!("Reconnect\tCtrl+Shift+R")).clicked() {
                self.reconnect_active();
                ui.close();
            }
            if ui.button(tl!("Copy SSH connection")).clicked() {
                if let Some(tab) = self.tabs.get(self.active) {
                    if let Some(text) = connection_string(&tab.session) {
                        ctx.copy_text(text);
                    }
                }
                ui.close();
            }
            if ui.button(tl!("Close tab\tCtrl+Shift+W")).clicked() {
                self.close_active_tab();
                ui.close();
            }
        });
        right = right.max(button.rect.right());

        let (button, _) = egui::menu::MenuButton::new(tl!("Terminal")).ui(ui, |ui| {
            if ui.button(tl!("Copy\tCtrl+Shift+C")).clicked() {
                self.copy_selection(&ctx);
                ui.close();
            }
            if ui.button(tl!("Paste\tCtrl+Shift+V")).clicked() {
                self.paste_clipboard();
                ui.close();
            }
            ui.separator();
            if ui
                .button(tl!("Toggle SFTP browser\tCtrl+Shift+B"))
                .clicked()
            {
                self.toggle_browser();
                ui.close();
            }
            ui.separator();
            if ui.button(tl!("Find in terminal\tCtrl+Shift+G")).clicked() {
                self.toggle_find();
                ui.close();
            }
            if ui.button(tl!("Zoom in\tCtrl+Alt+=")).clicked() {
                self.zoom_font(1);
                ui.close();
            }
            if ui.button(tl!("Zoom out\tCtrl+Alt+-")).clicked() {
                self.zoom_font(-1);
                ui.close();
            }
            if ui.button(tl!("Reset zoom\tCtrl+Alt+0")).clicked() {
                self.store.config.font_size = crate::config::Config::default().font_size;
                self.dirty = true;
                ui.close();
            }
            ui.separator();
            if ui
                .button(t!("Export log..."))
                .on_hover_text(t!("Saves this view's whole buffer, scrollback included"))
                .clicked()
            {
                self.export_buffer();
                ui.close();
            }
            let showing = self
                .tabs
                .get(self.active)
                .is_some_and(|tab| tab.pane().view.show_marks);
            let label = if showing {
                t!("Hide timestamps")
            } else {
                t!("Show timestamps")
            };
            if ui
                .button(label)
                .on_hover_text(t!(
                    "Times are recorded either way; exports always include them"
                ))
                .clicked()
            {
                self.toggle_marks();
                ui.close();
            }
            ui.separator();
            if ui.button(tl!("Split right\tCtrl+Shift+D")).clicked() {
                self.split_tab(self.active, false);
                ui.close();
            }
            if ui.button(tl!("Split down\tCtrl+Shift+E")).clicked() {
                self.split_tab(self.active, true);
                ui.close();
            }
            if ui.button(tl!("Close view\tCtrl+Shift+X")).clicked() {
                self.close_focused_view();
                ui.close();
            }
            let broadcasting = self.tabs.get(self.active).is_some_and(|tab| tab.broadcast);
            if ui
                .add_enabled(
                    self.tabs
                        .get(self.active)
                        .is_some_and(|tab| tab.panes.len() > 1),
                    egui::Button::new(t!("Broadcast input\tCtrl+Shift+I")).selected(broadcasting),
                )
                .clicked()
            {
                if let Some(tab) = self.tabs.get_mut(self.active) {
                    tab.broadcast = !tab.broadcast;
                }
                ui.close();
            }
            if ui.button(tl!("Transfer queue\tCtrl+Shift+U")).clicked() {
                self.show_transfers = true;
                ui.close();
            }
            if ui.button(tl!("Toggle sidebar\tCtrl+Shift+H")).clicked() {
                self.toggle_sidebar();
                ui.close();
            }
            if ui.button(tl!("Focus mode\tCtrl+Shift+F")).clicked() {
                self.toggle_focus_mode();
                ui.close();
            }
            let sending = self.send_bar.is_some();
            if ui
                .add(egui::Button::new(t!("Send to terminals\tCtrl+Shift+Enter")).selected(sending))
                .clicked()
            {
                self.toggle_send_bar();
                ui.close();
            }
            if ui.button(tl!("Fullscreen\tF11")).clicked() {
                if let Some(ctx) = self.ctx.clone() {
                    self.toggle_fullscreen(&ctx);
                }
                ui.close();
            }
        });
        right = right.max(button.rect.right());

        let (button, _) = egui::menu::MenuButton::new(tl!("Settings")).ui(ui, |ui| {
            // Three entries, one per page of the settings window.
            //
            // The palette list that used to hang under here has gone:
            // a look owns its colours, so listing six schemes beside
            // "Configuration" offered choices that either did nothing
            // or did not belong in a menu. The pages are where they
            // live now.
            if ui.button(tl!("Language...")).clicked() {
                self.open_settings_at(ui, 0);
                ui.close();
            }
            if ui.button(tl!("Configuration...")).clicked() {
                self.open_settings_at(ui, 1);
                ui.close();
            }
            if ui.button(tl!("Shortcuts...")).clicked() {
                self.open_settings_at(ui, 2);
                ui.close();
            }
        });
        right = right.max(button.rect.right());

        let (button, _) = egui::menu::MenuButton::new(tl!("Help")).ui(ui, |ui| {
            if ui.button(tl!("About myterm")).clicked() {
                // One dialog at a time: they are both centred, and two
                // stacked windows over the same spot is a mess.
                self.show_history = false;
                self.show_about = true;
                ui.close();
            }
            ui.separator();
            if ui
                .button(t!("Command history..."))
                .on_hover_text(t!("Everything typed here, with a search box"))
                .clicked()
            {
                self.show_about = false;
                self.show_history = true;
                ui.close();
            }
            if ui.button(tl!("GitHub repository")).clicked() {
                ui.ctx()
                    .open_url(egui::OpenUrl::same_tab(crate::config::REPOSITORY_URL));
                ui.close();
            }
            ui.separator();
            if ui.button(tl!("Open settings folder")).clicked() {
                let dir = crate::config::store_dir();
                let create = dir.clone();
                // A config directory is usually local and fast, but a
                // home on a hung network mount must not freeze the
                // menu that asked for it. Open it only after the
                // directory actually exists; otherwise xdg-open can
                // race the mkdir and fail on the first launch.
                std::thread::spawn(move || match std::fs::create_dir_all(&create) {
                    Ok(()) => open_in_file_manager(&create),
                    Err(err) => log::warn!(
                        "could not create the settings directory {}: {err}",
                        create.display()
                    ),
                });
                ui.close();
            }
        });
        right = right.max(button.rect.right());
        right
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        let index = self.active;
        let bar = self.tabs.get(index).map(|tab| {
            let status = tab.status.lock().unwrap().clone();
            let (rows, cols) = tab.emu.lock().unwrap().size();
            let tunnels = tab
                .conn
                .lock()
                .unwrap()
                .as_ref()
                .map(Connection::tunnel_count)
                .unwrap_or(0);
            SessionBar {
                status,
                size: format!("{cols} x {rows}"),
                tunnels,
                target: tab.session.target(),
                remote: tab.session.protocol.is_remote(),
                monitor: self.store.config.show_server_monitor
                    && tab.session.protocol.is_remote()
                    && !tab.session.jumpserver,
                info: tab.monitor.snapshot(),
            }
        });
        let muted = theme::muted(ui);
        let (good, warn, bad, idle) = theme::tones(ui);
        egui::Panel::bottom("statusbar")
            .frame(theme::bar(ui))
            .show(ui, |ui| {
                // The whole strip, taken before `horizontal` narrows the
                // cursor. Inside the row `max_rect` is only as wide as the
                // widgets already placed, so a drag handle registered there
                // covered the label and nothing else - which is why the bar
                // still would not move the window.
                let strip = ui.max_rect();
                ui.horizontal(|ui| {
                    let Some(bar) = bar else {
                        ui.label(
                            egui::RichText::new(tl!("No session"))
                                .size(12.0)
                                .color(muted),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            version_label(ui, muted);
                        });
                        // The drag is registered on the panel's own Ui below,
                        // after this row returns: registering it from inside
                        // the child Ui put the hit rect through a second
                        // coordinate transform, so the handle sat somewhere
                        // other than where the bar is drawn.
                        return;
                    };
                    let live = bar.status.is_live();
                    let color = match &bar.status {
                        Status::Running => good,
                        Status::Connecting => warn,
                        Status::Idle => idle,
                        Status::Failed(_) => bad,
                        Status::Closed(_) => idle,
                    };
                    theme::dot(ui, color);
                    ui.label(
                        egui::RichText::new(bar.status.label())
                            .size(12.0)
                            .color(color),
                    );
                    // A message from the last command that had something to
                    // say - an export written, a file saved. Fades out on its
                    // own rather than making the user dismiss a dialog.
                    if let Some((text, at)) = self.notice.clone() {
                        let age = at.elapsed().as_secs_f32();
                        if age < 6.0 {
                            ui.separator();
                            let fade = 1.0 - (age / 6.0).powi(3);
                            ui.label(
                                egui::RichText::new(text)
                                    .size(12.0)
                                    .color(good.gamma_multiply(fade)),
                            );
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(120));
                        }
                    }
                    ui.separator();
                    if bar.remote {
                        ui.label(egui::RichText::new(bar.target).size(12.0).color(muted));
                        ui.separator();
                    }
                    ui.label(egui::RichText::new(bar.size).size(12.0).color(muted));
                    if bar.tunnels > 0 {
                        ui.separator();
                        ui.label(
                            egui::RichText::new(tl!("{0} tunnel(s)", bar.tunnels))
                                .size(12.0)
                                .color(muted),
                        );
                    }
                    ui.separator();
                    // The transfer queue, where the progress is visible without
                    // opening anything: it belongs beside the session it is
                    // moving files for. Clicking it opens the full queue.
                    {
                        let jobs = self.queue.jobs();
                        let running: Vec<_> =
                            jobs.iter().filter(|job| !job.is_finished()).collect();
                        if !running.is_empty() {
                            let direction = running[0].direction.arrow();
                            let done: u64 = running.iter().map(|job| job.snapshot().done).sum();
                            let total: u64 = running.iter().map(|job| job.snapshot().total).sum();
                            let text = if running.len() > 1 {
                                t!(
                                    "{0} {1} transfers  {2}/{3}",
                                    direction,
                                    running.len(),
                                    human_size(done),
                                    human_size(total)
                                )
                            } else {
                                t!(
                                    "{0} {1}/{2}",
                                    direction,
                                    human_size(done),
                                    human_size(total)
                                )
                            };
                            if ui
                                .add(
                                    egui::Label::new(
                                        egui::RichText::new(text)
                                            .size(12.0)
                                            .color(theme::accent(ui)),
                                    )
                                    .sense(egui::Sense::click()),
                                )
                                .on_hover_text(t!("Open the transfer queue"))
                                .clicked()
                            {
                                self.show_transfers = true;
                            }
                            ui.separator();
                        }
                    }
                    // The monitor takes whatever room is left and clips rather than
                    // sliding under the version label.
                    let width = (ui.available_width() - 56.0).max(80.0);
                    ui.allocate_ui(Vec2::new(width, ui.available_height()), |ui| {
                        if !bar.monitor {
                            return;
                        }
                        match bar.info.as_ref() {
                            Some(info) => monitor_bar(ui, info),
                            None if live => {
                                ui.label(
                                    egui::RichText::new(tl!("reading server stats\u{2026}"))
                                        .size(11.5)
                                        .color(muted),
                                );
                            }
                            None => {}
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        version_label(ui, muted);
                    });
                });
                // The bar itself drags the window, registered here on the
                // panel's own Ui rather than inside the row: a handle created
                // in the child Ui went through its coordinate transform again,
                // so its rect landed somewhere other than the strip it was
                // measured from, and presses on the bar did nothing.
                caption::drag_only(ui, strip, "status-bar-drag");
            });
    }

    /// The send-to-terminals bar, when it is open.
    ///
    /// A bottom panel, so the terminal above it loses no width; it is drawn
    /// only while open, so a user who never sends a command never sees it.
    fn send_bar_ui(&mut self, ui: &mut Ui) {
        let Some(bar) = self.send_bar.as_mut() else {
            return;
        };
        let mut close = false;
        egui::Panel::bottom("send-bar")
            .frame(theme::bar(ui).inner_margin(Margin {
                top: 4,
                bottom: 6,
                left: 8,
                right: 8,
            }))
            .show(ui, |ui| {
                close = bar.ui(ui);
            });
        if close {
            self.send_bar = None;
            return;
        }
        let submitted = self
            .send_bar
            .as_mut()
            .is_some_and(|bar| std::mem::take(&mut bar.submitted));
        if submitted {
            self.deliver_send_bar();
        }
    }

    /// Queue the bar's commands for the shells it was aimed at.
    ///
    /// Each command goes out followed by a carriage return, which is what the
    /// Enter key sends, so the shell treats it exactly as typed input. The
    /// commands are queued rather than written here: the bar's delay exists so
    /// a burst does not arrive interleaved down one connection, and honouring
    /// it means sleeping, which cannot happen on the interface thread.
    fn deliver_send_bar(&mut self) {
        let Some(bar) = self.send_bar.as_ref() else {
            return;
        };
        let commands = bar.commands();
        if commands.is_empty() {
            return;
        }
        let targets: Vec<usize> = match bar.target {
            send_bar::Target::Active => vec![self.active],
            send_bar::Target::AllLive => self
                .tabs
                .iter()
                .enumerate()
                .filter(|(_, tab)| tab.is_live())
                .map(|(index, _)| index)
                .collect(),
        };
        // The shells are collected once, up front: the queue outlives the
        // frame, and a tab closed in between must not take its handles with it.
        //
        // A view is only counted when it has a shell right now. `is_live`
        // answers for the tab, so a split whose second view is still connecting
        // would otherwise queue a command for a shell that does not exist, and
        // the write would be dropped without a word.
        let mut backends = Vec::new();
        for index in targets {
            let Some(tab) = self.tabs.get(index) else {
                continue;
            };
            for pane in &tab.panes {
                if pane.backend.lock().unwrap().is_some() {
                    backends.push(pane.backend.clone());
                }
            }
            // A command typed off screen is worth noticing: bring the tab's
            // view to the prompt so its answer is visible.
            for pane in &tab.panes {
                pane.emu.lock().unwrap().scroll_to_bottom();
            }
        }
        if backends.is_empty() {
            log::warn!("send bar: no view has a shell to receive the command");
            return;
        }
        let delay = std::time::Duration::from_millis(bar.delay_ms);
        for command in commands {
            self.send_queue.push_back(send_bar::Pending {
                command,
                backends: backends.clone(),
                delay,
            });
        }
        // The first command goes now; the rest wait their turn.
        self.send_due = Some(std::time::Instant::now());
        // The field keeps the caret after sending - it is where the next
        // command gets typed - but only if it already had it: pulling focus
        // back from a terminal the user just clicked would be worse than
        // leaving the bar unfocused.
        if let Some(bar) = self.send_bar.as_mut() {
            if bar.had_focus {
                bar.focus = true;
            }
        }
        self.pump_send_queue();
    }

    /// Write one queued command when its delay has elapsed.
    ///
    /// Called once a frame. The interface is never blocked: a long command list
    /// with a wide delay drains at the delay's pace while the user keeps
    /// working, and the next command is scheduled with `request_repaint_after`
    /// so nothing has to poll.
    fn pump_send_queue(&mut self) {
        let Some(due) = self.send_due else {
            return;
        };
        let now = std::time::Instant::now();
        if now < due {
            if let Some(ctx) = self.ctx.clone() {
                ctx.request_repaint_after(due - now);
            }
            return;
        }
        let Some(pending) = self.send_queue.pop_front() else {
            self.send_due = None;
            return;
        };
        // A view can lose its shell between queueing and this tick - a
        // reconnect replaces every handle - and the write is then skipped on
        // purpose, because a fresh shell must not receive a command meant for
        // the old one. What must not happen is the whole batch draining with
        // nothing sent and no word about it, which is what used to happen.
        let mut delivered = 0;
        for backend in &pending.backends {
            if let Some(backend) = backend.lock().unwrap().as_ref() {
                backend.send(format!("{}\r", pending.command).into_bytes());
                delivered += 1;
            }
        }
        if delivered == 0 {
            log::warn!(
                "send bar: dropped {:?}, no view had a shell by the time it was due",
                pending.command
            );
        }
        // The next one is due after this command's own delay, which travels
        // with the entry so closing the bar mid-drain cannot turn the rest of
        // the batch into one burst.
        self.send_due = if self.send_queue.is_empty() {
            None
        } else {
            Some(now + pending.delay)
        };
        if let (Some(ctx), Some(due)) = (self.ctx.clone(), self.send_due) {
            ctx.request_repaint_after(due.saturating_duration_since(now));
        }
    }

    /// Show or hide the send bar.
    fn toggle_send_bar(&mut self) {
        self.send_bar = if self.send_bar.is_some() {
            None
        } else {
            Some(send_bar::SendBar {
                focus: true,
                ..Default::default()
            })
        };
    }

    /// Move one tab to `insert_before`, a gap index in the current list.
    ///
    /// The active tab follows the move; an unrelated active tab keeps its
    /// identity while its index is remapped around the removed slot.
    fn reorder_tab(&mut self, from: usize, insert_before: usize) {
        let len = self.tabs.len();
        if from >= len {
            return;
        }
        let mut to = insert_before.min(len);
        if from < to {
            to -= 1;
        }
        if to == from {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = remap_after_move(self.active, from, to);
        // Confirmations hold tab positions, not identities. Moving another tab
        // around one must not make its dialog act on a neighbour.
        if let Some(index) = self.confirm_close.as_mut() {
            *index = remap_after_move(*index, from, to);
        }
        if let Some(index) = self.confirm_restart_tab.as_mut() {
            *index = remap_after_move(*index, from, to);
        }
        if let Some(NamePrompt {
            kind: NameKind::RenameTab(index),
            ..
        }) = self.name_prompt.as_mut()
        {
            *index = remap_after_move(*index, from, to);
        }
        // Tab order lives in the layout autosave, keyed on the tab order
        // itself, so this must not dirty config.toml or sessions.toml.
    }

    /// Finish a tab drag after the strip has collected its row rectangles.
    ///
    /// `compact` is the auto-collapsed side strip. When the expanded overlay
    /// is showing, that overlay is the strip under the pointer and has to be
    /// the one that reads the drop; the compact strip runs first and must not
    /// clear the drag with its much narrower row rectangles.
    fn finish_tab_drag(
        &mut self,
        ui: &Ui,
        rects: &[(usize, Rect)],
        horizontal: bool,
        strip: TabStrip,
        compact: bool,
    ) {
        let Some(drag) = self.tab_drag else {
            return;
        };
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.tab_drag = None;
            return;
        }
        if drag.strip != strip {
            return;
        }
        if compact && self.tab_side_hovered {
            return;
        }
        let from = drag.from;
        let released = ui.input(|i| i.pointer.any_released() || !i.pointer.any_down());
        let Some(pointer) = ui.ctx().pointer_latest_pos() else {
            if released {
                self.tab_drag = None;
            }
            return;
        };
        let Some(target) = tab_insertion_index(rects, pointer, horizontal) else {
            if released {
                self.tab_drag = None;
            }
            return;
        };
        draw_tab_insert_line(ui, rects, target, horizontal, theme::accent(ui));
        if released {
            self.tab_drag = None;
            self.reorder_tab(from, target);
        }
    }

    /// An empty strip that only drags the window.
    ///
    /// The tab strip as a column, beside the session list.
    ///
    /// A row of tabs costs the terminal a full line of height on every
    /// window, and tabs in it have to share that line. A column trades width
    /// instead, which suits a tall or narrow window. Each entry shows the same
    /// things the horizontal tab does - status dot, protocol, title, view
    /// count, unread mark and close chip - so switching position does not
    /// change what the strip tells you.
    fn tab_side_bar(&mut self, ui: &mut Ui, compact: bool) {
        if self.tabs.is_empty() {
            self.tab_drag = None;
            return;
        }
        let (good, warn, bad, idle) = theme::tones(ui);
        let mut select = None;
        let mut menu_action = None;
        let mut tab_rects: Vec<(usize, Rect)> = Vec::new();

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (index, tab) in self.tabs.iter().enumerate() {
                    let title = tab.title();
                    let short = crate::util::truncate_chars(&title, 22);
                    let status = tab.status.lock().unwrap().clone();
                    let dot = match &status {
                        Status::Running => good,
                        Status::Connecting => warn,
                        Status::Idle => idle,
                        Status::Failed(_) => bad,
                        Status::Closed(_) => idle,
                    };
                    let views = tab.panes.len();
                    let news = index != self.active && tab.has_news();
                    let (response, close_button) = side_tab_row(
                        ui,
                        &short,
                        &title,
                        tab.session.protocol.icon(),
                        dot,
                        index == self.active,
                        index,
                        views,
                        news,
                        compact,
                    );
                    tab_rects.push((index, response.rect));
                    if response.drag_started() {
                        self.tab_drag = Some(TabDrag {
                            from: index,
                            strip: TabStrip::Side,
                        });
                    }
                    if close_button.clicked() {
                        menu_action = Some((index, TabMenuAction::CloseTabHere));
                    } else if self.tab_drag.is_none() && response.clicked() {
                        select = Some(index);
                    }
                    let menu = |ui: &mut Ui, action: &mut Option<(usize, TabMenuAction)>| {
                        tab_menu(ui, index, action);
                    };
                    close_button.context_menu(|ui| menu(ui, &mut menu_action));
                    response.context_menu(|ui| menu(ui, &mut menu_action));
                }
                ui.add_space(4.0);
                let new_session = if compact {
                    theme::ghost(ui, "+").on_hover_text(t!("New session"))
                } else {
                    theme::ghost(ui, t!("+ New session")).on_hover_text(t!("New session"))
                };
                if self.tab_drag.is_none() && new_session.clicked() {
                    select = Some(usize::MAX);
                }
            });
        self.finish_tab_drag(ui, &tab_rects, false, TabStrip::Side, compact);

        if select == Some(usize::MAX) {
            self.open_new_bookmark(Protocol::Ssh);
            return;
        }
        if let Some(index) = select {
            self.goto_tab(index);
        }
        if let Some((index, action)) = menu_action {
            self.apply_tab_menu_action(index, action);
        }
    }

    /// The expanded side strip, drawn over the content pane so hovering does
    /// not change the terminal's width.
    fn tab_side_overlay(&mut self, ctx: &Context, rect: Rect, surface: Color32) {
        egui::Area::new(egui::Id::new("tab-side-overlay"))
            .order(egui::Order::Middle)
            .fixed_pos(rect.min)
            .show(ctx, |ui| {
                ui.set_width(rect.width());
                ui.set_height(rect.height());
                egui::Frame::new()
                    .fill(surface)
                    .stroke((1.0, theme::border(ui)))
                    .inner_margin(Margin {
                        top: 6,
                        bottom: 6,
                        left: 4,
                        right: 4,
                    })
                    .show(ui, |ui| {
                        ui.set_min_height((rect.height() - 12.0).max(0.0));
                        self.tab_side_bar(ui, false);
                    });
            });
    }

    fn tab_bar(&mut self, ui: &mut Ui) {
        if self.tabs.is_empty() {
            self.tab_drag = None;
            return;
        }
        let (good, warn, bad, idle) = theme::tones(ui);
        let surface = ui.visuals().panel_fill;
        let mut select = None;
        let mut menu_action = None;
        let mut tab_drag_maximize = false;
        let mut tab_rects: Vec<(usize, Rect)> = Vec::new();
        egui::Frame::new()
            .fill(surface)
            .inner_margin(Margin {
                top: 7,
                bottom: 0,
                left: 0,
                right: 0,
            })
            .show(ui, |ui| {
                let strip_top = ui.cursor().top();
                let mut used_width = 0.0f32;
                egui::ScrollArea::horizontal()
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            // No session-list switch here. It used to appear at
                            // the start of this row whenever the list was
                            // hidden, which put it at the far left even for a
                            // list docked on the right - the user's complaint
                            // about the rules jumping across the window. The
                            // switch now lives in the tab's own row, at a fixed
                            // place next to the dock's, whether either panel is
                            // open or not.
                            for (index, tab) in self.tabs.iter().enumerate() {
                                let title = tab.title();
                                let short = crate::util::truncate_chars(&title, 24);
                                let label = format!("{} {}", tab.session.protocol.icon(), short);
                                let status = tab.status.lock().unwrap().clone();
                                let dot = match &status {
                                    Status::Running => good,
                                    Status::Connecting => warn,
                                    Status::Idle => idle,
                                    Status::Failed(_) => bad,
                                    Status::Closed(_) => idle,
                                };
                                let views = tab.panes.len();
                                // A tab nobody is looking at that has printed
                                // something is marked, so a long build can be
                                // left running in the background without the
                                // user having to check it.
                                let news = index != self.active && tab.has_news();
                                let (response, close_button) = tab_button(
                                    ui,
                                    &label,
                                    dot,
                                    index == self.active,
                                    index,
                                    views,
                                    news,
                                );
                                tab_rects.push((index, response.rect));
                                if response.drag_started() {
                                    self.tab_drag = Some(TabDrag {
                                        from: index,
                                        strip: TabStrip::Top,
                                    });
                                }
                                if close_button.clicked() {
                                    menu_action = Some((index, TabMenuAction::CloseTabHere));
                                } else if self.tab_drag.is_none() && response.clicked() {
                                    select = Some(index);
                                }
                                let menu =
                                    |ui: &mut Ui, action: &mut Option<(usize, TabMenuAction)>| {
                                        tab_menu(ui, index, action);
                                    };
                                // A right-click answers on either half of the tab.
                                close_button.context_menu(|ui| menu(ui, &mut menu_action));
                                response.context_menu(|ui| menu(ui, &mut menu_action));
                            }
                            if self.tab_drag.is_none()
                                && theme::ghost(ui, t!("+"))
                                    .on_hover_text(t!("New session"))
                                    .clicked()
                            {
                                select = Some(usize::MAX);
                            }
                        });
                        // Where the tabs stopped, in screen coordinates. The
                        // scroll area's own rect is the viewport, so the used
                        // width is clamped to it and added to its left edge.
                        let viewport = ui.max_rect();
                        used_width =
                            (viewport.left() + ui.min_rect().width()).min(viewport.right());
                    });
                self.finish_tab_drag(ui, &tab_rects, true, TabStrip::Top, false);
                // The empty tail of the row drags the window. Registered outside
                // the scroll area: a scroll area claims drags for scrolling, so a
                // strip inside it never sees the press. It starts where the tabs
                // stopped, so clicking a title still switches tabs and only the
                // blank at the end moves the window.
                if self.tab_drag.is_none() {
                    let row = Rect::from_min_max(
                        Pos2::new(used_width, strip_top),
                        Pos2::new(ui.max_rect().right(), strip_top + 29.0),
                    );
                    let dragged = caption::drag_named(ui, row, "tab-bar-drag");
                    if dragged.maximize {
                        tab_drag_maximize = true;
                    }
                }
                theme::hairline(ui);
            });

        if tab_drag_maximize {
            let maximized = caption::is_maximized(ui.ctx());
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
        }
        if select == Some(usize::MAX) {
            self.open_new_bookmark(Protocol::Ssh);
            return;
        }
        if let Some(index) = select {
            self.goto_tab(index);
        }
        if let Some((index, action)) = menu_action {
            self.apply_tab_menu_action(index, action);
        }
    }

    /// What a tab strip entry's menu asked for.
    fn apply_tab_menu_action(&mut self, index: usize, action: TabMenuAction) {
        match action {
            TabMenuAction::Reconnect => self.restart_tab(index),
            TabMenuAction::Duplicate => {
                // A duplicate is a second, independent session on the same
                // server - not another view of the one that is already open -
                // so it goes to its own tab.
                let Some(session) = self.tabs.get(index).map(|tab| tab.session.clone()) else {
                    return;
                };
                self.launch(session);
            }
            TabMenuAction::Edit => {
                let Some(session) = self.tabs.get(index).map(|tab| tab.session.clone()) else {
                    return;
                };
                // The origin is what the save looks up. Without it the save
                // branch sees `None` and pushes a copy, so editing a session
                // from its tab added a duplicate every time.
                self.editor_origin = Some(session.clone());
                self.editor = Some(
                    dialogs::SessionEditor::new(session, t!("Session properties"))
                        .with_store_passwords(self.store.config.store_passwords),
                );
            }
            TabMenuAction::Rename => {
                if let Some(tab) = self.tabs.get_mut(index) {
                    let name = tab.title();
                    self.name_prompt = Some(NamePrompt {
                        title: t!("Rename tab").to_string(),
                        value: name,
                        kind: NameKind::RenameTab(index),
                    });
                }
            }
            TabMenuAction::ToggleBrowser => self.toggle_browser_for(index),
            TabMenuAction::SplitRight => self.split_tab(index, false),
            TabMenuAction::SplitDown => self.split_tab(index, true),
            TabMenuAction::CloseTabHere => self.close_tab_for_user(index, true),
            TabMenuAction::CloseTab => self.close_tab_for_user(index, false),
            TabMenuAction::CloseOtherTabs => {
                for other in (0..self.tabs.len()).rev() {
                    if other != index {
                        self.close_tab(other);
                    }
                }
            }
            TabMenuAction::CloseTabsRight => {
                let mut closing: Vec<usize> = (index + 1..self.tabs.len()).collect();
                while let Some(other) = closing.pop() {
                    self.close_tab(other);
                }
            }
        }
    }

    /// Close a tab the user asked for, with the same confirmation a shortcut
    /// gets.
    /// Close a tab the user asked for.
    ///
    /// `deliberate` means the request came from the tab's own close box: the
    /// user aimed at the X and pressed it, which is the confirmation. Asking
    /// again after a click that specific is one dialog too many - the prompt
    /// stays for the keyboard shortcut and the menu, where a stray chord or a
    /// mis-aimed item is the thing worth catching.
    fn close_tab_for_user(&mut self, index: usize, deliberate: bool) {
        let live = self.tabs.get(index).is_some_and(|tab| tab.is_live());
        if live && self.store.config.confirm_close && !deliberate {
            self.active = index;
            self.confirm_close = Some(index);
            return;
        }
        self.close_tab(index);
    }

    fn tab_content(&mut self, ui: &mut Ui) {
        if self.tabs.is_empty() || self.active >= self.tabs.len() {
            if self.tabs.is_empty() {
                self.welcome(ui);
                return;
            }
            self.active = 0;
        }
        let index = self.active;
        // The dock's switch belongs outside the dock.
        //
        // It used to be the first button of the browser's own toolbar, so
        // hiding the dock took the only control that could bring it back: the
        // panel stayed gone until the next launch. Drawn here, in the tab's
        // own row, it is on screen whether the dock is open or closed.
        let dock_kind = self.tabs[index].kind;
        let dock_shown = self.tabs[index].show_browser;
        let mut toggle_dock = false;
        // The fallback switches for the two side panels live in one row.
        // Both used to live inside the panel they hid, so hiding either one
        // removed the only way back and the panel stayed gone until the next
        // launch.
        //
        // That row is allocated only when a switch is actually visible, and it
        // is drawn after the dock. egui reserves `interact_size.y` for a
        // horizontal layout even when it has no widgets; before either change,
        // an empty row (or a row holding only the session-list switch) pushed
        // the SFTP dock down while the side tab strip stayed at the top.
        let sessions = self.sidebar_visible();
        let session_switch_right = self.store.config.sidebar_on_right;
        let dock_switch_right = !self.store.config.sftp_on_left;
        let show_dock =
            dock_kind == TabKind::Terminal && self.tabs[index].session.protocol.is_remote();
        let mut toggle_sidebar = false;
        let show_browser = self.tabs[index].show_browser;
        let kind = self.tabs[index].kind;
        let workspace_conn = self.tabs[index].conn.lock().unwrap().as_ref().cloned();

        if let Some(error) = self.tabs[index]
            .conn
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Connection::workspace_error)
        {
            let message = if error.contains("sshfs is not installed") {
                t!("Reverse workspace unavailable: sshfs is not installed on the server")
                    .to_string()
            } else {
                t!("Reverse workspace inactive: {0}", error)
            };
            ui.colored_label(Color32::YELLOW, message);
        }

        if let Some(info) = workspace_conn.as_ref().and_then(Connection::workspace_info) {
            ui.horizontal_wrapped(|ui| {
                ui.label(t!("Reverse workspace"));
                if info.mounts.len() > 1 {
                    ui.label(t!("{0} mounts", info.mounts.len()));
                }
                if !info.url.is_empty() {
                    ui.label(&info.url);
                }
                if !info.url.is_empty() && ui.button(tl!("Copy server setup command")).clicked() {
                    ui.ctx().copy_text(info.setup_command());
                }
                if info.allow_exec
                    && ui.button(tl!("Run on client")).clicked()
                    && self.workspace_runner.is_none()
                {
                    if let Some(conn) = workspace_conn.clone() {
                        self.workspace_runner = Some(WorkspaceRunner {
                            conn,
                            data: Arc::new(Mutex::new(WorkspaceRunData {
                                command: String::new(),
                                cwd: String::new(),
                                timeout_secs: 300,
                                job_id: None,
                                status: String::new(),
                                stdout: String::new(),
                                stderr: String::new(),
                                exit_code: None,
                                error: None,
                                running: false,
                            })),
                        });
                    }
                }
            });
            for mount in &info.mounts {
                // Windows canonical paths may carry the internal long-path
                // prefix. It is useful to the filesystem but confusing in a
                // status message, so show the configured path to the user.
                let local_path = mount
                    .local_path
                    .strip_prefix("\\\\?\\")
                    .unwrap_or(&mount.local_path);
                if mount.mounted {
                    ui.label(t!("Mounted {0}:{1}", local_path, mount.remote_path));
                } else if let Some(error) = &mount.error {
                    let message = if error.contains("sshfs is not installed") {
                        t!(
                            "{0} not mounted: sshfs is not installed on the server",
                            mount.remote_path
                        )
                    } else {
                        t!("{0} not mounted: {1}", mount.remote_path, error)
                    };
                    ui.colored_label(Color32::YELLOW, message);
                }
            }
        }

        if show_browser && kind == TabKind::Terminal {
            let queue = self.queue.clone();
            let width = self.store.config.sftp_width;
            // The browser docks beside the terminal: the right by default, the
            // left when the user flipped it.
            let panel = if self.store.config.sftp_on_left {
                egui::Panel::left("sftp-panel")
            } else {
                egui::Panel::right("sftp-panel")
            };
            let dock = panel
                .resizable(true)
                .default_size(width)
                .size_range(260.0..=900.0)
                .show(ui, |ui| {
                    // The dock keeps the width the user left it at: the browser
                    // is clipped to it instead of asking for a wider one.
                    crate::ui::fill_available(ui, |ui| self.browser_pane(ui, index, &queue));
                });
            let docked = dock.response.rect.width().round();
            // Written on release, like the sidebar and the column widths. A
            // per-frame write turned every layout pass into a config change and
            // bypassed the `dirty` flag the rest of the settings use.
            let released = ui.input(|i| i.pointer.any_released());
            if released && (self.store.config.sftp_width - docked).abs() > 1.0 {
                self.store.config.sftp_width = docked;
                self.dirty = true;
            }
        }

        // The fallback switches are drawn after the dock, over the content
        // pane only. Drawing them before the dock meant the dock had to start
        // below that row even when the row's only switch belonged to the
        // session list; the file browser then sat one line lower than the side
        // tab strip. Drawing them after keeps the dock at the top while a
        // hidden-list switch still has somewhere to live.
        if panel_switch_row_needed(sessions, show_dock, dock_shown) {
            ui.horizontal(|ui| {
                // Each panel's fallback switch sits on that panel's own edge.
                // The sidebar's hide control lives in its header while it is
                // visible; the SFTP dock keeps its switch here whether it is
                // open or not.
                if !sessions && !session_switch_right && session_list_switch(ui) {
                    toggle_sidebar = true;
                }
                // Only the fallback belongs in this row. While the dock is
                // open, its hide button sits in the browser toolbar beside
                // swap-side.
                if show_dock && !dock_shown && !dock_switch_right {
                    toggle_dock |= browser_switch(ui, false);
                }
                if (!sessions && session_switch_right) || (show_dock && dock_switch_right) {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Outermost first in a right-to-left layout: the
                        // session list's switch sits at the window edge, the
                        // file browser's just inside it. When a dock is open on
                        // this side, the edge is the content pane's edge.
                        if !sessions && session_switch_right && session_list_switch(ui) {
                            toggle_sidebar = true;
                        }
                        if show_dock && !dock_shown && dock_switch_right {
                            toggle_dock |= browser_switch(ui, false);
                        }
                    });
                }
            });
        }
        if toggle_sidebar {
            self.toggle_sidebar();
            ui.ctx().request_repaint();
        }
        if toggle_dock {
            self.toggle_browser_for(index);
        }

        match kind {
            TabKind::Terminal => {
                // The find bar sits above the grid, over the terminal's own tab.
                if self.tabs[index].find.is_some() {
                    self.find_bar(ui, index);
                    ui.add_space(4.0);
                }
                let palette = self.palette.clone();
                let font = self.font.clone();
                let grid = self.grid;
                let cursor_on = self.cursor_on;
                self.split_pane(
                    ui,
                    index,
                    self.tabs[index].root,
                    &palette,
                    &font,
                    grid,
                    cursor_on,
                );
                // Called once the terminals are done with their borrow: a shell
                // that reports its directory (OSC 7 / OSC 9;9) drives follow
                // mode, and the docked browser walks to that folder.
                self.follow_cwd_tick(index);
            }
            TabKind::Sftp => {
                let queue = self.queue.clone();
                self.browser_pane(ui, index, &queue);
            }
            TabKind::Scp => {
                let queue = self.queue.clone();
                self.scp_pane(ui, index, &queue);
            }
        }
    }

    /// Draw one node of a tab's split tree: a view, or two halves with a
    /// draggable divider between them.
    ///
    /// The halves get explicit rects inside the room the tab has, and each
    /// split keeps its own share of the axis, so dragging one divider never
    /// moves the others and a closed view does not shuffle the rest.
    fn split_pane(
        &mut self,
        ui: &mut Ui,
        index: usize,
        node: Node,
        palette: &Palette,
        font: &FontId,
        grid: Grid,
        cursor_on: bool,
    ) {
        match node {
            Node::Pane(pane) => {
                // A tree that has lost a leaf to a half-finished repair would
                // otherwise index past `panes` and panic. Skipping the node
                // loses one view's drawing for a frame, which is recoverable;
                // a panic in the middle of the frame is not.
                if pane >= self.tabs[index].panes.len() {
                    log::warn!("split tree points at view {pane}, which is gone");
                    return;
                }
                self.terminal_view(ui, index, pane, palette, font, grid, cursor_on);
            }
            Node::Split(split) => {
                let Some((uid, first, second, mut share, stacked)) = self.tabs[index]
                    .splits
                    .get(split)
                    .map(|node| (node.uid, node.first, node.second, node.share, node.stacked))
                else {
                    return;
                };
                let full = ui.available_rect_before_wrap();
                let gap = DIVIDER;
                let axis = if stacked { full.height() } else { full.width() };
                let usable = (axis - gap).max(2.0);
                // A pane narrower than twice the minimum has no room to split
                // into two halves that both clear it, so the floor shrinks with
                // the axis. Clamping to a fixed 80 would put min above max and
                // panic as soon as a nested split squeezed the rect.
                let floor = 80.0f32.min(usable / 2.0);
                let mut lead = (usable * share.clamp(0.08, 0.92)).clamp(floor, usable - floor);

                // The handle is laid out before the halves so a drag is read on
                // the same frame the pointer moved, but it is painted last.
                let handle_rect = if stacked {
                    Rect::from_min_size(
                        Pos2::new(full.left(), full.top() + lead),
                        Vec2::new(full.width(), gap),
                    )
                } else {
                    Rect::from_min_size(
                        Pos2::new(full.left() + lead, full.top()),
                        Vec2::new(gap, full.height()),
                    )
                };
                let handle = ui.interact(
                    handle_rect,
                    ui.id().with(("split-handle", uid)),
                    Sense::click_and_drag(),
                );
                if handle.dragged() {
                    if let Some(pos) = handle.interact_pointer_pos() {
                        let moved = if stacked {
                            pos.y - full.top()
                        } else {
                            pos.x - full.left()
                        };
                        lead = (moved - gap / 2.0).clamp(floor, usable - floor);
                        share = lead / usable;
                        if let Some(node) = self.tabs[index].splits.get_mut(split) {
                            node.share = share;
                        }
                    }
                }
                if handle.hovered() || handle.dragged() {
                    ui.ctx().set_cursor_icon(if stacked {
                        egui::CursorIcon::ResizeVertical
                    } else {
                        egui::CursorIcon::ResizeHorizontal
                    });
                }

                let (a, b) = if stacked {
                    (
                        Rect::from_min_size(full.min, Vec2::new(full.width(), lead)),
                        Rect::from_min_size(
                            Pos2::new(full.left(), full.top() + lead + gap),
                            Vec2::new(full.width(), (full.height() - lead - gap).max(0.0)),
                        ),
                    )
                } else {
                    (
                        Rect::from_min_size(full.min, Vec2::new(lead, full.height())),
                        Rect::from_min_size(
                            Pos2::new(full.left() + lead + gap, full.top()),
                            Vec2::new((full.width() - lead - gap).max(0.0), full.height()),
                        ),
                    )
                };
                let down = egui::Layout::top_down(egui::Align::Min);
                // Each half is laid out top-down inside the rect it was given,
                // whatever the split's own orientation: the rects decide where
                // the halves sit, the layout only decides how a pane stacks its
                // own header above its grid.
                crate::ui::fill_rect(ui, a, down, |ui| {
                    self.split_pane(ui, index, first, palette, font, grid, cursor_on);
                });
                crate::ui::fill_rect(ui, b, down, |ui| {
                    self.split_pane(ui, index, second, palette, font, grid, cursor_on);
                });
                // Advance past the whole block, so the next widget in this
                // layout starts below (or beside) the split, not inside it.
                ui.advance_cursor_after_rect(full);

                let painter = ui.painter();
                let line = if stacked {
                    egui::Stroke::new(1.0, theme::border(ui))
                } else {
                    egui::Stroke::new(1.0, theme::border(ui))
                };
                if handle.hovered() || handle.dragged() {
                    painter.rect_filled(handle_rect, CornerRadius::ZERO, theme::accent_dim(ui));
                } else if stacked {
                    painter.hline(handle_rect.x_range(), handle_rect.center().y, line);
                } else {
                    painter.vline(handle_rect.center().x, handle_rect.y_range(), line);
                }
            }
        }
    }

    /// One view of one tab: the grid, and what a right click on it offers.
    fn terminal_view(
        &mut self,
        ui: &mut Ui,
        index: usize,
        pane: usize,
        palette: &Palette,
        font: &FontId,
        grid: Grid,
        cursor_on: bool,
    ) {
        // The server can repaint the palette through OSC 4/10/11/12.
        let mut zoom_request = 0i32;
        let palette = self.tabs[index].panes[pane]
            .emu
            .lock()
            .unwrap()
            .effective_palette(palette);
        let style = TermStyle {
            font: font.clone(),
            grid,
            palette: &palette,
            cursor_on,
            pad: 10.0,
            radius: 11.0,
            border: theme::border(ui),
            report_input: self.tabs[index].broadcast,
            copy_on_select: self.store.config.copy_on_select,
            right_click_paste: self.store.config.right_click_paste,
        };
        let status = self.tabs[index].panes[pane].status.lock().unwrap().clone();
        // Whether this is a local tab decides the wording: a shell that exits
        // is a courtesy, a peer that hangs up is not, and the two were being
        // reported identically.
        let local = self.tabs[index].session.protocol == Protocol::Local;
        let notice = closed_notice(ui, &status, local);
        let focused = self.tabs[index].focused == pane;
        // How many views the tab shows decides whether this one is marked out
        // as one view among several, with a chip that closes just this view.
        let split = self.tabs[index].panes.len() > 1;
        let tab = &mut self.tabs[index];
        let view = &mut tab.panes[pane];
        // Each shell owns its focus/IME identity even when tabs share a pane.
        let (out, response) = ui
            .push_id(Arc::as_ptr(&view.emu), |ui| {
                term_widget::show(
                    ui,
                    &view.emu,
                    &view.backend,
                    &view.pending_input,
                    &mut view.view,
                    &style,
                    notice.as_ref(),
                )
            })
            .inner;

        if out.cwd_command {
            log::debug!("terminal committed a directory command");
            // The command line said cd/pushd/popd. Wait for the shell to print
            // its prompt, then ask /proc once unless a fresh OSC 7 arrives.
            view.request_cwd_check();
            ui.ctx().request_repaint();
        }

        // The chip that names this view and closes it floats over the grid, so
        // it costs the terminal none of its rows. Its hit target is registered
        // after the grid, so a click there closes the view instead of moving
        // the cursor.
        let mut close_view = false;
        if split {
            let well = response.rect;
            let close = ui
                .interact(
                    pane_close_rect(well),
                    ui.id().with(("pane-close", view.uid)),
                    Sense::click(),
                )
                .on_hover_text(t!("Close view"))
                .on_hover_cursor(CursorIcon::PointingHand);
            if close.clicked() {
                close_view = true;
            }
            // While input is broadcast the whole tab is outlined in the warning
            // tone, so nobody keeps typing into four shells by accident.
            let broadcasting = tab.broadcast;
            let (warn, accent) = (theme::tones(ui).1, theme::accent(ui));
            pane_overlay(
                ui,
                well,
                if broadcasting { warn } else { accent },
                focused,
                &(pane + 1).to_string(),
                status_tone(ui, &status),
                &close,
            );
            if broadcasting {
                response
                    .clone()
                    .on_hover_text(t!("What you type here is sent to every view of this tab"));
            }
        }

        if close_view {
            self.close_view(index, pane, true);
            return;
        }

        if let Some((rows, cols)) = out.resized {
            if let Some(backend) = view.backend.lock().unwrap().as_ref() {
                backend.resize(rows, cols);
            }
        }
        if let Some(text) = out.copy {
            ui.ctx().copy_text(text);
        }
        if out.zoom != 0 {
            // The font size is a setting, not a per-view value: every view and
            // every future shell uses it, which is what a user changing it
            // means. Deferred to the end of the function, where the tab borrow
            // has ended and `self` is free again.
            zoom_request = out.zoom;
        }
        let osc52 = {
            let mut emu = view.emu.lock().unwrap();
            // A remote `CSI 8 ; rows ; cols t` asks for a window resize. This
            // is a fixed split pane, not an xterm window: resizing only the
            // PTY leaves the local grid at the old size, and resizing only the
            // grid is undone by the widget's next pixel measurement. Ignore
            // the request; `CSI 18 t` still reports the real text area.
            emu.pending_resize = None;
            emu.clipboard_request.take()
        };
        if let Some(text) = osc52 {
            ui.ctx().copy_text(text);
        }

        let bell = view.emu.lock().unwrap().bell;
        if bell != view.bell_seen {
            view.bell_seen = bell;
        }
        // The other views' shells, gathered while `view` is still borrowed:
        // the send below happens after its last use, so the borrow can end.
        let broadcast_to: Vec<Arc<Mutex<Option<Backend>>>> =
            if tab.broadcast && !out.typed.is_empty() {
                tab.panes
                    .iter()
                    .enumerate()
                    .filter(|(other, _)| *other != pane)
                    .map(|(_, other)| other.backend.clone())
                    .collect()
            } else {
                Vec::new()
            };

        // Broadcast: the bytes this view just typed go to every other view's
        // shell as well, so one command runs everywhere at once. The other
        // views are told to send the same keys, but their screens are not
        // written to here - each shell echoes back what it receives, which is
        // what keeps every view honest about its own state.
        for backend in broadcast_to {
            if let Some(backend) = backend.lock().unwrap().as_ref() {
                backend.send(out.typed.clone());
            }
        }
        if out.input_sent {
            // The widget actually sent bytes to the shell this frame. Arm the
            // immediate echo paint now instead of on a raw input event, which
            // could be consumed by a competing stream chunk before the echo.
            self.output_repaint.note_input_sent();
        }

        // A click anywhere in a view makes it the one the keyboard talks to.
        if response.clicked() && !focused {
            let old = self.tabs[index].focused;
            self.cancel_follow_for(index, old);
            self.tabs[index].focused = pane;
        }

        let was_open = response.context_menu_opened();
        // With right-click-paste on, a plain right click pastes and must not
        // also raise the menu; Shift+right-click is how the menu is reached
        // then, which is the bargain the setting makes.
        let menu_allowed = !self.store.config.right_click_paste || ui.input(|i| i.modifiers.shift);
        let action = if menu_allowed {
            terminal_context_menu(&response, split)
        } else {
            None
        };
        if was_open && !response.context_menu_opened() {
            self.tabs[index].panes[pane].view.want_focus = true;
            ui.ctx().request_repaint();
        }
        if let Some(action) = action {
            self.tabs[index].focused = pane;
            self.apply_terminal_menu_action(ui.ctx(), index, pane, action);
            return;
        }

        // Last, because starting the shell over replaces the screen this frame
        // is still drawing.
        if zoom_request != 0 {
            self.zoom_font(zoom_request);
            // The grid was already painted at the old size this frame; without
            // a repaint the new font is not visible until another event.
            ui.ctx().request_repaint();
        }
        if out.restart {
            // The notice is per view, the restart is per tab: a sibling that is
            // still running would be hung up and its screen cleared too. Ask
            // when there is something to lose.
            let siblings_alive = self.tabs[index]
                .panes
                .iter()
                .enumerate()
                .any(|(other, view)| other != pane && view.status.lock().unwrap().is_live());
            if siblings_alive {
                self.active = index;
                self.confirm_restart_tab = Some(index);
            } else {
                self.restart_tab(index);
            }
        }
    }

    /// The find bar over the focused terminal: a needle, a match count and
    /// previous/next/close.
    fn find_bar(&mut self, ui: &mut Ui, index: usize) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        let Some(find) = tab.find.as_mut() else {
            return;
        };
        let pane = tab.focused.min(tab.panes.len().saturating_sub(1));
        let emu = tab.panes[pane].emu.clone();
        let mut close = false;
        let mut step = None;
        egui::Frame::new()
            .fill(ui.visuals().window_fill)
            .stroke((1.0, theme::border(ui)))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let field = ui.add(
                        egui::TextEdit::singleline(&mut find.needle)
                            .desired_width(200.0)
                            .hint_text(t!("Find")),
                    );
                    // The bar takes the keyboard as soon as it opens, so the
                    // needle can be typed without reaching for the mouse.
                    if find.current.is_none() && find.needle.is_empty() && !field.has_focus() {
                        field.request_focus();
                    }
                    // Output arriving inside the 250 ms scan throttle must
                    // schedule the frame that rescans it.
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(250));
                    let (total, current) = find.refresh(&mut emu.lock().unwrap());
                    let capped = find.hit_limit_reached();
                    let label = match current {
                        Some(index) if total > 0 && capped => {
                            t!("{0} of {1}+", index + 1, total)
                        }
                        Some(index) if total > 0 => t!("{0} of {1}", index + 1, total),
                        _ => t!("No matches").to_string(),
                    };
                    ui.label(
                        egui::RichText::new(label)
                            .size(11.5)
                            .color(theme::muted(ui)),
                    );
                    if ui
                        .add_enabled(total > 0, egui::Button::new("\u{2191}"))
                        .on_hover_text(t!("Previous match"))
                        .clicked()
                    {
                        step = Some(false);
                    }
                    if ui
                        .add_enabled(total > 0, egui::Button::new("\u{2193}"))
                        .on_hover_text(t!("Next match"))
                        .clicked()
                    {
                        step = Some(true);
                    }
                    if theme::ghost(ui, "\u{2715}")
                        .on_hover_text(t!("Close"))
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
        if let Some(forward) = step {
            if let Some(find) = self.tabs[index].find.as_mut() {
                find.step(&mut emu.lock().unwrap(), forward);
            }
        }
        if close {
            self.tabs[index].find = None;
            let pane = self.tabs[index]
                .focused
                .min(self.tabs[index].panes.len().saturating_sub(1));
            self.tabs[index].panes[pane].view.want_focus = true;
        }
    }

    /// Open the find bar on the tab on screen, or close it if it is already
    /// open.
    fn toggle_find(&mut self) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        if tab.find.is_some() {
            tab.find = None;
            return;
        }
        tab.find = Some(Find::new());
        let pane = tab.focused.min(tab.panes.len().saturating_sub(1));
        tab.panes[pane].view.want_focus = false;
    }

    /// Copy a dragged column width into every browser pane.
    ///
    /// The widths are a window-level preference, not per tab: widening the name
    /// column in one tab and finding the next one narrow again would read as a
    /// bug.
    fn apply_column_widths_everywhere(&mut self, name: f32, size: f32) {
        for tab in &mut self.tabs {
            if let Some(browser) = tab.browser.as_mut() {
                browser.set_column_widths(name, size);
            }
        }
    }

    fn browser_pane(&mut self, ui: &mut Ui, index: usize, queue: &Queue) {
        let conn = self.tabs[index].conn.lock().unwrap().clone();
        let status = self.tabs[index].status.lock().unwrap().clone();
        let mut hide_dock = false;
        let mut follow_change: Option<bool> = None;
        let mut columns_change: Option<(f32, f32)> = None;
        let mut sort_change: Option<(crate::ui::browser::Sort, crate::ui::browser::Sort)> = None;
        let mut swap_side = false;
        // Applied after the borrow of `self.tabs` ends, like `follow_change`.
        let mut connect_now = false;
        if let Some(browser) = self.ensure_browser(index) {
            if conn.is_none() {
                let (muted, accent) = (theme::muted(ui), theme::accent(ui));
                // A spinner only while something is actually being dialled.
                //
                // `conn.is_none()` is also true for a tab that is waiting for
                // the user to press Connect - a restored tab - and for one
                // whose connection failed. Those drew a spinner forever, and a
                // spinner asks for a repaint every frame, so an idle window
                // never stopped redrawing.
                let dialling = matches!(status, Status::Connecting);
                theme::card_with(ui, 10).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if dialling {
                            ui.add(egui::Spinner::new().size(14.0));
                        }
                        ui.label(
                            egui::RichText::new(tl!("SFTP browser - {0}", status.label()))
                                .size(12.0)
                                .color(if dialling { muted } else { accent }),
                        );
                        if !dialling {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if theme::primary(ui, t!("Connect")).clicked() {
                                        connect_now = true;
                                    }
                                },
                            );
                        }
                    });
                });
                ui.add_space(6.0);
            }
            browser.ui(ui, conn.as_ref(), queue);
            // Both of these are settings rather than per-pane state, and both
            // have to be applied after the borrow of `self.tabs` ends.
            if browser.hide_requested {
                browser.hide_requested = false;
                hide_dock = true;
            }
            if browser.swap_side {
                browser.swap_side = false;
                swap_side = true;
            }
            // Turning follow mode on means "always follow", so it is recorded
            // rather than kept in this pane: the next tab and the next run both
            // start following.
            if browser.follow_changed {
                browser.follow_changed = false;
                follow_change = Some(browser.follow_cwd);
            }
            if let Some((name, size)) = browser.pending_columns.take() {
                columns_change = Some((name, size));
            }
            if let Some(sorts) = browser.pending_sort.take() {
                sort_change = Some(sorts);
            }
        }
        if hide_dock {
            self.toggle_browser_for(index);
            ui.ctx().request_repaint();
        }
        if let Some((name, size)) = columns_change {
            // Only on release, and only when the numbers actually moved: the
            // settings file is written with `atomic_write` + `fsync`, and a
            // per-frame write during a drag would flush the disk continuously.
            self.store.config.browser_name_width = name;
            self.store.config.browser_size_width = size;
            // The other panes keep their own copy; give them the new widths so
            // a split view does not show two different layouts.
            self.apply_column_widths_everywhere(name, size);
            self.dirty = true;
        }
        if let Some((remote, local)) = sort_change {
            // The order the user picked is a preference, like the column
            // widths: written once when it changes, restored on the next launch.
            self.store.config.browser_sort_remote = remote.key.as_config().to_string();
            self.store.config.browser_sort_remote_desc = remote.descending;
            self.store.config.browser_sort_local = local.key.as_config().to_string();
            self.store.config.browser_sort_local_desc = local.descending;
            for tab in &mut self.tabs {
                if let Some(browser) = tab.browser.as_mut() {
                    browser.set_sorts(remote, local);
                }
            }
            self.dirty = true;
        }
        if swap_side {
            self.store.config.sftp_on_left = !self.store.config.sftp_on_left;
            self.dirty = true;
        }
        if let Some(following) = follow_change {
            // Tabs already open follow along, so the switch means the same
            // thing everywhere rather than only where it was pressed. Tabs
            // with no browser yet are seeded from the setting when one opens.
            self.set_follow_everywhere(following);
        }
        if connect_now {
            self.restart_tab(index);
        }
    }

    /// A browser for a new dock, seeded from the settings.
    ///
    /// Every place that makes one goes through here: a panel opened from the
    /// tab menu, from a dropped file, from the layout restore, or from the
    /// first listing must all start in the same mode, or follow-the-terminal
    /// would appear or vanish depending on how the panel was opened.
    fn fresh_browser(&self) -> Browser {
        let mut browser = Browser::new();
        browser.follow_cwd = self.store.config.sftp_follow_cwd;
        // Every browser starts with the stored column widths. Three of the four
        // places a browser is created used to skip this and start at the
        // defaults, so a pane opened later than the first one ignored the
        // widths the user had set.
        browser.set_column_widths(
            self.store.config.browser_name_width,
            self.store.config.browser_size_width,
        );
        browser.set_columns(self.store.config.browser_column_kinds());
        browser.set_sorts(
            crate::ui::browser::Sort::from_config(
                &self.store.config.browser_sort_remote,
                self.store.config.browser_sort_remote_desc,
            ),
            crate::ui::browser::Sort::from_config(
                &self.store.config.browser_sort_local,
                self.store.config.browser_sort_local_desc,
            ),
        );
        browser
    }

    /// Set follow mode on or off everywhere: the setting, every open browser,
    /// and the browsers of tabs that have none yet (they are seeded when made).
    fn set_follow_everywhere(&mut self, following: bool) {
        self.store.config.sftp_follow_cwd = following;
        for tab in &mut self.tabs {
            for pane in &mut tab.panes {
                pane.follow_checked = false;
                pane.cwd_check = None;
                pane.prefer_probe = false;
                pane.probe_fallback_osc7 = false;
                pane.clear_probe();
                pane.reset_probe_backoff();
                pane.probed_cwd = None;
            }
            if let Some(browser) = tab.browser.as_mut() {
                browser.follow_cwd = following;
                browser.follow_changed = false;
            }
        }
        self.dirty = true;
    }

    fn apply_columns_everywhere(&mut self, columns: Vec<crate::config::BrowserColumn>) {
        for tab in &mut self.tabs {
            if let Some(browser) = tab.browser.as_mut() {
                browser.set_columns(columns.clone());
            }
        }
        self.dirty = true;
    }

    /// The tab's browser, created on first use and seeded from the settings.
    fn ensure_browser(&mut self, index: usize) -> Option<&mut Browser> {
        if self.tabs[index].browser.is_none() {
            let browser = self.fresh_browser();
            self.tabs[index].browser = Some(browser);
        }
        let terminal = matches!(self.tabs[index].kind, TabKind::Terminal);
        let browser = self.tabs[index].browser.as_mut()?;
        // Following needs a shell to report its directory. Set here, where the
        // dock is handed to a tab, because a browser created from a *terminal*
        // tab and one created for an SFTP tab are the same struct otherwise:
        // leaving this false hid the follow switch (and its "not reported yet"
        // note) on every tab, which is how the control disappeared entirely.
        browser.follow_available = terminal;
        Some(browser)
    }

    /// Drop one pane's pending follow work.
    ///
    /// A receiver left behind by a pane the user switched away from can move
    /// the browser when they return, and its result is no longer authoritative.
    fn cancel_follow_for(&mut self, index: usize, pane: usize) {
        if let Some(pane) = self
            .tabs
            .get_mut(index)
            .and_then(|tab| tab.panes.get_mut(pane))
        {
            pane.cwd_check = None;
            pane.clear_probe();
            pane.force_probe = false;
            pane.probed_cwd = None;
            pane.prefer_probe = false;
            pane.probe_fallback_osc7 = false;
            // Returning to this pane must run the initial no-OSC7 lookup
            // again; the old answer is no longer authoritative.
            pane.follow_checked = false;
        }
    }

    /// Feed the browser the focused view's latest reported directory, and walk
    /// it there when follow mode is on. Kept out of `terminal_view` so the two
    /// never hold the tab at the same time.
    ///
    /// Follow mode belongs to the docked browser, which belongs to the tab, so
    /// it follows the view the keyboard is in: switching views is how the user
    /// says which shell the file pane should track.
    fn follow_cwd_tick(&mut self, index: usize) {
        const QUIET: std::time::Duration = std::time::Duration::from_millis(250);
        const FALLBACK: std::time::Duration = std::time::Duration::from_secs(1);
        let pane = self.tabs[index].focused;
        let (osc7_cwd, cwd_tick, output_tick) = {
            let emu = self.tabs[index].panes[pane].emu.lock().unwrap();
            (emu.cwd.clone(), emu.cwd_tick, emu.output_tick)
        };
        let running = self.tabs[index].panes[pane]
            .status
            .lock()
            .unwrap()
            .is_live();
        let show = self.tabs[index].show_browser;
        let follow_on = show && running && self.tabs[index].follow_cwd_enabled();
        if !follow_on {
            // Nothing can advance follow until the dock, the connection or the
            // switch comes back. Do not leave a check/force/retry flag that
            // asks the UI for frames for ever.
            let pane = &mut self.tabs[index].panes[pane];
            pane.cwd_check = None;
            pane.clear_probe();
            pane.reset_probe_backoff();
            pane.force_probe = false;
            pane.probed_cwd = None;
            pane.prefer_probe = false;
            pane.probe_fallback_osc7 = false;
            return;
        }
        let now = std::time::Instant::now();
        {
            let pane = &mut self.tabs[index].panes[pane];
            if pane.last_output_tick != output_tick {
                pane.last_output_tick = output_tick;
                pane.last_output_at = now;
            }
            if pane.last_cwd_tick != cwd_tick {
                pane.last_cwd_tick = cwd_tick;
                pane.last_cwd_at = Some(now);
                // A new OSC 7 report is fresher than the /proc snapshot taken
                // after an older cd. Let the report win again.
                pane.prefer_probe = false;
                pane.reset_probe_backoff();
                // A reset screen also advances the tick. Treat it like a new
                // shell: a no-OSC7 shell gets its one initial lookup again.
                pane.follow_checked = false;
            }
            if let Some(check) = pane.cwd_check {
                if cwd_tick != check.cwd_tick {
                    pane.cwd_check = None;
                    pane.prefer_probe = false;
                } else {
                    let quiet = output_tick != check.output_tick
                        && now.duration_since(pane.last_output_at) >= QUIET;
                    if quiet || now.duration_since(check.at) >= FALLBACK {
                        log::debug!(
                            "cwd check finished: quiet={quiet} fallback={}",
                            now.duration_since(check.at) >= FALLBACK
                        );
                        pane.cwd_check = None;
                        pane.force_probe = true;
                        pane.prefer_probe = true;
                    }
                }
            }
            // One lookup when follow is turned on or the dock opens, but only
            // for a shell that has never reported OSC 7. A shell that does
            // report is trusted until a cd gives us a reason to re-check it.
            if follow_on && !pane.follow_checked {
                pane.follow_checked = true;
                // A fresh OSC 7 is trusted. A missing *or old* report is
                // verified once: the user's report was a `/root` report from
                // login still on screen while the shell had later moved.
                let stale = pane
                    .last_cwd_at
                    .is_none_or(|at| now.duration_since(at) >= std::time::Duration::from_secs(2));
                if osc7_cwd.is_none() || stale {
                    pane.force_probe = true;
                    pane.prefer_probe = true;
                    pane.probe_fallback_osc7 = osc7_cwd.is_some();
                }
            }
        }
        // Poll an in-flight probe every frame, not only while `force_probe` is
        // set: the forced call starts the worker and clears the flag, so the
        // answer would otherwise never be read (the browser stayed on the old
        // directory even though the probe had returned the new one).
        let (force, in_flight, retry_due) = {
            let pane = &self.tabs[index].panes[pane];
            (
                pane.force_probe,
                pane.probe_rx.is_some(),
                pane.probe_retry_at.is_some_and(|at| now >= at),
            )
        };
        if follow_on && (force || in_flight || retry_due) {
            self.poll_probed_cwd(index, pane, force);
        }

        let pane = &self.tabs[index].panes[pane];
        let prefer = pane.prefer_probe;
        let probed = pane.probed_cwd.clone();
        let fallback = pane.probe_fallback_osc7;
        // While the one-shot check is in flight, "not reported yet" is not a
        // failure; suppress the hint until it actually comes back empty.
        let checking = pane.cwd_check.is_some() || pane.probe_rx.is_some() || pane.force_probe;
        let cwd = if prefer {
            match probed {
                Some(path) => Some(path),
                // A verification probe that cannot read /proc must not throw
                // away a working OSC 7 report. A cd-triggered probe may not
                // fall back: that report is the one suspected of being stale.
                None if fallback && !checking => osc7_cwd.clone(),
                None => None,
            }
        } else {
            osc7_cwd.or(probed)
        };
        let has_cwd = cwd.is_some();
        let reported = has_cwd || checking;

        let tab = &mut self.tabs[index];
        let follow = tab.show_browser && tab.follow_cwd_enabled() && has_cwd;
        let conn = if follow {
            tab.conn.lock().unwrap().clone()
        } else {
            None
        };
        if let Some(browser) = tab.browser.as_mut() {
            browser.note_cwd_reported(reported);
            if let (Some(cwd), Some(conn)) = (cwd, conn) {
                // One rule, in one place: `follow` decides whether this report
                // means a move.
                browser.follow(&conn, cwd);
            }
        }
    }

    /// Ask the connection where one view's shell is. Forced probes ignore the
    /// 2 s floor; the answer lands in that view's `probed_cwd` on a later frame.
    fn poll_probed_cwd(&mut self, index: usize, pane: usize, force: bool) {
        const INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
        // An answer from the probe spawned on an earlier frame, if it is in.
        // `None` is an answer too - a shell with no readable `/proc`, a server
        // that says nothing. Waiting for `Some` left the receiver in place for
        // good, and every later frame returned "still in flight", so follow
        // mode never probed again for the life of the view.
        if self.tabs[index].panes[pane].probe_rx.is_some() {
            // `Err(Disconnected)` is not "still in flight": the worker died
            // without answering. Treating it as pending kept the receiver in
            // place for good, so the probe never ran again.
            let received = match self.tabs[index].panes[pane]
                .probe_rx
                .as_mut()
                .map(|rx| rx.try_recv())
            {
                Some(Ok(answer)) => Some(answer),
                Some(Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)) => {
                    self.tabs[index].panes[pane].finish_probe(None);
                    return;
                }
                Some(Err(tokio::sync::mpsc::error::TryRecvError::Empty)) => return,
                None => return,
            };
            let Some(answer) = received else {
                return;
            };
            // An answer of `None` is also an answer: the server declined to
            // confirm a directory. Keeping the old `/a` left follow on a path
            // the shell had left.
            self.tabs[index].panes[pane].finish_probe(answer);
            return;
        }
        let now = std::time::Instant::now();
        let Some(conn) = self.tabs[index].conn.lock().unwrap().clone() else {
            // No connection to ask yet. Keep (or arm) a retry instead of
            // consuming the pending force/retry state with no probe.
            let pane = &mut self.tabs[index].panes[pane];
            pane.force_probe = false;
            if pane.probe_retry_at.is_none_or(|at| now >= at) {
                pane.probe_retry_at =
                    Some(now + std::time::Duration::from_secs(5));
            }
            return;
        };
        if let Some(at) = self.tabs[index].panes[pane].probe_retry_at {
            if now < at {
                self.tabs[index].panes[pane].force_probe = false;
                return;
            }
            // The backoff window expired: retry even without a fresh user
            // action, otherwise one failed probe strands follow mode for the
            // rest of the session.
            self.tabs[index].panes[pane].probe_retry_at = None;
        }
        if !force
            && self.tabs[index].panes[pane]
                .probed_at
                .is_some_and(|at| now.duration_since(at) < INTERVAL)
        {
            return;
        }
        self.tabs[index].panes[pane].force_probe = false;
        self.tabs[index].panes[pane].probed_at = Some(now);
        log::debug!("starting cwd probe (force={force})");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.tabs[index].panes[pane].probe_rx = Some(rx);
        let ctx = self.ctx.clone();
        let task = self.runtime.clone().spawn(async move {
            let mut paths = conn.probe_cwd().await;
            // Two sessions for the same user: do not guess which shell is ours.
            let cwd = if paths.len() == 1 { paths.pop() } else { None };
            let _ = tx.send(cwd);
            // The answer arrives after the shell has gone quiet; wake the
            // window so the browser can walk there without another key press.
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
        self.tabs[index].panes[pane].probe_abort = Some(task.abort_handle());
    }

    fn scp_pane(&mut self, ui: &mut Ui, index: usize, queue: &Queue) {
        let conn = self.tabs[index].conn.lock().unwrap().clone();
        let status = self.tabs[index].status.lock().unwrap().clone();
        let session = self.tabs[index].session.clone();
        let (good, warn, bad, idle) = theme::tones(ui);
        let (muted, accent) = (theme::muted(ui), theme::accent(ui));
        let color = match &status {
            Status::Running => good,
            Status::Connecting => warn,
            Status::Idle => idle,
            Status::Failed(_) => bad,
            Status::Closed(_) => idle,
        };
        theme::card_with(ui, 10).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                theme::dot(ui, color);
                ui.label(
                    egui::RichText::new(tl!("SCP"))
                        .size(12.5)
                        .strong()
                        .color(accent),
                );
                ui.label(egui::RichText::new(status.label()).size(12.0).color(color));
                ui.separator();
                ui.label(
                    egui::RichText::new(session.target())
                        .size(12.0)
                        .color(muted),
                );
                ui.label(
                    egui::RichText::new(match session.scp_direction {
                        crate::config::ScpDirection::Download => t!("Download"),
                        crate::config::ScpDirection::Upload => t!("Upload"),
                    })
                    .size(12.0)
                    .color(muted),
                );
                if !session.remote_path.is_empty() {
                    ui.monospace(session.remote_path);
                }
                if !session.local_path.is_empty() {
                    ui.monospace(session.local_path);
                }
            });
        });
        ui.add_space(8.0);
        let jobs = self.queue.jobs();
        if jobs.is_empty() {
            ui.weak(t!("Nothing queued"));
        } else {
            ui.horizontal_wrapped(|ui| {
                for job in jobs {
                    let state = job.snapshot();
                    theme::meter(
                        ui,
                        state.percent() / 100.0,
                        190.0,
                        format!("{} {}", job.direction.arrow(), state.current),
                        accent,
                    );
                }
            });
        }
        if conn.is_none() {
            // The state says which it is. A hard-coded "connecting..." claimed
            // a transfer was dialling when the tab was only waiting for the
            // user to press Connect, and when it had already failed.
            let dialling = matches!(status, Status::Connecting);
            ui.horizontal(|ui| {
                if dialling {
                    ui.add(egui::Spinner::new().size(13.0));
                }
                ui.label(
                    egui::RichText::new(if dialling {
                        tl!("connecting...").to_string()
                    } else {
                        status.label().to_string()
                    })
                    .size(12.0)
                    .color(theme::muted(ui)),
                );
            });
        }
        ui.separator();
        self.browser_pane(ui, index, queue);
    }
    fn welcome(&mut self, ui: &mut Ui) {
        let v = ui.visuals();
        let (raised, border, hover, muted, text) = (
            v.window_fill,
            v.widgets.noninteractive.bg_stroke.color,
            v.widgets.hovered.weak_bg_fill,
            theme::muted(ui),
            v.text_color(),
        );
        // The card is a fixed width, so it has to be pushed to the middle of
        // the panel by hand: a left-to-right layout would otherwise park it
        // against the sidebar.
        let full = ui.available_width();
        let width = full.min(600.0);
        let indent = ((full - width) / 2.0).max(0.0);

        let mut action: Option<u8> = None;
        // The two rows are painted text rather than widgets, so they get the
        // same tightened label every button does.
        let ssh_row = tl!("New SSH session");
        let ssh_detail = t!("Host, credentials and terminal options").to_string();
        let bookmarks_row = tl!("View bookmarks");
        let bookmarks_detail = t!("Open a saved session from the list").to_string();
        let settings_row = tl!("Settings");
        let settings_detail = t!("Appearance, terminal and defaults").to_string();
        let rows: [(&str, &str, &str); 3] = [
            ("\u{1f5a5}", &ssh_row, &ssh_detail),
            ("\u{1f4d1}", &bookmarks_row, &bookmarks_detail),
            ("\u{2699}", &settings_row, &settings_detail),
        ];
        // The card is content-sized, so its height is known up front and the
        // whole block - card plus the hint line - can be centred.
        let card_h =
            36.0 + 44.0 + 18.0 + rows.len() as f32 * 58.0 + (rows.len() as f32 - 1.0) * 8.0;
        let slack = (ui.available_height() - card_h - 46.0).max(0.0) / 2.0;
        ui.add_space(slack.max(12.0));
        ui.horizontal(|ui| {
            ui.add_space(indent);
            ui.allocate_ui_with_layout(
                Vec2::new(width, card_h),
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    egui::Frame::new()
                        .fill(raised)
                        .stroke((1.0, border))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::same(18))
                        .show(ui, |ui| {
                            ui.set_width(width - 36.0);
                            ui.horizontal(|ui| {
                                theme::logo(ui, 44.0);
                                ui.add_space(6.0);
                                ui.vertical(|ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(tl!("myterm"))
                                                .size(22.0)
                                                .strong()
                                                .color(text),
                                        );
                                        let version = format!("v{}", crate::config::APP_VERSION);
                                        theme::badge(ui, &version, muted, hover);
                                    });
                                    ui.label(
                                        egui::RichText::new(tl!("SSH / SFTP client"))
                                            .size(12.5)
                                            .color(muted),
                                    );
                                });
                            });
                            ui.add_space(18.0);
                            for (index, (glyph, title, detail)) in rows.iter().enumerate() {
                                if welcome_row(ui, width - 36.0, glyph, title, detail) {
                                    action = Some(index as u8);
                                }
                                if index + 1 < rows.len() {
                                    ui.add_space(8.0);
                                }
                            }
                        });
                },
            );
        });

        ui.add_space(16.0);
        ui.vertical_centered(|ui| {
            let hint = if self.store.sessions.is_empty() {
                t!("No saved sessions").to_string()
            } else {
                t!("{0} saved session(s)", self.store.sessions.len())
            };
            ui.label(egui::RichText::new(hint).size(12.0).color(muted));
            // A first-run user has no list in view if the panel happens to be
            // hidden, and no idea the welcome card's hint is only reachable
            // through a menu. One press puts the list on screen.
            if !self.sidebar_visible() {
                ui.add_space(4.0);
                if theme::ghost(ui, t!("Show the session list")).clicked() {
                    self.toggle_sidebar();
                }
            }
        });

        match action {
            Some(0) => self.open_new_bookmark(Protocol::Ssh),
            Some(1) => self.show_bookmarks_window = true,
            Some(2) => self.show_settings = true,
            _ => {}
        }
    }
}

/// The version, kept out of the way in a corner.
fn version_label(ui: &mut Ui, color: Color32) {
    ui.label(
        egui::RichText::new(crate::config::app_build_short())
            .size(11.0)
            .color(color),
    );
}

/// A session name made safe to use as a file name.
///
/// Session names are free text - Chinese, slashes, colons - and a name that
/// contains a slash would either fail to write or land in a directory the user
/// did not choose. Everything outside a conservative set becomes a dash.
fn sanitize_for_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['-', '.']).to_string();
    if trimmed.is_empty() {
        "session".to_string()
    } else {
        trimmed.chars().take(60).collect()
    }
}

/// `20261129-105412`, in local time, for a file name.
fn timestamp_for_filename() -> String {
    let now = std::time::SystemTime::now();
    let since = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Local time without a timezone database: the offset the OS reports now.
    let local = local_offset_seconds();
    let secs = since as i64 + local;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// The local UTC offset in seconds, read from `date +%z` where it is available.
///
/// A timezone database is a heavy dependency for one timestamp; asking the
/// system costs a process launch, once per export.
fn local_offset_seconds() -> i64 {
    #[cfg(unix)]
    {
        // `localtime_r` instead of spawning `date`: this runs on the UI thread
        // (the export names its file after the clock), and a fork+exec in a
        // process with a render thread and a tokio runtime can stall on a lock
        // the child inherits. glibc already carries the timezone data, so the
        // C call is both cheaper and free of that hazard.
        //
        // The struct only fills the fields glibc declares before `tm_gmtoff`,
        // so a zeroed buffer of the right size is enough - the platform's own
        // definition is larger, and writing past our copy would be the bug.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_secs() as libc::time_t)
            .unwrap_or(0);
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: `now` is a valid time_t and `tm` is a live, aligned `libc::tm`
        // for the duration of the call, which is what `localtime_r` requires.
        let ok = unsafe { !libc::localtime_r(&now, &mut tm).is_null() };
        if ok {
            return tm.tm_gmtoff as i64;
        }
        0
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Days since the Unix epoch to a calendar date, the civil-from-days algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Prepend a timestamp to the line each command was typed on.
///
/// The buffer is plain text with no record of where a command began, so this
/// works the other way round: for each command, find its row from the bottom
/// and put the time before it. Commands are matched from the newest backwards,

/// One tab in the strip: a status light, the title and a close box.
///
/// Painted by hand so the selected tab can merge into the panel below it and
/// the close box can show up only on the tab the pointer is on. The close box
/// is its own interactable: it lives inside the tab, and egui hands a click to
/// the box laid out last under the pointer, which is the only way to tell the
/// two apart. A press origin will not do - egui clears it the moment the
/// button is released, so the very frame a click is reported has no origin.
/// A browser seeded from the stored settings.
///
/// Free rather than a method: several call sites already hold a borrow of
/// `self.tabs`, which a `&self` method would overlap.
fn seeded_browser(config: &crate::config::Config) -> Browser {
    let mut browser = Browser::new();
    browser.follow_cwd = config.sftp_follow_cwd;
    browser.set_column_widths(config.browser_name_width, config.browser_size_width);
    // The order the user picked last time. Missing here meant a browser created
    // this way came back sorted by name - two of the four constructors had
    // already drifted apart, which is how it went unnoticed.
    browser.set_sorts(
        crate::ui::browser::Sort::from_config(
            &config.browser_sort_remote,
            config.browser_sort_remote_desc,
        ),
        crate::ui::browser::Sort::from_config(
            &config.browser_sort_local,
            config.browser_sort_local_desc,
        ),
    );
    browser
}

/// One row of the vertical tab strip.
///
/// The same information as [`tab_button`] laid out left to right, because a
/// column has width for a status dot, an icon and a title on one line and no
/// room to stack them. The selected row is marked with a fill and an accent
/// bar on its leading edge rather than the underline the horizontal strip
/// uses, which is the shape a sidebar uses everywhere else on the desktop.
fn side_tab_row(
    ui: &mut Ui,
    title: &str,
    full_title: &str,
    icon: &str,
    dot: Color32,
    selected: bool,
    index: usize,
    views: usize,
    news: bool,
    compact: bool,
) -> (Response, Response) {
    let v = ui.visuals().clone();
    let (accent, muted, text) = (theme::accent(ui), theme::muted(ui), v.text_color());
    let height = 28.0;
    let width = ui.available_width();
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, height), Sense::click_and_drag());
    let close = Rect::from_min_size(
        Pos2::new(rect.right() - 20.0, rect.center().y - 8.5),
        Vec2::splat(17.0),
    );
    // Collapsed to icons there is no room for a close chip; return a hover
    // response that still carries the context menu the caller attaches.
    let close_button = if compact {
        ui.interact(
            Rect::from_min_size(rect.center(), Vec2::ZERO),
            ui.id().with(("side-tab-close", index)),
            Sense::hover(),
        )
    } else {
        ui.interact(
            close,
            ui.id().with(("side-tab-close", index)),
            Sense::click(),
        )
    };
    let lit = response.hovered() || close_button.hovered();
    let radius = egui::CornerRadius::same(7);

    if selected {
        ui.painter()
            .rect_filled(rect, radius, theme::accent_dim(ui));
        // The leading bar: a sidebar's way of saying "this is the one".
        let bar = Rect::from_min_size(rect.min, Vec2::new(2.5, rect.height()));
        ui.painter()
            .rect_filled(bar, egui::CornerRadius::same(2), accent);
    } else if lit {
        ui.painter()
            .rect_filled(rect, radius, v.widgets.hovered.weak_bg_fill);
    }

    if compact {
        // One icon, a status dot and the selection bar. The title is in the
        // tooltip; the row is still clickable and carries its context menu.
        ui.painter().text(
            Pos2::new(rect.center().x + 3.0, rect.center().y),
            Align2::CENTER_CENTER,
            icon,
            FontId::proportional(14.0),
            if selected { text } else { muted },
        );
        ui.painter()
            .circle_filled(Pos2::new(rect.left() + 7.0, rect.center().y), 2.8, dot);
        if news {
            ui.painter().circle_filled(
                Pos2::new(rect.right() - 6.0, rect.top() + 6.0),
                2.5,
                accent,
            );
        }
        return (response.on_hover_text(full_title), close_button);
    }

    let mut x = rect.left() + 9.0;
    ui.painter()
        .circle_filled(Pos2::new(x, rect.center().y), 3.0, dot);
    x += 9.0;
    ui.painter().text(
        Pos2::new(x, rect.center().y),
        Align2::LEFT_CENTER,
        icon,
        FontId::proportional(11.0),
        muted,
    );
    x += 15.0;

    // The title gets the room left between the icon and the close chip. It is
    // shortened by the caller; drawing it clipped as well keeps a long name
    // from running under the chip on the narrowest strip.
    let label_right = close.left() - 6.0 - if views > 1 { 16.0 } else { 0.0 };
    let painter = ui.painter().with_clip_rect(Rect::from_min_max(
        Pos2::new(x, rect.top()),
        Pos2::new(label_right.max(x + 1.0), rect.bottom()),
    ));
    painter.text(
        Pos2::new(x, rect.center().y),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(12.0),
        if selected || lit {
            text
        } else {
            text.gamma_multiply(0.88)
        },
    );

    if views > 1 {
        ui.painter().text(
            Pos2::new(close.left() - 8.0, rect.center().y),
            Align2::RIGHT_CENTER,
            views.to_string(),
            FontId::proportional(10.0),
            muted,
        );
    }
    if news {
        // A dot rather than the horizontal strip's tint: on a row that already
        // has a status colour, a second colour needs to be a shape.
        ui.painter()
            .circle_filled(Pos2::new(rect.right() - 4.0, rect.top() + 5.0), 2.5, accent);
    }
    let hovered = close_button.hovered();
    if hovered {
        ui.painter()
            .circle_filled(close_button.rect.center(), 8.0, theme::accent_dim(ui));
    }
    ui.painter().text(
        close_button.rect.center(),
        Align2::CENTER_CENTER,
        "\u{2715}",
        FontId::proportional(9.5),
        if hovered { text } else { muted },
    );
    (response.on_hover_text(full_title), close_button)
}

/// Whether the row above the side panels has to be allocated.
///
/// An empty `horizontal` still reserves one text row in egui. Skipping it when
/// both fallback switches are hidden keeps the SFTP dock and the terminal
/// aligned with the side tab strip instead of leaving a blank line above them.
fn panel_switch_row_needed(sessions: bool, show_dock: bool, dock_shown: bool) -> bool {
    !sessions || (show_dock && !dock_shown)
}

fn session_list_switch(ui: &mut Ui) -> bool {
    theme::ghost(ui, "\u{2261}")
        .on_hover_text(t!("Show the session list"))
        .clicked()
}

/// The file browser's hide/show switch.
///
/// The swap-side control lives in the browser's own toolbar, before Refresh:
/// two identical `⇄` buttons, one above the other, looked like a rendering
/// mistake and gave two places to change one setting.
fn browser_switch(ui: &mut Ui, dock_shown: bool) -> bool {
    // A folder, not another hamburger: the session-list fallback beside it
    // already uses the three-line glyph, and two identical icons were easy to
    // confuse when both panels were docked on the same side.
    let (icon, tip) = if dock_shown {
        ("\u{1f4c2}", t!("Hide the file browser"))
    } else {
        ("\u{1f4c1}", t!("Show the file browser"))
    };
    theme::ghost(ui, icon)
        .on_hover_text(tip)
        .on_hover_text(t!("Toggle SFTP browser\tCtrl+Shift+B"))
        .clicked()
}

/// Where an active tab index lands after `from` is moved to `to`.
///
/// `to` is the moved tab's final index after its old slot has been removed.
fn remap_after_move(index: usize, from: usize, to: usize) -> usize {
    if index == from {
        to
    } else if from < index && index <= to {
        index - 1
    } else if to <= index && index < from {
        index + 1
    } else {
        index
    }
}

/// The gap index a pointer names in a tab strip.
///
/// `rects` are `(tab index, screen rectangle)` in display order. A pointer
/// before a tab's centre inserts before it; past the last tab inserts after
/// it. Leaving the strip's narrow band cancels the drop instead of moving a
/// tab because the pointer happened to end somewhere else in the window.
fn tab_insertion_index(rects: &[(usize, Rect)], pointer: Pos2, horizontal: bool) -> Option<usize> {
    let (first_index, first) = *rects.first()?;
    let (last_index, last) = *rects.last()?;
    if horizontal {
        if pointer.y < first.top() || pointer.y > last.bottom() {
            return None;
        }
        if pointer.x < first.left() {
            return Some(first_index);
        }
        for (index, rect) in rects {
            if pointer.x < rect.center().x {
                return Some(*index);
            }
        }
        Some(last_index + 1)
    } else {
        if pointer.x < first.left() || pointer.x > last.right() {
            return None;
        }
        if pointer.y < first.top() {
            return Some(first_index);
        }
        for (index, rect) in rects {
            if pointer.y < rect.center().y {
                return Some(*index);
            }
        }
        Some(last_index + 1)
    }
}

/// Paint the insertion marker at a gap in a tab strip.
fn draw_tab_insert_line(
    ui: &Ui,
    rects: &[(usize, Rect)],
    target: usize,
    horizontal: bool,
    accent: Color32,
) {
    let (Some((_, first)), Some((_, last))) = (rects.first(), rects.last()) else {
        return;
    };
    let stroke = egui::Stroke::new(2.0, accent);
    if horizontal {
        let x = rects
            .get(target)
            .map_or(last.right() + 1.0, |(_, rect)| rect.left() - 1.0);
        ui.painter().line_segment(
            [Pos2::new(x, first.top()), Pos2::new(x, last.bottom())],
            stroke,
        );
    } else {
        let y = rects
            .get(target)
            .map_or(last.bottom() + 1.0, |(_, rect)| rect.top() - 1.0);
        ui.painter().line_segment(
            [Pos2::new(first.left(), y), Pos2::new(last.right(), y)],
            stroke,
        );
    }
}

fn tab_button(
    ui: &mut Ui,
    label: &str,
    dot: Color32,
    selected: bool,
    index: usize,
    views: usize,
    news: bool,
) -> (Response, Response) {
    let v = ui.visuals();
    let (raised, hover, accent, muted, text) = (
        v.window_fill,
        v.widgets.hovered.weak_bg_fill,
        theme::accent(ui),
        theme::muted(ui),
        v.text_color(),
    );
    let font = FontId::proportional(12.5);
    let wanted = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), text)
        .size()
        .x;
    let width = (wanted + 58.0).clamp(112.0, 232.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 29.0), Sense::click_and_drag());
    let close = Rect::from_min_size(
        Pos2::new(rect.right() - 22.0, rect.center().y - 9.0),
        Vec2::splat(17.0),
    );
    let close_button = ui.interact(close, ui.id().with(("tab-close", index)), Sense::click());
    let lit = response.hovered() || close_button.hovered();
    let top = egui::CornerRadius {
        nw: 9,
        ne: 9,
        sw: 0,
        se: 0,
    };
    if selected {
        ui.painter().rect_filled(rect, top, raised);
    } else if lit {
        ui.painter().rect_filled(rect.shrink(1.0), top, hover);
    }
    if selected {
        let bar = Rect::from_min_size(
            Pos2::new(rect.left() + 7.0, rect.bottom() - 2.5),
            Vec2::new(rect.width() - 14.0, 2.0),
        );
        ui.painter().rect_filled(bar, CornerRadius::same(1), accent);
    }
    ui.painter().circle_filled(
        Pos2::new(rect.left() + 12.0, rect.center().y - 1.0),
        3.5,
        dot,
    );
    ui.painter().text(
        Pos2::new(rect.left() + 22.0, rect.center().y - 1.0),
        Align2::LEFT_CENTER,
        label,
        font.clone(),
        if selected { text } else { muted },
    );
    // A tab split into several views says so in its own corner, where the
    // strip can be scanned without opening anything.
    if views > 1 {
        let badge = format!("\u{25ab}{views}");
        let right = if lit || selected {
            close.left() - 8.0
        } else {
            rect.right() - 8.0
        };
        ui.painter().text(
            Pos2::new(right, rect.center().y - 1.0),
            Align2::RIGHT_CENTER,
            badge,
            FontId::proportional(9.5),
            muted,
        );
    }
    // Output arrived while the user was looking somewhere else: the tab is
    // tinted and carries a dot, so a build left running is visible without
    // opening it. The tint is the accent at low alpha, which reads on both the
    // light and the dark looks.
    if news {
        let tint = accent.gamma_multiply(0.16);
        ui.painter().rect_filled(rect.shrink(1.0), top, tint);
        ui.painter().circle_filled(
            Pos2::new(rect.right() - 30.0, rect.top() + 6.0),
            3.0,
            accent,
        );
    }
    if lit || selected {
        if close_button.hovered() {
            ui.painter().circle_filled(close.center(), 8.5, hover);
        }
        ui.painter().text(
            close.center(),
            Align2::CENTER_CENTER,
            "\u{2715}",
            FontId::proportional(10.5),
            if close_button.hovered() { text } else { muted },
        );
    }
    (
        response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(label),
        close_button
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(t!("Close tab")),
    )
}

/// One row of the welcome card: a glyph tile, a title and a one-line pitch.
///
/// It is painted rather than built out of widgets so the whole row is a single
/// hit target, and the accent border only shows when the pointer is on it.
fn welcome_row(ui: &mut Ui, width: f32, glyph: &str, title: &str, detail: &str) -> bool {
    let v = ui.visuals();
    let (border, hover_border, face, hover_face, accent_dim, on_dim, muted, text) = (
        v.widgets.noninteractive.bg_stroke.color,
        theme::accent(ui),
        v.widgets.inactive.weak_bg_fill,
        v.widgets.hovered.weak_bg_fill,
        theme::accent_dim(ui),
        theme::accent(ui),
        theme::muted(ui),
        v.text_color(),
    );
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 58.0), Sense::click());
    let hovered = response.hovered();
    ui.painter().rect(
        rect,
        CornerRadius::same(11),
        if hovered { hover_face } else { face },
        (1.0, if hovered { hover_border } else { border }),
        StrokeKind::Inside,
    );
    let tile = Rect::from_center_size(
        Pos2::new(rect.left() + 29.0, rect.center().y),
        Vec2::splat(32.0),
    );
    ui.painter()
        .rect_filled(tile, CornerRadius::same(10), accent_dim);
    ui.painter().text(
        tile.center(),
        Align2::CENTER_CENTER,
        glyph,
        FontId::proportional(16.0),
        on_dim,
    );
    let x = tile.right() + 13.0;
    ui.painter().text(
        Pos2::new(x, rect.center().y - 10.0),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(14.0),
        text,
    );
    ui.painter().text(
        Pos2::new(x, rect.center().y + 10.0),
        Align2::LEFT_CENTER,
        detail,
        FontId::proportional(11.5),
        muted,
    );
    // No hover text: the row already says its name in full, and a tooltip that
    // repeats it lands on the row below - which is what made the second and
    // third entries look like they had overlapping labels.
    response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

/// Turn the stored setting into the language to use right now.
pub fn resolve_lang(setting: &str) -> Lang {
    Lang::parse(setting).unwrap_or_else(i18n::detect)
}

/// Everything the status bar needs, lifted out of the active tab up front so
/// drawing it never has to hold a borrow of the tab list.
struct SessionBar {
    status: Status,
    size: String,
    tunnels: usize,
    target: String,
    remote: bool,
    monitor: bool,
    info: Option<ServerInfo>,
}

/// The live server read-out: compact pills that stay quiet until a number
/// is worth worrying about. Host, CPU, memory, traffic, uptime, sessions
/// and disks, laid out left to right in that order.
fn monitor_bar(ui: &mut Ui, info: &ServerInfo) {
    let (good, warn, bad, dim) = theme::tones(ui);
    let accent = theme::accent(ui);
    let tone = |percent: f64| {
        if percent >= 90.0 {
            bad
        } else if percent >= 75.0 {
            warn
        } else {
            good
        }
    };
    let load = format!(
        "load {:.2} / {:.2} / {:.2}",
        info.load[0], info.load[1], info.load[2]
    );
    let note = |ui: &mut Ui, text: String| -> Response {
        ui.label(egui::RichText::new(text).size(11.5).color(dim))
    };

    egui::ScrollArea::horizontal()
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if !info.hostname.is_empty() {
                    let mut hover = load.clone();
                    if !info.kernel.is_empty() {
                        hover = format!("{}{}\n{}", info.os, info.kernel, hover);
                    }
                    ui.label(
                        egui::RichText::new(info.hostname.clone())
                            .size(11.5)
                            .color(accent),
                    )
                    .on_hover_text(hover);
                    ui.separator();
                }
                theme::meter(
                    ui,
                    (info.cpu / 100.0) as f32,
                    86.0,
                    t!("CPU {0}%", format!("{:.0}", info.cpu)),
                    tone(info.cpu),
                )
                .on_hover_text(load);
                if info.mem_total > 0 {
                    let percent = info.mem_used as f64 / info.mem_total as f64 * 100.0;
                    theme::meter(
                        ui,
                        (percent / 100.0) as f32,
                        140.0,
                        format!(
                            "{} / {}",
                            human_size(info.mem_used),
                            human_size(info.mem_total)
                        ),
                        tone(percent),
                    )
                    .on_hover_text(t!("{0}% of RAM in use", format!("{:.0}", percent)));
                }
                if info.swap_total > 0 {
                    let percent = info.swap_used as f64 / info.swap_total as f64 * 100.0;
                    theme::meter(
                        ui,
                        (percent / 100.0) as f32,
                        116.0,
                        format!(
                            "swap {} / {}",
                            human_size(info.swap_used),
                            human_size(info.swap_total)
                        ),
                        tone(percent),
                    );
                }
                ui.separator();
                note(ui, format!("\u{2191} {}", human_rate(info.tx)))
                    .on_hover_text(t!("Sent since the previous sample"));
                note(ui, format!("\u{2193} {}", human_rate(info.rx)))
                    .on_hover_text(t!("Received since the previous sample"));
                ui.separator();
                note(ui, format!("\u{23f1} {}", human_uptime(info.uptime)))
                    .on_hover_text(t!("Uptime"));
                ui.separator();
                if !info.users.is_empty() {
                    note(ui, format!("\u{1f465} {}", info.users.join(" ")))
                        .on_hover_text(t!("Logged-in accounts"));
                    ui.separator();
                }
                for disk in &info.disks {
                    ui.label(
                        egui::RichText::new(format!("{} {:.0}%", disk.mount, disk.percent))
                            .size(11.5)
                            .color(tone(disk.percent)),
                    )
                    .on_hover_text(t!(
                        "{0} free of {1} ({2}% used)",
                        human_size(disk.free),
                        human_size(disk.total),
                        format!("{:.0}", disk.percent)
                    ));
                }
            });
        });
}
fn open_in_file_manager(path: &std::path::Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}
// ---------------------------------------------------------------------------
// Windows and modals
// ---------------------------------------------------------------------------

impl App {
    /// Everything that floats above the panels.
    fn dialogs(&mut self, ctx: &Context) {
        let mut close_transfers = false;
        let mut close_about = false;
        egui::Area::new(egui::Id::new("dialogs"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::Pos2::ZERO)
            .show(ctx, |ui| {
                self.session_editor(ui);
                self.editor_deleted_ui(ui);
                self.name_prompt_ui(ui);
                self.pending_ui(ui);
                self.confirm_close_ui(ui);
                self.confirm_folder_delete_ui(ui);
                self.confirm_restart_ui(ui);
                self.workspace_runner_ui(ui);

                if self.show_settings {
                    let mut settings_open = true;
                    let mut security = false;
                    let encrypted = self.store.sessions_encrypted();
                    // Read before the dialog borrows the config: a change to
                    // the follow switch there has to reach the panels that are
                    // already open, the same way the toolbar toggle does.
                    let follow_was = self.store.config.sftp_follow_cwd;
                    // The column widths are the same kind of setting: the
                    // numbers in the dialog have to move the tables that are
                    // already on screen, not only the ones opened afterwards.
                    let columns_were = (
                        self.store.config.browser_name_width,
                        self.store.config.browser_size_width,
                    );
                    let list_were = self.store.config.browser_column_kinds();
                    // The suggestion switch is stored on every pane, seeded
                    // when the pane was made. Reading it only there meant
                    // unticking it changed nothing until the next tab - which
                    // is why it looked like the setting did not work.
                    let suggest_was = self.store.config.history_suggest;
                    let encryption_manageable = !self.read_only || self.store.sessions_locked();
                    if dialogs::settings_dialog(
                        ui,
                        &mut self.store.config,
                        &mut settings_open,
                        encrypted,
                        encryption_manageable,
                        &mut security,
                        &mut self.lock_prompt,
                    ) {
                        self.dirty = true;
                    }
                    if self.store.config.sftp_follow_cwd != follow_was {
                        let following = self.store.config.sftp_follow_cwd;
                        self.set_follow_everywhere(following);
                    }
                    let columns_are = (
                        self.store.config.browser_name_width,
                        self.store.config.browser_size_width,
                    );
                    if columns_are != columns_were {
                        self.apply_column_widths_everywhere(columns_are.0, columns_are.1);
                    }
                    let list_are = self.store.config.browser_column_kinds();
                    if list_are != list_were {
                        self.apply_columns_everywhere(list_are);
                    }
                    if self.store.config.history_suggest != suggest_was {
                        let suggest = self.store.config.history_suggest;
                        for tab in &mut self.tabs {
                            for pane in &mut tab.panes {
                                pane.view.suggest = suggest;
                                if !suggest {
                                    pane.view.suggesting = false;
                                }
                            }
                        }
                    }
                    if security && (self.store.sessions_writable() || self.store.sessions_locked())
                    {
                        self.security = Some(super::security::SecurityDialog::manage(&self.store));
                    }
                    if !settings_open {
                        self.show_settings = false;
                    }
                }
                if self.lock_prompt {
                    let had = !self.store.config.lock_password_hash.is_empty();
                    let mut typed = std::mem::take(&mut self.lock_typed);
                    let mut repeated = std::mem::take(&mut self.lock_repeated);
                    match dialogs::lock_password_dialog(
                        ui,
                        &mut self.store.config,
                        &mut typed,
                        &mut repeated,
                        had,
                    ) {
                        Some(saved) => {
                            self.lock_prompt = false;
                            if saved {
                                self.dirty = true;
                            }
                        }
                        None => {
                            self.lock_typed = typed;
                            self.lock_repeated = repeated;
                        }
                    }
                }
                if self.show_transfers && dialogs::transfers_dialog(ui, &self.queue) {
                    close_transfers = true;
                }
                if self.show_about {
                    close_about = dialogs::about_dialog(ui);
                }
                if self.show_history {
                    let history = self.history.clone();
                    // The open flag must live across frames: a local `true`
                    // reset every frame means the close box only closes the
                    // window for the frame it was clicked in, and the next
                    // frame opens it again.
                    let mut open = self.show_history;
                    let mut guard = history.lock().unwrap();
                    let protected = guard.is_encrypted();
                    let chosen = crate::ui::history_ui::history_window(
                        ui,
                        &mut guard,
                        &mut open,
                        &mut self.history_query,
                        protected,
                    );
                    drop(guard);
                    if let Some(line) = chosen {
                        self.insert_history_line(&line);
                    }
                    self.show_history = open;
                }
                if self.show_bookmarks_window {
                    let live: Vec<String> = self
                        .tabs
                        .iter()
                        .filter(|tab| tab.is_live())
                        .map(|tab| tab.session.target())
                        .collect();
                    let mut open = self.show_bookmarks_window;
                    let actions = crate::ui::bookmarks::window(
                        ui,
                        &self.store.sessions,
                        &live,
                        &mut open,
                        &mut self.bookmarks_query,
                    );
                    self.show_bookmarks_window = open;
                    if let Some(index) = actions.connect {
                        if let Some(session) = self.store.sessions.get(index).cloned() {
                            self.launch(session);
                        }
                    }
                    if let Some(index) = actions.edit {
                        if let Some(session) = self.store.sessions.get(index).cloned() {
                            self.editor_origin = Some(session.clone());
                            self.editor = Some(
                                dialogs::SessionEditor::new(session, t!("Session properties"))
                                    .with_store_passwords(self.store.config.store_passwords),
                            );
                        }
                    }
                    if let Some(index) = actions.delete {
                        if self.editor_origin.as_ref().is_some_and(|origin| {
                            self.store
                                .sessions
                                .get(index)
                                .is_some_and(|saved| Store::is_same_session(saved, origin))
                        }) {
                            self.storage_error = Some(
                                t!("Close the bookmark editor before deleting this session")
                                    .to_string(),
                            );
                        } else {
                            self.store.remove(index);
                            self.dirty = true;
                        }
                    }
                    if let Some((from, insert_before, folder)) = actions.reorder {
                        if self
                            .store
                            .reorder_session(from, insert_before, Some(&folder))
                        {
                            self.dirty = true;
                        }
                    }
                    if let Some(protocol) = actions.new_session {
                        self.open_new_bookmark(protocol);
                    }
                    if let Some(parent) = actions.new_folder {
                        self.name_prompt = Some(NamePrompt {
                            title: if parent.is_empty() {
                                t!("New folder").to_string()
                            } else {
                                t!("New folder in {0}", parent)
                            },
                            value: if parent.is_empty() {
                                t!("New folder").to_string()
                            } else {
                                format!("{parent}/{}", t!("New folder"))
                            },
                            kind: NameKind::NewFolder,
                        });
                    }
                }
            });
        if close_transfers {
            self.show_transfers = false;
        }
        if close_about {
            self.show_about = false;
        }

        if !self.read_only && self.security.is_none() && self.store.needs_encryption_prompt() {
            self.security = super::security::SecurityDialog::initial(&self.store);
        }
        if let Some(dialog) = &mut self.security {
            let was_locked = self.store.sessions_locked();
            if dialog.show(ctx, &mut self.store) {
                self.security = None;
                self.sync_history_cipher();
                if was_locked && !self.store.sessions_locked() {
                    self.editor = None;
                    self.editor_origin = None;
                }
                if !self.store.sessions_locked() {
                    if let Some(startup) = self.deferred_startup.take() {
                        self.startup(&startup);
                    }
                }
            }
        }
        if self.security.is_none() {
            if let Some(error) = &self.storage_error {
                let mut dismiss = false;
                egui::Modal::new(egui::Id::new("storage-error")).show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.label(error);
                    if ui.button(tl!("OK")).clicked() {
                        dismiss = true;
                    }
                });
                if dismiss {
                    self.storage_error = None;
                }
            }
        }

        // A vault change owns the session file until it finishes. Submitting
        // a snapshot produced for the old protection level could land after
        // the encrypted replacement and roll it back to plaintext, so both
        // the settings writer and the history timer wait it out.
        let vault_busy = self
            .security
            .as_ref()
            .is_some_and(|dialog| dialog.blocks_persistence());

        // A short quiet period, not every frame: a dragged slider sets `dirty`
        // for as long as the drag lasts, and each write is two fsync'd files.
        const SETTINGS_QUIET: std::time::Duration = std::time::Duration::from_millis(500);
        let now = std::time::Instant::now();
        let due = self
            .settings_saved
            .is_none_or(|at| now.duration_since(at) >= SETTINGS_QUIET);
        if vault_busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        } else if self.dirty && due {
            match self.store.save_async() {
                Ok(()) => self.dirty = false,
                Err(err) => {
                    // Leave dirty set so the quiet timer retries instead of
                    // silently declaring the settings saved.
                    log::warn!("saving settings: {err}");
                    self.storage_error = Some(format!(
                        "{}: {err}",
                        t!("Could not save settings or sessions")
                    ));
                }
            }
            self.settings_saved = Some(now);
        } else if self.dirty {
            // Something is waiting to be written; come back for it when the
            // quiet period is over rather than on the next unrelated frame.
            ctx.request_repaint_after(SETTINGS_QUIET);
        }
    }

    /// Put one command from the history window on the current command line.
    ///
    /// Written the way typing it would: backspaces to clear whatever is there,
    /// then the text. Enter is left to the user, so a command picked from the
    /// list can still be edited before it runs.
    fn insert_history_line(&mut self, line: &str) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let pane = tab.pane_mut();
        let typed = pane.view.line.chars().count();
        let mut bytes = vec![0x7f; typed];
        bytes.extend_from_slice(line.as_bytes());
        pane.view.line.clear();
        pane.view.line.push_str(line);
        pane.view.suggesting = false;
        pane.view.pick = 0;
        pane.emu.lock().unwrap().scroll_to_bottom();
        if let Some(backend) = pane.backend.lock().unwrap().as_ref() {
            backend.send(bytes);
        }
    }

    /// Adopt the vault key after an unlock or an encryption change.
    ///
    /// Locked history is decrypted and merged here, not on the UI's startup
    /// path: the key only exists after the user authenticates.
    fn sync_history_cipher(&mut self) {
        let key = self.store.history_key();
        let dir = self.store.directory().to_path_buf();
        self.history.lock().unwrap().sync_key(&dir, key);
    }

    /// Write the command history when the last write is old enough.
    ///
    /// Cheaper to lose than the layout - the shell on the far end keeps its own
    /// history - so this is written every ten seconds rather than on every
    /// command, and a failed write is a warning rather than a dialog.
    fn autosave_history(&mut self) {
        if self.read_only {
            return;
        }
        const INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
        let now = std::time::Instant::now();
        if let Some(last) = self.history_saved {
            if now.duration_since(last) < INTERVAL {
                return;
            }
        }
        // The vault may have been unlocked, locked, or re-keyed since the
        // last tick. `sync_key` is a no-op unless the state changed.
        self.sync_history_cipher();
        let history = self.history.lock().unwrap();
        // Nothing typed since the last write: skip it. The save goes through
        // `sync_all`, which is a real disk flush, and running one every ten
        // seconds for an untouched file is the only unconditional periodic
        // syscall an idle window had left.
        if self.history_written == Some(history.revision()) {
            drop(history);
            self.history_saved = Some(now);
            return;
        }
        let revision = history.revision();
        let result = history.save_async_to(self.store.directory());
        drop(history);
        match result {
            Ok(()) => self.history_written = Some(revision),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                // Locked or unavailable history: remember the attempt so the
                // ten-second timer does not log the same refusal for ever.
                // Unlocking bumps the revision and starts a new write.
                self.history_written = Some(revision);
                log::debug!("history is not writable yet: {err}");
            }
            Err(err) => {
                // Leave the revision dirty so a transient write failure is
                // retried on the next tick instead of being considered saved.
                log::warn!("saving the command history: {err}");
            }
        }
        self.history_saved = Some(now);
    }

    /// Save the window layout when it has changed and the last save is old
    /// enough, so a crash or a kill still leaves something to restore.
    ///
    /// The delay is what makes this affordable: the layout is a small file, but
    /// writing it on every frame would be a write per keystroke on a busy
    /// session. Five seconds bounds what a hard kill can lose to the last few
    /// seconds of arrangement, which is far less than "everything".
    fn autosave_layout(&mut self, ctx: &Context) {
        if self.read_only {
            return;
        }
        const INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
        if !self.store.config.restore_tabs {
            return;
        }
        // An empty window is never written. A launch that has not restored its
        // tabs yet looks exactly like a user who closed every tab, and writing
        // "no tabs" over the layout the user wants back loses it for good. The
        // cost of the other mistake - a last tab closed just before a crash
        // comes back once - is far smaller than losing the whole layout.
        //
        // This is checked every call, not only on the first frame: the restore
        // can be delayed behind an unlock prompt, and five seconds later the
        // first-frame-only guard would have let the empty write through.
        if self.tabs.is_empty() && !self.layout_clear_pending {
            self.layout_saved = Some(std::time::Instant::now());
            return;
        }
        let now = std::time::Instant::now();
        if let Some(last) = self.layout_saved {
            let wait = INTERVAL.saturating_sub(now.duration_since(last));
            if !wait.is_zero() {
                // Wake up when the save is due; otherwise this would only run
                // when something else happened to repaint.
                ctx.request_repaint_after(wait);
                return;
            }
        }
        // The layout is rebuilt only when it could have moved. Building it
        // clones every session - passwords cleared, but still every field - so
        // doing that every five seconds on a window nobody has touched was the
        // largest recurring allocation in an idle app.
        let signature = self.layout_now();
        if signature == self.layout_signature
            && self.layout_saved.is_some()
            && !self.layout_clear_pending
        {
            self.layout_saved = Some(now);
            return;
        }
        let state = self.window_state();
        // An empty layout is never worth writing.
        //
        // `window_state` drops JumpServer tabs, so a window whose only tab is
        // one of those produces an empty list while `self.tabs` is not - and
        // the guard above, which tests `self.tabs`, let it through. Five
        // seconds later the user's whole saved layout was replaced by nothing.
        if state.tabs.is_empty() && !self.layout_clear_pending {
            self.layout_saved = Some(now);
            return;
        }
        match state.save_to_async(self.store.directory()) {
            Ok(()) => {
                self.layout_signature = signature;
                self.layout_saved = Some(now);
                self.layout_clear_pending = false;
            }
            Err(err) => {
                self.layout_saved = Some(now);
                log::warn!("saving the window layout: {err}");
            }
        }
    }

    /// What the layout looked like the last time it was written, so an idle
    /// window does not rewrite the file.
    fn layout_now(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.active.hash(&mut hasher);
        self.tabs.len().hash(&mut hasher);
        for tab in &self.tabs {
            tab.session.name.hash(&mut hasher);
            tab.session.host.hash(&mut hasher);
            tab.session.username.hash(&mut hasher);
            tab.panes.len().hash(&mut hasher);
            tab.focused.hash(&mut hasher);
            tab.title_override.hash(&mut hasher);
            tab.wants_browser.hash(&mut hasher);
            // Saved by `window_state`, so they belong in the change check:
            // without them a sidebar toggle or a re-split sat unsaved until
            // the next exit, and a crash lost it for the whole session.
            tab.show_sidebar.hash(&mut hasher);
            for pane in 0..tab.panes.len() {
                split_is_stacked(&tab.splits, pane).hash(&mut hasher);
                // The daemon id is how a restart finds a surviving local
                // shell, so a change to it has to reach disk promptly.
                tab.panes[pane].daemon_id.hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    fn workspace_runner_ui(&mut self, ctx: &Context) {
        let Some(runner) = &self.workspace_runner else {
            return;
        };
        let data = runner.data.clone();
        let mut close = false;
        egui::Modal::new(egui::Id::new("workspace-runner")).show(ctx, |ui| {
            ui.set_width(620.0);
            ui.heading(t!("Run on client"));
            let mut start = None;
            {
                let mut state = data.lock().unwrap();
                ui.label(t!("Command"));
                ui.add_enabled(
                    !state.running,
                    egui::TextEdit::singleline(&mut state.command).hint_text("python src/main.py"),
                );
                ui.label(t!("Working directory (relative to shared folder)"));
                ui.add_enabled(
                    !state.running,
                    egui::TextEdit::singleline(&mut state.cwd).hint_text("."),
                );
                ui.horizontal(|ui| {
                    ui.label(t!("Timeout (seconds)"));
                    ui.add_enabled(
                        !state.running,
                        egui::DragValue::new(&mut state.timeout_secs).range(1..=3600),
                    );
                    if ui
                        .add_enabled(
                            !state.running && !state.command.trim().is_empty(),
                            egui::Button::new(t!("Run")),
                        )
                        .clicked()
                    {
                        state.error = None;
                        state.stdout.clear();
                        state.stderr.clear();
                        state.status = t!("starting...").to_string();
                        state.running = true;
                        start =
                            Some((state.command.clone(), state.cwd.clone(), state.timeout_secs));
                    }
                    if ui.button(tl!("Close")).clicked() && !state.running {
                        close = true;
                    }
                });
                if let Some(error) = &state.error {
                    ui.colored_label(Color32::YELLOW, error);
                }
                if !state.status.is_empty() {
                    ui.label(format!(
                        "{} {}",
                        state.status,
                        state
                            .exit_code
                            .map(|code| format!("(exit {code})"))
                            .unwrap_or_default()
                    ));
                }
                ui.columns(2, |columns| {
                    columns[0].label(t!("Output"));
                    columns[0].add(
                        egui::TextEdit::multiline(&mut state.stdout)
                            .desired_rows(12)
                            .interactive(false),
                    );
                    columns[1].label(t!("Errors"));
                    columns[1].add(
                        egui::TextEdit::multiline(&mut state.stderr)
                            .desired_rows(12)
                            .interactive(false),
                    );
                });
            }
            if let Some((command, cwd, timeout)) = start {
                let conn = runner.conn.clone();
                let repaint = ctx.clone();
                let state = data.clone();
                tokio::spawn(async move {
                    let result = conn.run_workspace(&command, &cwd, timeout).await;
                    match result {
                        Ok(id) => {
                            state.lock().unwrap().job_id = Some(id);
                            loop {
                                match conn.workspace_job(id).await {
                                    Ok(value) => {
                                        let done = value
                                            .get("status")
                                            .and_then(Value::as_str)
                                            .unwrap_or("failed")
                                            != "running";
                                        let mut current = state.lock().unwrap();
                                        current.status = value
                                            .get("status")
                                            .and_then(Value::as_str)
                                            .unwrap_or("failed")
                                            .into();
                                        current.stdout = value
                                            .get("stdout")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .into();
                                        current.stderr = value
                                            .get("stderr")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .into();
                                        current.exit_code = value
                                            .get("exit_code")
                                            .and_then(Value::as_i64)
                                            .map(|v| v as i32);
                                        if done {
                                            current.running = false;
                                            break;
                                        }
                                    }
                                    Err(error) => {
                                        state.lock().unwrap().error = Some(format!("{error:#}"));
                                        state.lock().unwrap().running = false;
                                        break;
                                    }
                                }
                                repaint.request_repaint();
                                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                            }
                        }
                        Err(error) => {
                            state.lock().unwrap().error = Some(format!("{error:#}"));
                            state.lock().unwrap().running = false;
                        }
                    }
                    repaint.request_repaint();
                });
            }
        });
        if close {
            self.workspace_runner = None;
        }
    }
    fn session_editor(&mut self, ui: &mut Ui) {
        let outcome = {
            let Some(editor) = &mut self.editor else {
                return;
            };
            editor.show(ui)
        };
        match outcome {
            dialogs::EditorOutcome::Keep => {}
            dialogs::EditorOutcome::Save(session) => {
                self.editor = None;
                self.apply_editor_save(session);
            }
            dialogs::EditorOutcome::Cancel => {
                self.editor = None;
                // Left behind, the origin made the *next* save - of a different
                // session - look up this one and overwrite it.
                self.editor_origin = None;
            }
        }
    }

    /// Apply a finished edit. Split out so the identity rule is testable
    /// without driving a whole dialog.
    fn apply_editor_save(&mut self, session: Session) {
        if !self.store.sessions_writable() {
            self.storage_error = Some(
                t!("Session is temporary because sessions.toml is locked or unreadable").into(),
            );
        }
        match self.editor_origin.take() {
            Some(origin) => {
                // Identity, never the index it had when the editor opened:
                // deleting an entry above it shifts every later index, and
                // writing by position overwrote a different bookmark.
                let slot = self
                    .store
                    .sessions
                    .iter()
                    .position(|s| Store::is_same_session(s, &origin));
                match slot {
                    Some(index) => {
                        self.store.sessions[index] = session;
                        self.dirty = true;
                    }
                    // The bookmark was deleted while the editor was open. Do
                    // not silently drop the edit, and do not write it over
                    // whatever now occupies that slot.
                    None => self.editor_deleted = Some(session),
                }
            }
            None => {
                // A new bookmark, never saved before.
                self.store.sessions.push(session);
                self.dirty = true;
            }
        }
    }

    /// What to do with an edit whose bookmark vanished while it was open.
    fn editor_deleted_ui(&mut self, ui: &mut Ui) {
        let Some(session) = self.editor_deleted.clone() else {
            return;
        };
        let mut name = session.name.clone();
        let mut save = false;
        let mut discard = false;
        egui::Modal::new(egui::Id::new("editor-deleted")).show(ui.ctx(), |ui| {
            ui.set_width(430.0);
            ui.heading(t!("This bookmark was deleted"));
            ui.label(t!(
                "The session was removed from the list while its editor was open. Save the edit as a new bookmark, or discard it."
            ));
            ui.horizontal(|ui| {
                ui.label(t!("Name"));
                ui.add(egui::TextEdit::singleline(&mut name));
            });
            ui.horizontal(|ui| {
                if ui.button(t!("Save as new bookmark")).clicked() {
                    save = true;
                }
                if ui.button(t!("Discard")).clicked() {
                    discard = true;
                }
            });
        });
        if save {
            let mut session = session;
            session.id = crate::config::new_session_id();
            session.name = name.trim().to_string();
            if session.name.is_empty() {
                session.name = t!("Recovered bookmark").to_string();
            }
            self.store.sessions.push(session);
            self.editor_deleted = None;
            self.dirty = true;
        } else if discard {
            self.editor_deleted = None;
        }
    }

    fn name_prompt_ui(&mut self, ui: &mut Ui) {
        let Some(prompt) = &mut self.name_prompt else {
            return;
        };
        let title = prompt.title.clone();
        let mut ok = false;
        let mut cancel = false;
        let mut open = true;
        egui::Window::new(title)
            .id(egui::Id::new("name-prompt"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_pos(crate::ui::center_pos(ui.ctx()))
            .title_frame(theme::title_frame(ui))
            .show(ui.ctx(), |ui| {
                ui.set_width(320.0);
                ui.horizontal(|ui| {
                    ui.label(t!("Name:"));
                    let field =
                        ui.add_sized([230.0, 0.0], egui::TextEdit::singleline(&mut prompt.value));
                    if !field.has_focus() {
                        field.request_focus();
                    }
                    // Scoped to this field: `ui.input` is the whole frame's
                    // event list, so a bare read also fired for an Enter meant
                    // for a dialog drawn over this one.
                    if field.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        ok = true;
                    }
                });
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::primary(ui, t!("OK")).clicked() {
                        ok = true;
                    }
                    if ui.button(tl!("Cancel")).clicked() {
                        cancel = true;
                    }
                });
            });

        if cancel || !open {
            self.name_prompt = None;
            return;
        }
        if !ok {
            return;
        }

        let Some(done) = self.name_prompt.take() else {
            return;
        };
        let value = done.value.trim().to_string();
        match done.kind {
            NameKind::NewFolder => {
                // A folder on its own. It used to chain straight into a new
                // bookmark, which made an empty folder impossible to create -
                // and an empty folder is exactly what a user needs in order to
                // drag existing bookmarks into it.
                if !value.is_empty() {
                    self.store.ensure_folder(&value);
                    self.sidebar.expand(&value);
                    self.dirty = true;
                }
            }
            NameKind::RenameFolder(old) => {
                if !value.is_empty() && value != old {
                    self.store.rename_folder(&old, &value);
                    // The tree's expanded set is keyed by path, so a renamed
                    // folder was left collapsed: the branch the user just
                    // renamed closed itself.
                    self.sidebar.rename_path(&old, &value);
                    self.dirty = true;
                }
            }
            NameKind::RenameTab(index) => {
                if let Some(tab) = self.tabs.get_mut(index) {
                    // An empty name hands the tab back to its session's name.
                    tab.title_override = (!value.is_empty()).then_some(value);
                }
            }
        }
    }
    /// The credential / host-key question the engine is waiting on.
    fn pending_ui(&mut self, ui: &mut Ui) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        let answer = match &pending.request.challenge {
            Challenge::HostKey(info) => {
                let info = info.clone();
                dialogs::host_key_dialog(ui, &info).map(Reply::TrustKey)
            }
            other => {
                let other = other.clone();
                dialogs::challenge_dialog(ui, &other, &mut pending.buffer)
            }
        };
        if let Some(reply) = answer {
            let pending = self.pending.take().expect("pending just checked");
            // A password typed at the prompt is remembered, but not yet.
            //
            // Writing it here - on submit - meant a typo went into the file,
            // because SSH re-prompts on failure and each attempt wrote again:
            // the last attempt won, even when it was the wrong one. It is held
            // and stored only once the connection is actually up.
            // Which secret, if any, is worth remembering from this answer.
            let secret = match (&reply, &pending.request.challenge) {
                (
                    Reply::Secret(secret),
                    Challenge::Password {
                        host,
                        port,
                        username,
                        ..
                    },
                ) => Some((host.clone(), *port, username.clone(), secret.clone())),
                // A server that offers only keyboard-interactive - the PAM
                // default on Ubuntu and Kylin - asks for the password as a
                // single no-echo prompt. It never produces a `Password`
                // challenge, so the write-back below never ran and those
                // servers were asked every launch while password-only servers
                // were not. Recognised by the same shape the auto-answer path
                // uses.
                (
                    Reply::Responses(answers),
                    Challenge::KeyboardInteractive {
                        host,
                        port,
                        username,
                        prompts,
                        ..
                    },
                ) if answers.len() == 1
                    && !answers[0].is_empty()
                    // The same check the auto-answer path uses, so the two
                    // cannot disagree about what counts as a password. "No
                    // echo" alone would also catch a one-time code or a
                    // "type YES to confirm", and storing one of those as the
                    // password would replay it at the next connection.
                    && crate::ssh::client::is_plain_password_prompt(prompts) =>
                {
                    Some((host.clone(), *port, username.clone(), answers[0].clone()))
                }
                _ => None,
            };
            if let Some((host, port, username, secret)) = secret {
                if !secret.is_empty() {
                    // The identity comes from the tab that asked, so a
                    // password is bound to that bookmark - the same host on two
                    // ports, or a key and a password on one, are different ways
                    // in and must not share a secret.
                    if let Some(tab) = self.tabs.iter().find(|tab| {
                        tab.session.host == host
                            && tab.session.port == port
                            && tab.session.username == username
                    }) {
                        let uid = tab.panes[0].uid;
                        let session = tab.session.clone();
                        self.hold_password(uid, session, secret);
                    }
                }
            }
            let _ = pending.request.reply.send(reply);
        }
    }

    /// Hold a typed secret until its transport is up, first answer winning.
    ///
    /// A PAM exchange can ask twice as two separate single-prompt rounds -
    /// "Password:" and then "One-time password:" - and the second used to
    /// overwrite the first. On success the expired code went into
    /// `sessions.toml` in place of the real password, which is worse than
    /// remembering nothing: the next connection replays the code and the
    /// working secret is gone. The first answer for a given view is the one
    /// that gets written.
    fn hold_password(&mut self, uid: u64, session: Session, secret: String) {
        if self
            .pending_password
            .as_ref()
            .is_none_or(|(held, _, _)| *held != uid)
        {
            self.pending_password = Some((uid, session, secret));
        }
    }

    /// Store a password against the bookmark it belongs to.
    ///
    /// Matched on host, port and user, the same triple `Store::saved_password`
    /// reads back, so what is written here is what the next connect finds. The
    /// password is only kept when the user has saving switched on; a user who
    /// turned it off does not want it written just because the server asked.
    fn remember_password(&mut self, wanted: &Session, secret: &str) {
        if !self.store.config.store_passwords || self.store.sessions_locked() {
            return;
        }
        // The record is found with the same function `saved_password` reads
        // with, so what is written here is what the next connect finds.
        let Some(slot) = self.store.password_slot(wanted) else {
            return;
        };
        let Some(saved) = self.store.sessions.get_mut(slot) else {
            return;
        };
        // The bookmark said no. Unticking "Keep it in the session list" is a
        // decision about this machine, and writing the password back anyway -
        // because the server asked - is not the program's call.
        if !saved.save_password {
            return;
        }
        if saved.password.as_str() == secret {
            return;
        }
        saved.password = zeroize::Zeroizing::new(secret.to_string());
        self.dirty = true;
    }

    /// Ask before a restart takes the tab's other views down with it.
    fn confirm_restart_ui(&mut self, ui: &mut Ui) {
        let Some(index) = self.confirm_restart_tab else {
            return;
        };
        let mut decision: Option<bool> = None;
        let mut open = true;
        let window = egui::Window::new(tl!("Restart this tab?"))
            .id(egui::Id::new("confirm-restart"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_pos(crate::ui::center_pos(ui.ctx()))
            .title_frame(theme::title_frame(ui))
            .show(ui.ctx(), |ui| {
                ui.set_width(340.0);
                ui.label(
                    egui::RichText::new(t!(
                        "The other views in this tab are still running. Restarting reconnects them too, and clears their screens."
                    ))
                    .size(11.5),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::primary(ui, t!("Restart")).clicked() {
                        decision = Some(true);
                    }
                    if ui.button(tl!("Cancel")).clicked() {
                        decision = Some(false);
                    }
                });
            });
        if decision.is_none()
            && window
                .as_ref()
                .is_some_and(|r| theme::escape_closes(ui, r.response.layer_id))
        {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                self.confirm_restart_tab = None;
                self.restart_tab(index);
            }
            Some(false) => self.confirm_restart_tab = None,
            None if !open => self.confirm_restart_tab = None,
            None => {}
        }
    }

    /// Ask before a folder takes its bookmarks with it.
    fn confirm_folder_delete_ui(&mut self, ui: &mut Ui) {
        let Some((folder, count)) = self.confirm_folder_delete.clone() else {
            return;
        };
        let mut decision: Option<bool> = None;
        let mut open = true;
        let window = egui::Window::new(tl!("Delete this folder?"))
            .id(egui::Id::new("confirm-folder-delete"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_pos(crate::ui::center_pos(ui.ctx()))
            .title_frame(theme::title_frame(ui))
            .show(ui.ctx(), |ui| {
                ui.set_width(340.0);
                ui.label(
                    egui::RichText::new(t!("{0} bookmarks are in {1}.", count, folder))
                        .size(12.5)
                        .strong(),
                );
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(t!("They are deleted with it, and there is no undo."))
                        .size(11.5)
                        .color(theme::tones(ui).2),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::danger(ui, t!("Delete")).clicked() {
                        decision = Some(true);
                    }
                    if ui.button(tl!("Keep")).clicked() {
                        decision = Some(false);
                    }
                });
            });
        // Escape closes the prompt only when it is on top, like every other
        // window: a bare read closed it from a keystroke meant for the terminal.
        if decision.is_none()
            && window
                .as_ref()
                .is_some_and(|r| theme::escape_closes(ui, r.response.layer_id))
        {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                self.store.delete_folder(&folder);
                self.dirty = true;
                self.confirm_folder_delete = None;
            }
            Some(false) => self.confirm_folder_delete = None,
            None if !open => self.confirm_folder_delete = None,
            None => {}
        }
    }

    fn confirm_close_ui(&mut self, ui: &mut Ui) {
        let Some(index) = self.confirm_close else {
            return;
        };
        let mut decision: Option<bool> = None;
        let mut open = true;
        egui::Window::new(tl!("Close this session?"))
            .id(egui::Id::new("confirm-close"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_pos(crate::ui::center_pos(ui.ctx()))
            .title_frame(theme::title_frame(ui))
            .show(ui.ctx(), |ui| {
                ui.set_width(300.0);
                ui.label(t!("The connection is still open. Close the tab anyway?"));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::danger(ui, t!("Close")).clicked() {
                        decision = Some(true);
                    }
                    if ui.button(tl!("Keep")).clicked() {
                        decision = Some(false);
                    }
                });
            });
        if let Some(yes) = decision {
            self.confirm_close = None;
            if yes {
                self.close_tab(index);
            }
        } else if !open {
            self.confirm_close = None;
        }
    }

    fn apply_terminal_menu_action(
        &mut self,
        ctx: &Context,
        index: usize,
        pane: usize,
        action: TerminalMenuAction,
    ) {
        match action {
            TerminalMenuAction::Copy => self.copy_selection_of(index, ctx),
            TerminalMenuAction::Paste => self.paste_into(index),
            TerminalMenuAction::SelectAll => {
                if let Some(view) = self
                    .tabs
                    .get_mut(index)
                    .and_then(|tab| tab.panes.get_mut(pane))
                {
                    let (rows, cols) = view.emu.lock().unwrap().size();
                    view.view.selection = Some(term_widget::Selection {
                        start: (0, 0),
                        end: (rows.saturating_sub(1), cols.saturating_sub(1)),
                    });
                }
            }
            TerminalMenuAction::ScrollToBottom => {
                if let Some(view) = self.tabs[index].panes.get(pane) {
                    view.emu.lock().unwrap().scroll_to_bottom();
                }
            }
            TerminalMenuAction::Find => {
                self.active = index;
                self.toggle_find();
            }
            TerminalMenuAction::ToggleBrowser => self.toggle_browser_for(index),
            TerminalMenuAction::CloseTab => self.close_tab(index),
            TerminalMenuAction::CloseView => self.close_view(index, pane, false),
            TerminalMenuAction::CloseOtherViews => self.close_other_views(index, pane),
            TerminalMenuAction::CloseViewsAfter => self.close_views_after(index, pane),
            TerminalMenuAction::SplitRight => self.split_tab(index, false),
            TerminalMenuAction::SplitDown => self.split_tab(index, true),
            TerminalMenuAction::ToggleBroadcast => {
                if let Some(tab) = self.tabs.get_mut(index) {
                    tab.broadcast = !tab.broadcast;
                }
            }
            TerminalMenuAction::Reconnect => self.restart_tab(index),
            TerminalMenuAction::CopyConnection => {
                if let Some(tab) = self.tabs.get(index) {
                    if let Some(text) = connection_string(&tab.session) {
                        ctx.copy_text(text);
                    }
                }
            }
        }
    }
}

/// The `ssh` command line that opens the tab's session from a shell.
///
/// Only the parts a shell needs to reproduce the connection belong here: the
/// password and the key file stay in the application, which is where the user
/// put them. Every value is quoted, because a host or user name can arrive from
/// `--host` on the command line and a copied line is one paste away from
/// running whatever it contains.
fn connection_string(session: &Session) -> Option<String> {
    if !session.protocol.is_remote() {
        return None;
    }
    let host = session.host.trim();
    if host.is_empty() {
        return None;
    }
    let mut line = String::from("ssh ");
    if session.port != 22 {
        line.push_str(&format!("-p {} ", session.port));
    }
    if !session.private_key.trim().is_empty() {
        line.push_str(&format!("-i {} ", shell_quote(session.private_key.trim())));
    }
    let user = session.username.trim();
    let target = if user.is_empty() {
        shell_quote(host)
    } else {
        shell_quote(&format!("{user}@{host}"))
    };
    line.push_str(&target);
    Some(line)
}

/// Quote one argument for a POSIX shell only when it needs it.
fn shell_quote(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "_-./:@%+=".contains(ch));
    if plain {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalMenuAction {
    Copy,
    Paste,
    SelectAll,
    Find,
    ScrollToBottom,
    ToggleBrowser,
    CopyConnection,
    Reconnect,
    SplitRight,
    SplitDown,
    ToggleBroadcast,
    CloseView,
    CloseOtherViews,
    CloseViewsAfter,
    CloseTab,
}

fn terminal_context_menu(response: &egui::Response, split: bool) -> Option<TerminalMenuAction> {
    let mut action = None;
    response.context_menu(|ui| {
        for (index, group) in [
            vec![
                (t!("Copy\tCtrl+Shift+C"), TerminalMenuAction::Copy),
                (t!("Paste\tCtrl+Shift+V"), TerminalMenuAction::Paste),
            ],
            vec![
                (t!("Select all"), TerminalMenuAction::SelectAll),
                (
                    t!("Find in terminal\tCtrl+Shift+G"),
                    TerminalMenuAction::Find,
                ),
                (t!("Scroll to bottom"), TerminalMenuAction::ScrollToBottom),
            ],
            vec![
                (
                    t!("Toggle SFTP browser\tCtrl+Shift+B"),
                    TerminalMenuAction::ToggleBrowser,
                ),
                (t!("Reconnect\tCtrl+Shift+R"), TerminalMenuAction::Reconnect),
                (
                    t!("Copy SSH connection"),
                    TerminalMenuAction::CopyConnection,
                ),
            ],
            vec![
                (
                    t!("Split right\tCtrl+Shift+D"),
                    TerminalMenuAction::SplitRight,
                ),
                (
                    t!("Split down\tCtrl+Shift+E"),
                    TerminalMenuAction::SplitDown,
                ),
                (
                    t!("Broadcast input\tCtrl+Shift+I"),
                    TerminalMenuAction::ToggleBroadcast,
                ),
            ],
            vec![
                (
                    t!("Close view\tCtrl+Shift+X"),
                    TerminalMenuAction::CloseView,
                ),
                (t!("Close other views"), TerminalMenuAction::CloseOtherViews),
                (
                    t!("Close views to the right"),
                    TerminalMenuAction::CloseViewsAfter,
                ),
            ],
            vec![(t!("Close tab\tCtrl+Shift+W"), TerminalMenuAction::CloseTab)],
        ]
        .into_iter()
        .enumerate()
        {
            if index > 0 {
                ui.separator();
            }
            for (label, item) in group {
                // A tab with one view has nothing to close separately.
                if !split && matches!(item, TerminalMenuAction::CloseView) {
                    continue;
                }
                if ui.button(label).clicked() {
                    action = Some(item);
                    ui.close();
                }
            }
        }
    });
    action
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_tab_drop_reorders_at_the_pointer() {
        use super::*;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        for host in ["a.example", "b.example", "c.example"] {
            let mut session = app.store.config.new_session(Protocol::Ssh);
            session.host = host.to_string();
            app.new_tab(session);
        }
        app.active = 1;
        app.confirm_close = Some(1);
        app.confirm_restart_tab = Some(2);
        app.name_prompt = Some(NamePrompt {
            title: "Rename tab".to_string(),
            value: "x".to_string(),
            kind: NameKind::RenameTab(2),
        });
        app.tab_drag = Some(TabDrag {
            from: 0,
            strip: TabStrip::Top,
        });
        assert_eq!(app.tabs.len(), 3);
        let rects = [
            (
                0,
                Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(100.0, 30.0)),
            ),
            (
                1,
                Rect::from_min_max(Pos2::new(103.0, 0.0), Pos2::new(203.0, 30.0)),
            ),
            (
                2,
                Rect::from_min_max(Pos2::new(206.0, 0.0), Pos2::new(306.0, 30.0)),
            ),
        ];
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(400.0, 300.0))),
            events: vec![
                egui::Event::PointerMoved(Pos2::new(295.0, 15.0)),
                egui::Event::PointerButton {
                    pos: Pos2::new(295.0, 15.0),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            // A strip that did not start the drag must leave it alone: the
            // auto-collapsed side bar draws two strips in one frame.
            app.finish_tab_drag(ui, &rects, true, TabStrip::Side, false);
            assert!(
                app.tab_drag.is_some(),
                "a non-owning strip finished the drag"
            );
            app.finish_tab_drag(ui, &rects, true, TabStrip::Top, false);
        });
        output.textures_delta.clear();

        let hosts: Vec<&str> = app
            .tabs
            .iter()
            .map(|tab| tab.session.host.as_str())
            .collect();
        assert_eq!(hosts, ["b.example", "c.example", "a.example"]);
        assert_eq!(app.active, 0, "the active tab kept its identity");
        assert_eq!(app.confirm_close, Some(0), "the close dialog followed its tab");
        assert_eq!(
            app.confirm_restart_tab,
            Some(1),
            "the restart dialog followed its tab"
        );
        assert!(
            matches!(
                app.name_prompt.as_ref().map(|prompt| &prompt.kind),
                Some(NameKind::RenameTab(1))
            ),
            "the rename prompt followed its tab"
        );
        assert!(app.tab_drag.is_none(), "the finished drag was not cleared");
    }

    #[test]
    fn a_tab_drop_outside_the_strip_does_not_reorder() {
        use super::*;
        let rects = [(
            0,
            Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(100.0, 30.0)),
        )];
        assert_eq!(
            tab_insertion_index(&rects, Pos2::new(50.0, 200.0), true),
            None
        );
        assert_eq!(
            tab_insertion_index(&rects, Pos2::new(500.0, 15.0), true),
            Some(1)
        );
        assert_eq!(
            tab_insertion_index(&rects, Pos2::new(500.0, 200.0), false),
            None
        );
        let rows = [
            (
                0,
                Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(100.0, 28.0)),
            ),
            (
                1,
                Rect::from_min_max(Pos2::new(0.0, 31.0), Pos2::new(100.0, 59.0)),
            ),
        ];
        assert_eq!(
            tab_insertion_index(&rows, Pos2::new(50.0, 10.0), false),
            Some(0)
        );
        assert_eq!(
            tab_insertion_index(&rows, Pos2::new(50.0, 40.0), false),
            Some(1)
        );
        assert_eq!(
            tab_insertion_index(&rows, Pos2::new(50.0, 70.0), false),
            Some(2)
        );
    }

    /// A connection that times out while its dialog is open must not leave the
    /// dialog (and every later prompt behind it) on screen for ever.
    #[test]
    fn a_prompt_cancelled_by_the_engine_is_dropped() {
        use super::*;
        let (mut app, _dir) = test_app();
        let (reply, rx) = tokio::sync::oneshot::channel();
        drop(rx);
        app.pending = Some(Pending {
            request: Request {
                challenge: Challenge::Password {
                    host: "example.com".into(),
                    username: "user".into(),
                    port: 22,
                    incorrect: false,
                },
                reply,
                displayed: None,
            },
            buffer: ChallengeBuffer::default(),
        });
        app.poll_prompts();
        assert!(app.pending.is_none(), "a cancelled prompt stayed on screen");
    }

    #[cfg(windows)]
    #[test]
    fn jumpserver_handoff_adds_selected_tabs_and_restores_existing_window() {
        use super::*;
        use crate::instance::{Instance, Launch};
        use crate::startup::Args;
        use clap::Parser;

        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let name = format!(r"\\.\pipe\myterm-ui-test-{}", std::process::id());
        let Launch::Window(instance) =
            Instance::start_at(&name, &Args::try_parse_from(["myterm"]).unwrap()).unwrap()
        else {
            panic!("expected a window")
        };
        app = app.with_instance(instance);
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        let original = app.tabs[0].emu.clone();
        // This reserved local port is not accepting connections; the test
        // exercises tab creation without contacting an external SSH server.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = format!("--port={}", listener.local_addr().unwrap().port());
        for sftp in [false, true] {
            let mut argv = vec![
                "myterm",
                "--jumpserver",
                "--host=127.0.0.1",
                &port,
                "--username=JMS-test",
                "--password=temporary",
            ];
            if sftp {
                argv.push("--sftp");
            }
            let args = Args::try_parse_from(argv).unwrap();
            assert!(matches!(
                Instance::start_at(&name, &args).unwrap(),
                Launch::Forwarded
            ));
        }
        let mut output = ctx.run_ui(Default::default(), |_| app.poll_launches(&ctx));
        output.textures_delta.clear();
        assert_eq!(app.tabs.len(), 3);
        assert_eq!(app.active, 2);
        assert!(Arc::ptr_eq(&original, &app.tabs[0].emu));
        assert!(matches!(app.tabs[1].kind, TabKind::Terminal));
        assert!(matches!(app.tabs[2].kind, TabKind::Sftp));
        assert!(app.tabs[2].browser.is_some());
        for tab in &app.tabs[1..] {
            assert!(tab.session.jumpserver);
            assert_eq!(tab.session.password.as_str(), "temporary");
            assert!(!tab.session.use_agent);
            assert!(!tab.session.auto_tunnels);
        }
        assert!(app.store.sessions.is_empty());
        let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
        assert!(commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::Minimized(false))));
        assert!(commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::Focus)));
        drop(listener);
    }

    /// A session name becomes a file name without a slash in it, and a name
    /// that is all punctuation still leaves something to write to.
    #[test]
    fn a_session_name_becomes_a_usable_file_name() {
        assert_eq!(sanitize_for_filename("prod-01"), "prod-01");
        assert_eq!(sanitize_for_filename("a/b:c"), "a-b-c");
        assert_eq!(sanitize_for_filename("生产环境"), "生产环境");
        assert_eq!(sanitize_for_filename("///"), "session");
        assert_eq!(sanitize_for_filename(""), "session");
        // Long names are cut so the timestamp still shows in the listing.
        let long = sanitize_for_filename(&"x".repeat(200));
        assert!(long.chars().count() <= 60);
    }

    /// The exported file is named after the clock, and the day-to-date
    /// conversion is checked against days whose date is not in doubt.
    #[test]
    fn the_export_name_carries_a_readable_time() {
        let name = timestamp_for_filename();
        assert_eq!(name.len(), 15, "YYYYMMDD-HHMMSS: {name}");
        assert_eq!(name.chars().nth(8), Some('-'));

        // Days whose dates are stated in the standard, not worked out here.
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(1), (1970, 1, 2));
        assert_eq!(civil_from_days(365), (1971, 1, 1));
        // 2000-03-01 is 11017 days after the epoch, the day after a leap day
        // in a century year that was a leap year.
        assert_eq!(civil_from_days(11_017), (2000, 3, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    /// A background tab that printed something is marked; looking at it clears
    /// the mark, and a tab that has printed nothing is never marked.
    ///
    /// The reported complaint was that a long-running command in one tab
    /// produced output while the user was in another, with nothing on screen to
    /// say so.
    #[test]
    fn a_background_tab_with_new_output_is_marked_until_it_is_looked_at() {
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.2".into();
        app.new_tab(seeded);
        app.active = 1;
        app.tabs[1].mark_seen();

        // Nothing has been printed anywhere: no mark.
        assert!(!app.tabs[0].has_news(), "a quiet tab is not news");
        assert!(!app.tabs[1].has_news(), "the tab on screen is not news");

        // A title update or cursor move is output too, but it leaves the text
        // unchanged and must not demand attention.
        app.tabs[0]
            .emu
            .lock()
            .unwrap()
            .feed(b"\x1b]0;same title\x07\x1b[2;3H");
        assert!(
            !app.tabs[0].has_news(),
            "control-only output is not visible news"
        );

        // The background tab's shell prints something.
        app.tabs[0].emu.lock().unwrap().feed(b"build finished\r\n");
        assert!(app.tabs[0].has_news(), "output in the background is news");
        assert!(!app.tabs[1].has_news(), "the other tab stayed quiet");

        // Looking at it clears the mark.
        app.tabs[0].mark_seen();
        assert!(!app.tabs[0].has_news(), "the mark clears when it is read");

        // A resize or a scroll is not output: the counter only follows the
        // shell, so an idle tab does not stay marked forever.
        app.tabs[0].emu.lock().unwrap().resize(30, 100);
        assert!(!app.tabs[0].has_news(), "a resize is not news");
    }

    /// Every split view has its own counter, and a quiet view must still be
    /// able to become news after a busier sibling.
    #[test]
    fn output_from_a_quiet_split_view_still_marks_the_tab() {
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        app.split_tab(0, false);
        app.tabs[0].panes[0].emu.lock().unwrap().visible_tick = 100;
        app.tabs[0].panes[1].emu.lock().unwrap().visible_tick = 1;
        app.tabs[0].mark_seen();

        app.tabs[0].panes[1]
            .emu
            .lock()
            .unwrap()
            .feed(b"new line\r\n");
        assert!(
            app.tabs[0].has_news(),
            "the quiet view's output was hidden by its busier sibling"
        );
    }

    /// Follow-the-terminal recovers after a reconnect.
    ///
    /// `reset_screen` advances `cwd_tick`, and the follow logic used to read
    /// that tick as "the shell reports its directory" - so the `/proc` fallback
    /// switched itself off for good the moment the user reconnected, which is
    /// exactly what the user reported after restarting the server.
    ///
    /// The probe decision is observed through `probe_retry_at`: with no
    /// transport the probe cannot run yet, but the retry stays scheduled
    /// until a connection is published.
    #[test]
    fn follow_the_terminal_survives_a_reconnect() {
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        app.set_follow_everywhere(true);
        app.tabs[0].show_browser = true;
        app.ensure_browser(0);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;

        // A fresh shell has reported nothing, so the fallback is due.
        app.follow_cwd_tick(0);
        assert!(
            app.tabs[0].panes[0].probe_retry_at.is_some(),
            "a shell that has not reported a directory must schedule a probe"
        );

        // The first shell reports its directory; the fallback stands down.
        {
            let mut emu = app.tabs[0].panes[0].emu.lock().unwrap();
            emu.feed(b"\x1b]7;file://host/home/user\x07");
            assert!(emu.cwd_reported);
        }
        app.tabs[0].panes[0].probed_at = None;
        app.follow_cwd_tick(0);
        assert!(
            app.tabs[0].panes[0].probed_at.is_none(),
            "a reporting shell is not probed over /proc"
        );

        // Reconnecting resets the screen. The new shell has said nothing yet,
        // so the fallback has to be due again - this is what the tick-based
        // test got wrong, because the reset also advances the tick.
        {
            let mut emu = app.tabs[0].panes[0].emu.lock().unwrap();
            emu.reset_screen(24, 80, 1000);
            assert_eq!(emu.cwd_tick, 2, "the reset still advances the tick");
            assert!(!emu.cwd_reported, "the new shell has reported nothing");
        }
        app.tabs[0].panes[0].probed_at = None;
        app.tabs[0].panes[0].probe_retry_at = None;
        app.follow_cwd_tick(0);
        assert!(
            app.tabs[0].panes[0].probe_retry_at.is_some(),
            "after a reconnect the fallback must run again"
        );
    }

    /// A directory command must be able to re-check a shell that already sent
    /// OSC 7 once. The old gate (`!cwd_reported`) disabled /proc for ever after
    /// the first report, which is exactly how a stale `/root` stayed on screen
    /// while the terminal sat in `/data/lmz/log`.
    #[test]
    fn a_directory_command_probes_even_after_an_osc7_report() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        app.new_tab(session);
        app.set_follow_everywhere(true);
        app.tabs[0].show_browser = true;
        app.ensure_browser(0);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;

        {
            let mut emu = app.tabs[0].panes[0].emu.lock().unwrap();
            emu.feed(b"\x1b]7;file://host/root\x07");
            assert!(emu.cwd_reported);
        }
        app.tabs[0].panes[0].probed_at = None;
        app.follow_cwd_tick(0);
        assert!(
            app.tabs[0].panes[0].probed_at.is_none(),
            "a reporting shell must not be probed on every frame"
        );

        app.tabs[0].panes[0].request_cwd_check();
        app.tabs[0].panes[0]
            .cwd_check
            .as_mut()
            .expect("check queued")
            .at = std::time::Instant::now() - std::time::Duration::from_secs(2);
        app.tabs[0].panes[0].probed_at = None;
        app.follow_cwd_tick(0);
        assert!(
            app.tabs[0].panes[0].probe_retry_at.is_some(),
            "the cd fallback was disabled by the old OSC 7 report"
        );
        assert!(app.tabs[0].panes[0].prefer_probe);
    }

    /// Enabling follow must verify an OSC 7 report that is old, not just one
    /// that is absent. This is the reported case: `/root` from login was still
    /// on screen while the shell had already moved.
    #[test]
    fn an_old_osc7_report_is_verified_when_follow_is_enabled() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        app.new_tab(session);
        app.set_follow_everywhere(true);
        app.tabs[0].show_browser = true;
        app.ensure_browser(0);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;
        {
            let mut emu = app.tabs[0].panes[0].emu.lock().unwrap();
            emu.feed(b"\x1b]7;file://host/root\x07");
        }
        app.tabs[0].panes[0].follow_checked = false;
        app.tabs[0].panes[0].last_cwd_tick = 1;
        app.tabs[0].panes[0].last_cwd_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(5));
        app.tabs[0].panes[0].probed_at = None;
        app.follow_cwd_tick(0);
        assert!(
            app.tabs[0].panes[0].probe_retry_at.is_some(),
            "an old report was trusted without verification"
        );
        assert!(app.tabs[0].panes[0].probe_fallback_osc7);
    }

    /// An answer that arrives on a later frame must be read even though the
    /// forced probe that started it already cleared `force_probe`. The old
    /// tick only called the poll while `force_probe` was set, so the receiver
    /// kept the answer and the browser stayed on the previous directory.
    #[test]
    fn an_in_flight_probe_answer_is_read_without_force() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        app.new_tab(session);
        app.set_follow_everywhere(true);
        app.tabs[0].show_browser = true;
        app.ensure_browser(0);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Some("/tmp".to_string())).unwrap();
        app.tabs[0].panes[0].probe_rx = Some(rx);
        app.tabs[0].panes[0].force_probe = false;

        app.follow_cwd_tick(0);

        assert_eq!(
            app.tabs[0].panes[0].probed_cwd.as_deref(),
            Some("/tmp"),
            "the probe answer was never read"
        );
        assert!(
            app.tabs[0].panes[0].probe_rx.is_none(),
            "the consumed receiver must not stay in flight"
        );
    }

    #[test]
    fn a_failed_cwd_probe_backs_off_and_success_resets_it() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        app.new_tab(session);
        app.set_follow_everywhere(true);
        app.tabs[0].show_browser = true;
        app.ensure_browser(0);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(None).unwrap();
        app.tabs[0].panes[0].probe_rx = Some(rx);
        app.follow_cwd_tick(0);
        assert_eq!(app.tabs[0].panes[0].probe_failures, 1);
        assert!(app.tabs[0].panes[0].probe_retry_at.is_some());
        assert!(app.tabs[0].panes[0].probed_cwd.is_none());
        assert!(app.tabs[0].panes[0].probe_rx.is_none());

        // A forced probe is suppressed during the backoff window.
        app.tabs[0].panes[0].force_probe = true;
        app.tabs[0].panes[0].probed_at = None;
        app.follow_cwd_tick(0);
        assert!(!app.tabs[0].panes[0].force_probe);
        assert!(
            app.tabs[0].panes[0].probed_at.is_none(),
            "a probe ran during the backoff window"
        );

        // A successful answer clears the backoff.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Some("/tmp".to_string())).unwrap();
        app.tabs[0].panes[0].probe_rx = Some(rx);
        app.follow_cwd_tick(0);
        assert_eq!(app.tabs[0].panes[0].probed_cwd.as_deref(), Some("/tmp"));
        assert_eq!(app.tabs[0].panes[0].probe_failures, 0);
        assert!(app.tabs[0].panes[0].probe_retry_at.is_none());
    }

    #[test]
    fn an_expired_cwd_probe_backoff_retries_without_another_key_press() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        app.new_tab(session);
        app.set_follow_everywhere(true);
        app.tabs[0].show_browser = true;
        app.ensure_browser(0);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(None).unwrap();
        app.tabs[0].panes[0].probe_rx = Some(rx);
        app.follow_cwd_tick(0);
        assert!(
            app.follow_retry_at().is_some(),
            "backoff must schedule a wake"
        );

        // Move the retry deadline into the past: the next tick retries the
        // probe even though no new force flag or user action arrived.
        *app.tabs[0].conn.lock().unwrap() = Some(Connection::test_dead());
        app.tabs[0].panes[0].follow_checked = true;
        app.tabs[0].panes[0].force_probe = false;
        app.tabs[0].panes[0].probe_retry_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
        app.tabs[0].panes[0].probed_at = None;
        app.follow_cwd_tick(0);
        assert!(app.tabs[0].panes[0].probe_retry_at.is_none());
        assert!(app.tabs[0].panes[0].probed_at.is_some());
        assert!(
            app.tabs[0].panes[0].probe_rx.is_some(),
            "the expired backoff did not start a new probe"
        );
    }

    #[test]
    fn a_cwd_probe_retry_waits_for_a_connection_instead_of_being_consumed() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        app.new_tab(session);
        app.set_follow_everywhere(true);
        app.tabs[0].show_browser = true;
        app.ensure_browser(0);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;
        app.tabs[0].panes[0].probe_retry_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(1));

        app.follow_cwd_tick(0);
        assert!(
            app.tabs[0].panes[0]
                .probe_retry_at
                .is_some_and(|at| at > std::time::Instant::now()),
            "a retry with no connection must stay scheduled, not be cleared"
        );
        assert!(app.tabs[0].panes[0].probe_rx.is_none());
        assert!(app.tabs[0].panes[0].probed_at.is_none());
    }

    #[test]
    fn probe_retry_delay_grows_to_thirty_seconds() {
        assert_eq!(probe_retry_delay(1), std::time::Duration::from_secs(5));
        assert_eq!(probe_retry_delay(2), std::time::Duration::from_secs(10));
        assert_eq!(probe_retry_delay(3), std::time::Duration::from_secs(20));
        assert_eq!(probe_retry_delay(4), std::time::Duration::from_secs(30));
        assert_eq!(probe_retry_delay(9), std::time::Duration::from_secs(30));
    }

    /// Follow-the-terminal is a setting, not a per-pane flag: turning it on in
    /// one tab records it, so the next tab and the next run start following.
    #[test]
    fn follow_the_terminal_is_remembered_for_every_tab() {
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        for index in 0..2 {
            app.ensure_browser(index);
        }
        assert!(!app.store.config.sftp_follow_cwd, "off by default");

        // Pressing the switch in the first tab is what the application sees.
        // Master has only one path, and it has to reach every panel: the tab it
        // was pressed in, the tab next to it, and any tab opened afterwards.
        app.set_follow_everywhere(true);
        assert!(app.store.config.sftp_follow_cwd, "the setting was recorded");
        for (index, tab) in app.tabs.iter().enumerate() {
            assert!(
                tab.browser.as_ref().unwrap().follow_cwd,
                "tab {index} did not follow along"
            );
        }

        // A tab opened afterwards starts following too.
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        let fresh = app.ensure_browser(2).unwrap();
        assert!(fresh.follow_cwd, "a new tab starts following");

        // Turning it off reaches every panel the same way.
        app.set_follow_everywhere(false);
        for (index, tab) in app.tabs.iter().enumerate() {
            assert!(
                !tab.browser.as_ref().unwrap().follow_cwd,
                "tab {index} kept following after it was turned off"
            );
        }
    }

    /// The follow switch in the settings window is the same switch as the one
    /// in the dock's toolbar, so it must move the open panels too, not only the
    /// flag the next panel will be built from.
    #[test]
    fn the_settings_follow_switch_moves_the_open_panels() {
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        app.ensure_browser(0).unwrap();
        assert!(!app.tabs[0].browser.as_ref().unwrap().follow_cwd);

        // What the dialog does to the config, and what the caller does after.
        app.store.config.sftp_follow_cwd = true;
        app.set_follow_everywhere(true);
        assert!(app.tabs[0].browser.as_ref().unwrap().follow_cwd);
    }

    /// A tab is live if any of its views is: asking the focused one alone would
    /// close a tab whose background view is still connected without a word.
    #[test]
    fn a_tab_with_a_live_background_view_still_asks_before_it_closes() {
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        app.split_tab(0, false);
        assert_eq!(app.tabs[0].panes.len(), 2);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Failed("done".into());
        *app.tabs[0].panes[1].status.lock().unwrap() = Status::Running;
        app.tabs[0].focused = 0;
        app.store.config.confirm_close = true;

        app.close_active_tab();
        assert_eq!(
            app.confirm_close,
            Some(0),
            "the live background view has to be confirmed"
        );
    }

    /// The tab's own X closes without asking; the shortcut still asks.
    ///
    /// Aiming at a 16px close box and pressing it is a clearer statement of
    /// intent than a keyboard chord, so asking again there is one dialog too
    /// many. The chord and the menu keep their confirmation, where a slip is
    /// worth catching.
    #[test]
    fn the_tab_close_box_closes_without_asking_but_the_shortcut_still_asks() {
        let (mut app, _dir) = test_app();
        app.store.config.confirm_close = true;

        // The close box.
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;
        app.close_tab_for_user(0, true);
        assert_eq!(app.confirm_close, None, "the X is the confirmation");
        assert!(app.tabs.is_empty(), "and the tab is gone");

        // The shortcut.
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;
        app.close_active_tab();
        assert_eq!(app.confirm_close, Some(0), "the chord still asks");
        assert_eq!(app.tabs.len(), 1, "and the tab is still open");
    }

    /// A view's close chip behaves the same way, for the same reason.
    #[test]
    fn a_view_close_chip_closes_without_asking_but_the_shortcut_still_asks() {
        let (mut app, _dir) = test_app();
        app.store.config.confirm_close = true;
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;

        // One view, so closing it closes the tab - and the chip means it.
        app.close_view(0, 0, true);
        assert_eq!(app.confirm_close, None, "the chip is the confirmation");
        assert!(app.tabs.is_empty(), "the last view took the tab with it");

        // The shortcut over the same state asks first.
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Running;
        app.close_view(0, 0, false);
        assert_eq!(app.confirm_close, Some(0), "the chord still asks");
    }

    /// An SCP tab carries a transfer, not a shell. Asking for one would open a
    /// session nobody can see, reading into an emulator nobody draws.
    #[test]
    fn a_transfer_tab_never_asks_for_a_shell() {
        let (app, _dir) = test_app();
        let session = app.store.config.new_session(Protocol::Scp);
        let pane = Pane::new(1, &session, 1000, &app.palette, app.history.clone(), true);
        assert!(!pane.wants_shell, "a transfer tab wants no shell");

        let ssh = app.store.config.new_session(Protocol::Ssh);
        let pane = Pane::new(2, &ssh, 1000, &app.palette, app.history.clone(), true);
        assert!(pane.wants_shell, "a terminal tab wants its shell");
    }

    /// A file browser is a connection without a shell. Before this was fixed
    /// its status stayed at `Connecting` for good, so the tab never read as
    /// live - no close confirmation, no live dot - and a dead transport could
    /// not be noticed either.
    #[test]
    fn a_file_browser_tab_reads_as_live_once_its_connection_lands() {
        let (mut app, _dir) = test_app();
        app.new_tab(app.store.config.new_session(Protocol::Sftp));
        // The connect task writes this as soon as the transport is up.
        *app.tabs[0].pane().status.lock().unwrap() = Status::Running;
        assert!(app.tabs[0].is_live(), "a connected file browser is live");
    }

    /// A transport that dies has to close its tab, whether the tab was running
    /// a shell or showing a file list. Only a tab that *had* a transport can
    /// lose one: a tab still dialling answers "not alive" too, and demoting it
    /// would stop the handshake from ever finishing.
    #[test]
    fn a_lost_transport_closes_the_tab_but_a_dialling_one_is_left_alone() {
        let (mut app, _dir) = test_app();
        app.new_tab(app.store.config.new_session(Protocol::Sftp));

        // Still dialling: no connection in the slot yet.
        *app.tabs[0].pane().status.lock().unwrap() = Status::Connecting;
        app.poll_connections();
        assert!(
            matches!(
                *app.tabs[0].pane().status.lock().unwrap(),
                Status::Connecting
            ),
            "a tab that has not connected yet must keep dialling"
        );

        // Connected, then gone: the slot holds a connection that is not alive.
        let dead = crate::ssh::client::Connection::test_dead();
        *app.tabs[0].pane().status.lock().unwrap() = Status::Running;
        *app.tabs[0].conn.lock().unwrap() = Some(dead);
        let ended = app.poll_connections();
        assert!(ended, "the loss must be announced");
        assert!(
            matches!(
                *app.tabs[0].pane().status.lock().unwrap(),
                Status::Closed(_)
            ),
            "a dead transport closes the tab"
        );
    }

    #[test]
    fn a_lost_transport_keeps_its_real_error_visible() {
        let (mut app, _dir) = test_app();
        app.new_tab(app.store.config.new_session(Protocol::Sftp));
        let dead = crate::ssh::client::Connection::test_dead_with_error(Some("KeepaliveTimeout"));
        *app.tabs[0].pane().status.lock().unwrap() = Status::Running;
        *app.tabs[0].conn.lock().unwrap() = Some(dead);
        assert!(app.poll_connections());
        assert!(
            matches!(
                &*app.tabs[0].pane().status.lock().unwrap(),
                Status::Failed(reason) if reason == "KeepaliveTimeout"
            ),
            "the UI must show why the transport died: {:?}",
            *app.tabs[0].pane().status.lock().unwrap()
        );

        // If the shell channel's own close event arrived first, the poll still
        // upgrades the generic notice to the transport's reason.
        let (mut app, _dir) = test_app();
        app.new_tab(app.store.config.new_session(Protocol::Sftp));
        let dead = crate::ssh::client::Connection::test_dead_with_error(Some("ConnectionReset"));
        *app.tabs[0].pane().status.lock().unwrap() = Status::Closed(None);
        *app.tabs[0].conn.lock().unwrap() = Some(dead);
        app.poll_connections();
        assert!(
            matches!(
                &*app.tabs[0].pane().status.lock().unwrap(),
                Status::Failed(reason) if reason == "ConnectionReset"
            ),
            "a generic close must not hide the transport error"
        );
    }

    #[test]
    fn a_shell_close_event_does_not_overwrite_a_transport_failure() {
        let (mut app, _dir) = test_app();
        app.new_tab(app.store.config.new_session(Protocol::Ssh));
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        app.tabs[0].panes[0].term_rx = Some(rx);
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Failed("ConnectionReset".into());
        tx.blocking_send(TermEvent::Closed { exit: None }).unwrap();
        app.pump_term_output();
        assert!(
            matches!(
                &*app.tabs[0].panes[0].status.lock().unwrap(),
                Status::Failed(reason) if reason == "ConnectionReset"
            ),
            "a channel ending after the transport error must keep the cause"
        );
    }

    fn test_app() -> (super::App, tempfile::TempDir) {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::load_from(dir.path(), false);
        let palette = store.config.palette();
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(1)
                .build()
                .unwrap(),
        );
        let (prompter, prompts) = Prompter::channel();
        let ctx = Context::default();
        let app = App {
            #[cfg(windows)]
            instance: None,
            #[cfg(unix)]
            handoff: None,
            theme: store.config.theme,
            store,
            palette,
            runtime,
            ctx: Some(ctx.clone()),
            tabs: Vec::new(),
            active: 0,
            tab_drag: None,
            sidebar: Sidebar::default(),
            queue: Queue::new(),
            prompter,
            prompts,
            pending: None,
            editor: None,
            editor_origin: None,
            editor_deleted: None,
            confirm_close: None,
            confirm_folder_delete: None,
            confirm_restart_tab: None,
            pending_password: None,
            name_prompt: None,
            workspace_runner: None,
            show_settings: false,
            dialog_was_open: false,
            security: None,
            deferred_startup: None,
            saving_log: None,
            storage_error: None,
            show_transfers: false,
            send_bar: None,
            send_queue: Default::default(),
            send_due: None,
            show_about: false,
            history: Arc::new(Mutex::new(crate::history::History::default())),
            read_only: false,
            daemon_enabled: false,
            #[cfg(test)]
            suppress_storage_errors: true,
            history_saved: None,
            history_written: None,
            show_history: false,
            history_query: String::new(),
            show_bookmarks_window: false,
            bookmarks_query: String::new(),
            fullscreen: false,
            focus_saved: None,
            tab_side_hovered: false,
            focus_hides_statusbar: false,
            grid: Grid::default(),
            spacing: 0.0,
            scale: 0.0,
            font: FontId::monospace(14.0),
            cursor_on: true,
            blink_at: 0.0,
            uid: 0,
            heartbeat: Arc::default(),
            recovery_clock: std::cell::Cell::new(crate::recovery::PublishClock::default()),
            recovery_signature: 0,
            recovery_live: Vec::new(),
            recovery_notice: None,
            notice: None,
            lock: None,
            last_input: std::time::Instant::now(),
            lock_prompt: false,
            lock_typed: String::new(),
            lock_repeated: String::new(),
            dirty: false,
            settings_saved: None,
            layout_saved: None,
            layout_signature: 0,
            layout_clear_pending: false,
            last_hidden_pump: std::time::Instant::now(),
            output_repaint: OutputRepaint::new(),
            backup_retry_at: None,
        };
        (app, dir)
    }

    /// Taking a chord also takes the character it produced.
    ///
    /// egui-winit emits `Text` for alt chords, and the shortcut reader removes
    /// the `Key` before the terminal sees the list. What was left was a bare
    /// `Text("[")` with no modifier state attached - so `Alt+[` switched tabs
    /// *and* typed a bracket into the shell, and the bracket ended up in the
    /// command history. Both events belong to one press; both must go.
    #[test]
    fn a_taken_shortcut_drops_the_text_it_produced() {
        use egui::Event;
        let (app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        let key = |key: egui::Key, modifiers| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };

        ctx.begin_pass(egui::RawInput {
            events: vec![
                key(egui::Key::OpenBracket, alt),
                Event::Text("[".into()),
                // A plain bracket typed by the user must survive.
                Event::Text("x".into()),
            ],
            ..Default::default()
        });
        let taken = app.take_shortcuts(&ctx);
        assert!(!taken.is_empty(), "the chord itself was taken");
        let left = ctx.input(|i| i.events.clone());
        assert!(
            !left
                .iter()
                .any(|event| matches!(event, Event::Text(text) if text == "[")),
            "the bracket the chord produced must be dropped too"
        );
        assert!(
            left.iter()
                .any(|event| matches!(event, Event::Text(text) if text == "x")),
            "typing that is not a chord still reaches the terminal"
        );
        // egui hands back a texture delta with every pass; a test that drops it
        // on the floor trips an assertion inside epaint.
        let mut output = ctx.end_pass();
        output.textures_delta.clear();
    }

    /// The shortcut filter must not eat an Alt chord it did not bind. Alt+B
    /// and Alt+F are readline word motions; the terminal has to see both the
    /// key and its Text event.
    #[test]
    fn an_unbound_alt_chord_is_left_for_the_shell() {
        use egui::Event;
        let (app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        ctx.begin_pass(egui::RawInput {
            events: vec![
                Event::Key {
                    key: egui::Key::B,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: alt,
                },
                Event::Text("b".into()),
            ],
            ..Default::default()
        });
        let taken = app.take_shortcuts(&ctx);
        assert!(taken.is_empty(), "Alt+B is not a myterm shortcut");
        let left = ctx.input(|i| i.events.clone());
        assert!(left.iter().any(|event| matches!(
            event,
            Event::Key {
                key: egui::Key::B,
                ..
            }
        )));
        assert!(left
            .iter()
            .any(|event| matches!(event, Event::Text(text) if text == "b")));
        let mut output = ctx.end_pass();
        output.textures_delta.clear();
    }

    /// The `ssh` line a tab copies must reach the same host as the session
    /// without carrying the password or the key's contents along.
    #[test]
    fn copying_a_connection_describes_the_session_and_nothing_private() {
        use super::*;
        let mut session = Session::new(Protocol::Ssh);
        session.username = "deploy".into();
        session.host = "10.0.0.4".into();
        session.port = 2222;
        session.password = zeroize::Zeroizing::new("hunter2".to_string());
        let line = connection_string(&session).unwrap();
        assert_eq!(line, "ssh -p 2222 deploy@10.0.0.4");
        assert!(!line.contains("hunter2"), "the password must stay here");

        session.port = 22;
        session.private_key = r"C:\keys\prod key".into();
        let line = connection_string(&session).unwrap();
        assert_eq!(line, "ssh -i 'C:\\keys\\prod key' deploy@10.0.0.4");

        // A session with no host has no connection to describe.
        session.host.clear();
        assert_eq!(connection_string(&session), None);
        let local = Session::new(Protocol::Local);
        assert_eq!(connection_string(&local), None);
    }

    /// Splitting a tab must keep every view alive and give each one its own
    /// screen, and closing views must leave the survivors reachable.
    #[test]
    fn splits_keep_every_view_and_close_back_down_to_one() {
        use super::*;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        // A connection slot that is empty makes the split views wait, which is
        // what happens on a tab that has not finished connecting.
        let tab = &app.tabs[0];
        assert_eq!(tab.panes.len(), 1);
        assert_eq!(tab.focused, 0);

        app.split_tab(0, false);
        app.split_tab(0, true);
        let tab = &app.tabs[0];
        assert_eq!(tab.panes.len(), 3);
        assert_eq!(tab.focused, 2, "a new view takes the keyboard");
        // Every view is a screen of its own.
        let screens: Vec<_> = tab.panes.iter().map(|pane| pane.emu.clone()).collect();
        assert_eq!(
            screens
                .iter()
                .map(|emu| Arc::as_ptr(emu) as usize)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            3
        );
        // The tree holds both splits and both orientations.
        assert_eq!(tab.splits.len(), 2);
        assert_eq!(tab.splits.iter().filter(|s| s.stacked).count(), 1);

        // Closing the focused view hands the keyboard to a survivor.
        app.close_view(0, 2, false);
        assert_eq!(app.tabs[0].panes.len(), 2);
        assert!(app.tabs[0].focused < 2);
        app.close_view(0, 1, false);
        assert_eq!(app.tabs[0].panes.len(), 1);
        assert_eq!(app.tabs[0].focused, 0);
        // The last view is the tab, and a live tab asks before it goes.
        app.store.config.confirm_close = true;
        app.close_view(0, 0, false);
        assert_eq!(app.tabs.len(), 1, "a live last view must ask first");
        assert_eq!(app.confirm_close, Some(0));
        // Once the tab is no longer live, closing its last view closes it.
        *app.tabs[0].panes[0].status.lock().unwrap() = Status::Closed(Some(0));
        app.confirm_close = None;
        app.close_view(0, 0, false);
        assert!(app.tabs.is_empty(), "a tab cannot outlive its last view");
        ctx.request_repaint();
    }

    /// Closing every view but one must not leave dangling nodes in the tree.
    #[test]
    fn closing_other_views_leaves_a_single_clean_view() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        for _ in 0..3 {
            app.split_tab(0, false);
        }
        assert_eq!(app.tabs[0].panes.len(), 4);
        app.close_other_views(0, 1);
        let tab = &app.tabs[0];
        assert_eq!(tab.panes.len(), 1);
        assert_eq!(tab.focused, 0);
        assert!(tab.splits.is_empty(), "no splits are left to draw");
        assert_eq!(tab.root, Node::Pane(0));
    }

    /// "Close views to the right" keeps the clicked view and everything that
    /// comes before it, from the last view backwards.
    #[test]
    fn closing_views_to_the_right_keeps_the_earlier_ones() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        for _ in 0..3 {
            app.split_tab(0, false);
        }
        app.close_views_after(0, 1);
        let tab = &app.tabs[0];
        assert_eq!(tab.panes.len(), 2);
        assert_eq!(tab.focused, 1);
        assert_eq!(tab.splits.len(), 1);
    }

    #[test]
    fn closing_a_background_tab_keeps_focus_and_dialogs_on_the_original_session() {
        use super::*;
        let (mut app, _dir) = test_app();
        for name in ["A", "B", "C"] {
            let mut session = app.store.config.new_session(Protocol::Ssh);
            session.name = name.into();
            app.new_tab(session);
        }
        app.active = 1;
        app.confirm_restart_tab = Some(1);
        app.name_prompt = Some(NamePrompt {
            title: String::new(),
            value: String::new(),
            kind: NameKind::RenameTab(1),
        });

        app.close_tab(0);
        assert_eq!(app.tabs[app.active].session.name, "B");
        assert_eq!(app.confirm_restart_tab, Some(0));
        assert!(matches!(
            app.name_prompt.as_ref().map(|p| &p.kind),
            Some(NameKind::RenameTab(0))
        ));

        app.close_tab(0);
        assert_eq!(app.tabs[app.active].session.name, "C");
        assert!(app.confirm_restart_tab.is_none());
        assert!(app.name_prompt.is_none());
    }

    /// A tab renamed from its menu shows the name the user gave it, and the
    /// session keeps its own.
    #[test]
    fn a_renamed_tab_keeps_the_session_name_behind_it() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.name = "production".into();
        app.new_tab(session);
        assert_eq!(app.tabs[0].title(), "production");
        app.tabs[0].title_override = Some("logs".into());
        assert_eq!(app.tabs[0].title(), "logs");
        assert_eq!(app.tabs[0].session.name, "production");
    }

    /// A password typed at the prompt is written back to its bookmark.
    ///
    /// The bookmark had none - which is the only reason the prompt appeared -
    /// so without this every launch asked again, which is exactly what a user
    /// who ticked "keep it in the session list" does not expect.
    #[test]
    fn a_password_typed_at_the_prompt_is_kept_on_the_bookmark() {
        let (mut app, _dir) = test_app();
        app.store.config.store_passwords = true;

        let mut saved = app.store.config.new_session(Protocol::Ssh);
        saved.name = "prod".into();
        saved.host = "192.0.2.10".into();
        saved.username = "root".into();
        assert!(saved.password.is_empty(), "the bookmark starts without one");
        app.store.sessions.push(saved);

        let wanted = app.store.sessions[0].clone();
        app.remember_password(&wanted, "test-password");

        assert_eq!(
            app.store.sessions[0].password.as_str(),
            "test-password",
            "the bookmark has to hold the password that worked"
        );
        assert!(app.dirty, "and the file has to be written");

        // What was stored is what a later connect looks up.
        let want = app.store.sessions[0].clone();
        assert_eq!(
            app.store.saved_password(&want).as_deref(),
            Some("test-password")
        );
    }

    /// A password saved for one bookmark is not found for another.
    ///
    /// The prompt used to carry only host and user, so the writer guessed the
    /// port by scanning open tabs and falling back to 22 - and the same host on
    /// two ports could get each other's password. Identity is the id now.
    #[test]
    fn a_password_belongs_to_one_bookmark() {
        let (mut app, _dir) = test_app();
        app.store.config.store_passwords = true;

        let mut saved = app.store.config.new_session(Protocol::Ssh);
        saved.host = "10.0.0.9".into();
        saved.username = "deploy".into();
        saved.port = 2222;
        app.store.sessions.push(saved);

        let wanted = app.store.sessions[0].clone();
        app.remember_password(&wanted, "for-2222");
        assert_eq!(app.store.sessions[0].password.as_str(), "for-2222");

        // The same host on 22 is a different bookmark and finds nothing.
        let mut other = wanted.clone();
        other.id = "the-22-one".into();
        other.port = 22;
        assert_eq!(
            app.store.saved_password(&other),
            None,
            "22 must not pick up the password saved for 2222"
        );
    }

    /// Saving waits for the connection that the password was typed for.
    ///
    /// Written on submit, a typo went into the file: SSH re-prompts on failure
    /// and each attempt overwrote the last, so a wrong answer could replace one
    /// that worked. Nothing is stored until a transport is up.
    #[test]
    fn a_typed_password_waits_for_the_connection_to_come_up() {
        let (mut app, _dir) = test_app();
        app.store.config.store_passwords = true;

        let mut saved = app.store.config.new_session(Protocol::Ssh);
        saved.host = "10.0.0.7".into();
        saved.username = "root".into();
        app.store.sessions.push(saved);
        let wanted = app.store.sessions[0].clone();

        // What the prompt does: hold it, do not store it.
        let index = app.new_tab(wanted.clone());
        app.pending_password = Some((app.tabs[index].panes[0].uid, wanted.clone(), "typed".into()));
        assert!(
            app.store.sessions[0].password.is_empty(),
            "nothing is written while the connection is still dialling"
        );

        *app.tabs[index].conn.lock().unwrap() = Some(crate::ssh::client::Connection::test_dead());
        // `test_dead` is not alive; use the poll path only for the "still
        // waiting" half here, then land it through the same call the UI makes.
        app.poll_connections();
        assert_eq!(
            app.store.sessions[0].password.as_str(),
            "",
            "a dead transport must not count as success"
        );
        app.remember_password(&wanted, "typed");
        assert_eq!(app.store.sessions[0].password.as_str(), "typed");
    }

    /// The second factor never replaces the password from the first round.
    ///
    /// PAM commonly asks "Password:" and "One-time password:" as two separate
    /// keyboard-interactive rounds. Both are single no-echo prompts, so the
    /// second used to satisfy every check and overwrite the secret held for the
    /// connection. The result on success was the OTP written into
    /// `sessions.toml` - the real password gone, and the next launch replaying
    /// a code that had already expired.
    #[test]
    fn a_one_time_code_does_not_replace_the_held_password() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut saved = app.store.config.new_session(Protocol::Ssh);
        saved.host = "10.0.0.7".into();
        saved.username = "root".into();
        app.store.sessions.push(saved);
        let wanted = app.store.sessions[0].clone();
        let index = app.new_tab(wanted.clone());
        let uid = app.tabs[index].panes[0].uid;

        // Round one: the account password.
        app.hold_password(uid, wanted.clone(), "test-password".into());
        // Round two: a one-time code, for the same connection.
        app.hold_password(uid, wanted.clone(), "918273".into());

        let held = app.pending_password.as_ref().expect("a secret is held");
        assert_eq!(held.0, uid);
        assert_eq!(
            held.2, "test-password",
            "the second factor overwrote the account password"
        );
    }

    /// Holding for a different view does not disturb the first view's secret.
    #[test]
    fn a_password_held_for_one_view_is_not_replaced_by_another() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut one = app.store.config.new_session(Protocol::Ssh);
        one.host = "10.0.0.1".into();
        app.new_tab(one.clone());
        let mut two = app.store.config.new_session(Protocol::Ssh);
        two.host = "10.0.0.2".into();
        app.new_tab(two.clone());
        let first = app.tabs[0].panes[0].uid;
        let second = app.tabs[1].panes[0].uid;
        assert_ne!(first, second);

        app.hold_password(first, one, "one-secret".into());
        app.hold_password(second, two, "two-secret".into());
        assert_eq!(
            app.pending_password.as_ref().map(|h| (h.0, h.2.as_str())),
            Some((second, "two-secret")),
            "a secret for a different view is a different connection attempt"
        );
    }

    /// With saving switched off the password stays in memory only.
    #[test]
    fn a_password_is_not_kept_when_saving_is_off() {
        let (mut app, _dir) = test_app();
        app.store.config.store_passwords = false;
        let mut saved = app.store.config.new_session(Protocol::Ssh);
        saved.host = "10.0.0.1".into();
        saved.username = "root".into();
        app.store.sessions.push(saved);

        let wanted = app.store.sessions[0].clone();
        app.remember_password(&wanted, "secret");
        assert!(
            app.store.sessions[0].password.is_empty(),
            "a user who turned saving off must not have it written anyway"
        );
    }

    /// A worker that lost its pane generation must close what it created, not
    /// install it over a newer start or into a closed pane.
    #[test]
    fn a_stale_local_start_does_not_install_a_backend() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let (handle, _rx) = crate::ssh::client::TerminalHandle::test_channel();
        let handles = PaneHandles {
            backend: Arc::new(Mutex::new(None)),
            pending_input: Arc::new(Mutex::new(Vec::new())),
            status: Arc::new(Mutex::new(Status::Connecting)),
            alive: Arc::new(AtomicBool::new(true)),
            generation: Arc::new(AtomicU64::new(2)),
            backend_token: Arc::new(AtomicU64::new(0)),
            startup_script_owed: Arc::new(AtomicBool::new(false)),
        };
        assert!(!install_backend(&handles, 1, Backend::Ssh(handle)));
        assert!(handles.backend.lock().unwrap().is_none());
        assert!(matches!(
            *handles.status.lock().unwrap(),
            Status::Connecting
        ));
        assert_eq!(handles.generation.load(Ordering::SeqCst), 2);
    }

    /// Keys typed while a local daemon was starting are held until the
    /// backend exists, then delivered in order.
    #[test]
    fn input_typed_while_attaching_is_flushed_into_the_backend() {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        let (handle, mut rx) = crate::ssh::client::TerminalHandle::test_channel();
        let handles = PaneHandles {
            backend: Arc::new(Mutex::new(None)),
            pending_input: Arc::new(Mutex::new(b"early keys".to_vec())),
            status: Arc::new(Mutex::new(Status::Connecting)),
            alive: Arc::new(AtomicBool::new(true)),
            generation: Arc::new(AtomicU64::new(1)),
            backend_token: Arc::new(AtomicU64::new(0)),
            startup_script_owed: Arc::new(AtomicBool::new(false)),
        };
        assert!(install_backend(&handles, 1, Backend::Ssh(handle)));
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::ssh::client::TermInput::Data(bytes)) if bytes == b"early keys"
        ));
        assert!(handles.pending_input.lock().unwrap().is_empty());
    }

    /// An 8 MiB paste arrives at the daemon as one logical buffer. The
    /// installer must split it into frames the daemon accepts instead of
    /// handing the whole thing to a single-frame `send` and losing it.
    #[test]
    fn an_eight_mib_paste_survives_attach_in_frame_sized_chunks() {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        let size = 8 * 1024 * 1024 + 12;
        let (handle, mut rx) = crate::ssh::client::TerminalHandle::test_channel();
        let handles = PaneHandles {
            backend: Arc::new(Mutex::new(None)),
            pending_input: Arc::new(Mutex::new(vec![b'x'; size])),
            status: Arc::new(Mutex::new(Status::Connecting)),
            alive: Arc::new(AtomicBool::new(true)),
            generation: Arc::new(AtomicU64::new(1)),
            backend_token: Arc::new(AtomicU64::new(0)),
            startup_script_owed: Arc::new(AtomicBool::new(false)),
        };
        assert!(install_backend(&handles, 1, Backend::Ssh(handle)));
        let mut total = 0;
        let mut chunks = 0;
        while let Ok(crate::ssh::client::TermInput::Data(bytes)) = rx.try_recv() {
            assert!(bytes.len() <= PENDING_CHUNK);
            total += bytes.len();
            chunks += 1;
        }
        assert_eq!(total, size);
        assert_eq!(chunks, 2);
    }

    /// A shell can exit before its asynchronous attach finishes. Installing
    /// the late backend must not report the dead pane as Running or keep the
    /// handle around.
    #[test]
    fn a_finished_shell_is_not_reported_running_by_a_late_attach() {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        let (handle, _rx) = crate::ssh::client::TerminalHandle::test_channel();
        let handles = PaneHandles {
            backend: Arc::new(Mutex::new(None)),
            pending_input: Arc::new(Mutex::new(Vec::new())),
            status: Arc::new(Mutex::new(Status::Closed(Some(0)))),
            alive: Arc::new(AtomicBool::new(true)),
            generation: Arc::new(AtomicU64::new(1)),
            backend_token: Arc::new(AtomicU64::new(0)),
            startup_script_owed: Arc::new(AtomicBool::new(false)),
        };
        assert!(!install_backend(&handles, 1, Backend::Ssh(handle)));
        assert!(handles.backend.lock().unwrap().is_none());
        assert!(matches!(
            *handles.status.lock().unwrap(),
            Status::Closed(Some(0))
        ));
    }

    /// A hidden pane gives way to the one on screen: its output is drained on
    /// the 10 Hz background timer, not on every frame.
    #[test]
    fn a_hidden_pane_does_not_run_on_every_frame() {
        let (mut app, _dir) = test_app();
        let mut hidden = app.store.config.new_session(Protocol::Ssh);
        hidden.host = "hidden.example".into();
        app.new_tab(hidden);
        let mut visible = app.store.config.new_session(Protocol::Ssh);
        visible.host = "visible.example".into();
        app.new_tab(visible);
        assert_eq!(app.active, 1);

        let (tx, rx) = tokio::sync::mpsc::channel(8);
        app.tabs[0].panes[0].term_rx = Some(rx);
        tx.try_send(TermEvent::Data(b"hidden-marker".to_vec()))
            .unwrap();

        app.last_hidden_pump = std::time::Instant::now();
        app.pump_term_output();
        assert!(
            !app.tabs[0].panes[0]
                .emu
                .lock()
                .unwrap()
                .all_text()
                .contains("hidden-marker"),
            "a hidden pane ran in the frame that belongs to the visible tab"
        );

        app.last_hidden_pump = std::time::Instant::now() - std::time::Duration::from_millis(200);
        app.pump_term_output();
        assert!(
            app.tabs[0].panes[0]
                .emu
                .lock()
                .unwrap()
                .all_text()
                .contains("hidden-marker"),
            "the background timer never drained the hidden pane"
        );
    }

    /// Once a local shell exits, the pane must release its backend, not keep
    /// the pty/fds and reader threads alive until the tab is closed.
    #[cfg(unix)]
    #[test]
    fn an_exited_local_shell_releases_its_backend() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Local);
        session.name = "local".into();
        session.local_shell = "/bin/sh".into();
        app.launch(session);
        {
            let backend = app.tabs[0].panes[0].backend.lock().unwrap();
            backend
                .as_ref()
                .expect("local backend")
                .send(b"exit\n".to_vec());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            app.pump_term_output();
            let closed = matches!(
                *app.tabs[0].panes[0].status.lock().unwrap(),
                Status::Closed(_)
            );
            if closed && app.tabs[0].panes[0].backend.lock().unwrap().is_none() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("the exited shell kept its backend");
    }

    /// A local bookmark opens a real shell, and what is typed reaches it.
    ///
    /// This is the end-to-end contract that `ssh::local` cannot prove alone:
    /// the tab has to be routed to the local backend instead of to `start_ssh`
    /// (which would try to dial an empty hostname), and the emulator has to
    /// receive what the pty writes back.
    #[cfg(unix)]
    #[test]
    fn a_local_bookmark_opens_a_shell_that_runs_commands() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Local);
        session.name = "local".into();
        session.local_shell = "/bin/sh".into();
        app.launch(session);

        assert_eq!(app.tabs.len(), 1, "the tab is open");
        {
            let tab = &app.tabs[0];
            assert!(
                matches!(*tab.panes[0].status.lock().unwrap(), Status::Running),
                "a local tab is live as soon as it is opened, with no transport to dial"
            );
            let backend = tab.panes[0].backend.lock().unwrap();
            let backend = backend.as_ref().expect("a local backend");
            assert!(
                matches!(backend, Backend::Local(_)),
                "a local tab must not be attached to SSH"
            );
            // Send the command the way the widget does, then let the reader thread
            // deliver the shell's answer.
            backend.send(b"echo LOCAL_OK_$((6*7))\n".to_vec());
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut text = String::new();
        while std::time::Instant::now() < deadline {
            app.pump_term_output();
            text = app.tabs[0].pane().emu.lock().unwrap().all_text();
            if text.contains("LOCAL_OK_42") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            text.contains("LOCAL_OK_42"),
            "the shell's output must reach the screen; saw {text:?}"
        );
    }

    /// A saved folder with nothing in it still shows, so it can be a drop
    /// target before anything has been filed there.
    #[test]
    fn an_empty_folder_is_listed_in_the_sidebar() {
        let (mut app, _dir) = test_app();
        app.store.ensure_folder("Ops");
        assert!(app.store.sessions.is_empty());
        assert!(
            app.store.folders().contains(&"Ops".to_string()),
            "the tree is built from this list, so the folder has to be in it"
        );
    }

    /// A split of a local tab gives the new view a shell of its own.
    ///
    /// `Pane::new` only asked for a shell on SSH, so the branch view of a local
    /// tab was never started: blank, stuck on "connecting", and typing into it
    /// went nowhere because its backend stayed `None`.
    #[cfg(unix)]
    #[test]
    fn a_local_tab_split_gives_the_new_view_a_shell() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Local);
        session.local_shell = "/bin/sh".into();
        app.launch(session);

        let index = 0;
        assert_eq!(app.tabs[index].panes.len(), 1);
        app.split_tab(index, false);
        assert_eq!(app.tabs[index].panes.len(), 2);

        // The split view is started by `pump_panes`, which used to skip local
        // tabs entirely because it only looked for a filled SSH slot.
        app.pump_panes();

        for (pane, view) in app.tabs[index].panes.iter().enumerate() {
            assert!(
                !view.wants_shell,
                "pane {pane} was left waiting for a shell that would never come"
            );
            assert!(
                matches!(*view.status.lock().unwrap(), Status::Running),
                "pane {pane} is not running"
            );
            assert!(
                matches!(
                    view.backend.lock().unwrap().as_ref(),
                    Some(Backend::Local(_))
                ),
                "pane {pane} has no local backend"
            );
        }
    }

    /// Opening a local tab starts exactly one shell, not two.
    ///
    /// `start_local` used to spawn the ptys itself without clearing
    /// `wants_shell`, and `pump_panes` - which now handles local tabs too -
    /// spawned a second one for every view on the next frame. The first shell
    /// could not be typed into and never died: its pty reader kept the master
    /// open, so the process, its thread and the fd all leaked, and its output
    /// still went to the same screen.
    #[cfg(unix)]
    #[test]
    fn a_local_tab_starts_one_shell_per_view_no_matter_how_often_it_is_pumped() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Local);
        session.local_shell = "/bin/sh".into();
        app.launch(session);

        fn starts(app: &App) -> usize {
            app.tabs[0]
                .panes
                .iter()
                .filter(|pane| pane.backend.lock().unwrap().is_some())
                .count()
        }
        assert_eq!(starts(&app), 1, "launch starts the first view");

        // What the next frames do.
        app.pump_panes();
        assert_eq!(starts(&app), 1, "a pump must not start a second shell");
        app.pump_panes();
        assert_eq!(starts(&app), 1, "still one after another frame");

        // And a split gets its own, without touching the first.
        app.split_tab(0, false);
        app.pump_panes();
        assert_eq!(starts(&app), 2, "the split view gets a shell of its own");
        app.pump_panes();
        assert_eq!(starts(&app), 2, "and is not duplicated either");
    }

    /// A remote session with no host never becomes a tab.
    ///
    /// `Ctrl+Shift+T` used to launch a blank session, which dialled an empty
    /// hostname, failed, and left a tab that read "restored from the previous
    /// session" - and the layout saved it, so the ghost came back on every
    /// launch and could not be reconnected.
    #[test]
    fn a_session_with_no_host_is_not_launched_or_saved() {
        let (mut app, _dir) = test_app();
        let blank = app.store.config.new_session(Protocol::Ssh);
        assert!(blank.host.is_empty(), "a fresh session has no host yet");

        app.launch(blank.clone());
        assert!(
            app.tabs.is_empty(),
            "nothing to connect to means no tab at all"
        );

        // And a tab that somehow holds one is not written to the layout.
        let index = app.new_tab(blank.clone());
        app.tabs[index].session.host.clear();
        let state = app.window_state();
        assert!(
            state.tabs.is_empty(),
            "a hostless remote tab must not be persisted"
        );

        // A local tab has no host by design and is kept.
        app.tabs.clear();
        let mut local = app.store.config.new_session(Protocol::Local);
        local.local_shell = "/bin/sh".into();
        app.launch(local);
        assert_eq!(app.window_state().tabs.len(), 1, "a local tab is saved");
    }

    /// A layout full of hostless tabs restores nothing and is thrown away.
    ///
    /// Older builds saved a tab whenever one was open, including the blank
    /// session `Ctrl+Shift+T` used to launch. Those tabs cannot be connected,
    /// and the save path refuses to overwrite an empty layout - so without
    /// dropping the file it would sit there forever, skipped on every save.
    #[test]
    fn a_layout_of_hostless_tabs_is_discarded_rather_than_kept() {
        use crate::session_state::{TabState, WindowState};
        let (mut app, _dir) = test_app();

        let mut blank = TabState::default(); // no host
        blank.session.name = "New SSH session".into();
        let _ = app.restore(WindowState {
            active: 0,
            tabs: vec![blank],
        });
        assert!(app.tabs.is_empty(), "nothing usable was restored");
    }

    /// The session list has to be on screen before a tab exists.
    ///
    /// A fresh install starts with no tabs and no saved sessions, so the
    /// welcome card is all there is. Deriving the panel from the front tab's
    /// own flag made it disappear exactly then - and a first-run user, told to
    /// make a session in the list, had no list to make it in.
    #[test]
    fn the_session_list_is_shown_on_a_window_with_no_tabs() {
        let (mut app, _dir) = test_app();
        app.store.config.show_sidebar = true;
        assert!(app.tabs.is_empty(), "this is the first-run state");
        assert!(
            app.sidebar_visible(),
            "with no tab to ask, the stored preference decides"
        );

        // The preference still wins once a tab exists: hiding it for this
        // window must keep it hidden.
        app.store.config.show_sidebar = false;
        assert!(!app.sidebar_visible(), "a stored 'off' is not overridden");
    }

    /// The side tab strip is independent of the session list's visibility.
    ///
    /// Both live on the same edge. If hiding the list also hid the tabs there
    /// would be no way left to change tab, so the strip is gated on the tabs
    /// being open and on the position setting, never on the list.
    #[test]
    fn the_side_tab_strip_does_not_depend_on_the_session_list() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.4".into();
        app.new_tab(session);

        app.store.config.tab_bar_position = crate::config::TabBarPosition::Side;
        app.store.config.show_sidebar = false;
        // The predicate the drawing code itself calls, not a restatement of it.
        assert!(
            app.side_strip_visible(),
            "the strip must still be drawn with the session list hidden"
        );

        // The session list being shown changes nothing.
        app.store.config.show_sidebar = true;
        assert!(app.side_strip_visible());

        // The position setting still controls it.
        app.store.config.tab_bar_position = crate::config::TabBarPosition::Top;
        assert!(!app.side_strip_visible(), "the strip belongs to Side only");
        app.store.config.tab_bar_position = crate::config::TabBarPosition::Side;

        // And it is absent with no tabs open.
        app.close_tab(0);
        assert!(!app.side_strip_visible(), "nothing to show with no tabs");
    }

    /// A session saved from the editor reaches the list, so the next frame
    /// draws it.
    #[test]
    fn a_saved_session_appears_in_the_sidebar() {
        use super::*;
        let (mut app, _dir) = test_app();
        assert!(app.store.sessions.is_empty());
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.name = "kylin".into();
        session.host = "192.0.2.10".into();
        session.password = zeroize::Zeroizing::new("test-password".to_string());
        app.store.sessions.push(session);
        assert_eq!(app.store.sessions.len(), 1);
        assert!(app.store.sessions_writable(), "a fresh store is writable");
    }

    /// A split tab has to draw every view beside or below its siblings, inside
    /// the room the tab was given. The rects are taken from the terminals the
    /// views actually painted into, so a layout that stacks a header beside its
    /// own grid or lets one view cover another shows up here.
    #[test]
    fn a_split_tab_draws_every_view_inside_its_own_half() {
        use super::*;
        use eframe::App as _;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        app.store.config.show_sidebar = false;
        app.store.config.show_statusbar = false;
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        // Two views: one on each side of a vertical divider.
        app.split_tab(0, false);
        assert_eq!(app.tabs[0].panes.len(), 2);
        let mut frame = eframe::Frame::_new_kittest();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 760.0));
        let mut sizes = Vec::new();
        for index in 0..4 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(index as f64 / 10.0),
                    ..Default::default()
                },
                |ui| {
                    app.logic(ui.ctx(), &mut frame);
                    app.ui(ui, &mut frame);
                },
            );
            output.textures_delta.clear();
            sizes = app.tabs[0]
                .panes
                .iter()
                .map(|pane| pane.emu.lock().unwrap().size())
                .collect();
        }
        // Both views are laid out and neither is squeezed to nothing: a tab
        // that failed to split would leave one view at its configured size and
        // the other at a handful of columns.
        for (rows, cols) in &sizes {
            assert!(*rows >= 4, "a view has no rows: {sizes:?}");
            assert!(*cols >= 20, "a view has no columns: {sizes:?}");
        }
        // Side by side, each view gets about half the width of the tab.
        assert!(
            (sizes[0].1 as i32 - sizes[1].1 as i32).abs() <= 6,
            "a vertical split must halve the width: {sizes:?}"
        );
        assert_eq!(
            sizes[0].0, sizes[1].0,
            "a vertical split must not change the height: {sizes:?}"
        );
    }

    /// A stacked split halves the height instead, and leaves the width alone.
    #[test]
    fn a_stacked_split_draws_its_views_one_above_the_other() {
        use super::*;
        use eframe::App as _;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        app.store.config.show_sidebar = false;
        app.store.config.show_statusbar = false;
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        app.split_tab(0, true);
        let mut frame = eframe::Frame::_new_kittest();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 760.0));
        let mut sizes = Vec::new();
        for index in 0..4 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(index as f64 / 10.0),
                    ..Default::default()
                },
                |ui| {
                    app.logic(ui.ctx(), &mut frame);
                    app.ui(ui, &mut frame);
                },
            );
            output.textures_delta.clear();
            sizes = app.tabs[0]
                .panes
                .iter()
                .map(|pane| pane.emu.lock().unwrap().size())
                .collect();
        }
        for (rows, cols) in &sizes {
            assert!(*rows >= 4, "a view has no rows: {sizes:?}");
            assert!(
                *cols >= 40,
                "a stacked view should keep the full width: {sizes:?}"
            );
        }
        assert_eq!(
            sizes[0].1, sizes[1].1,
            "a stacked split must not change the width: {sizes:?}"
        );
        assert!(
            (sizes[0].0 as i32 - sizes[1].0 as i32).abs() <= 6,
            "a stacked split must halve the height: {sizes:?}"
        );
    }

    /// Closing a view in the middle must leave a tree that still draws every
    /// survivor exactly once. `remove_pane` uses `swap_remove`, which moves the
    /// last view into the hole, so both the pane numbers and the split numbers
    /// have to be rewritten together.
    #[test]
    fn closing_a_middle_view_leaves_every_survivor_drawable() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        for _ in 0..4 {
            app.split_tab(0, false);
        }
        let before: Vec<u64> = app.tabs[0].panes.iter().map(|pane| pane.uid).collect();
        app.close_view(0, 1, false);
        let tab = &app.tabs[0];
        assert_eq!(tab.panes.len(), 4);

        let mut drawn = Vec::new();
        let mut stack = vec![tab.root];
        while let Some(node) = stack.pop() {
            match node {
                Node::Pane(index) => drawn.push(index),
                Node::Split(index) => {
                    stack.push(tab.splits[index].second);
                    stack.push(tab.splits[index].first);
                }
            }
        }
        drawn.sort_unstable();
        assert_eq!(drawn, vec![0, 1, 2, 3], "every survivor must appear once");
        // Splits referenced by the tree must all exist, and no split may point
        // at a view that is not there.
        for split in &tab.splits {
            for node in [split.first, split.second] {
                match node {
                    Node::Pane(index) => assert!(index < tab.panes.len()),
                    Node::Split(index) => assert!(index < tab.splits.len()),
                }
            }
        }
        // Only the closed view's uid is gone; the others kept their identity.
        let after: Vec<u64> = tab.panes.iter().map(|pane| pane.uid).collect();
        let removed = before[1];
        assert!(!after.contains(&removed), "the closed view is still there");
        for uid in before.iter().filter(|uid| **uid != removed) {
            assert!(after.contains(uid), "view {uid} was lost");
        }
    }

    /// Whatever order the user closes views in, the tree has to stay a tree:
    /// every view drawn exactly once, and no node pointing outside its table.
    #[test]
    fn every_closing_order_keeps_the_split_tree_well_formed() {
        use super::*;
        for split_at in 0..6usize {
            for close_at in 0..6usize {
                let (mut app, _dir) = test_app();
                let mut seeded = app.store.config.new_session(Protocol::Ssh);
                seeded.host = "10.0.0.1".into();
                app.new_tab(seeded);
                for _ in 0..5 {
                    app.split_tab(0, false);
                }
                if split_at != close_at {
                    // Close a view that is not the one holding the keyboard.
                    app.tabs[0].focused = split_at.min(5);
                    app.close_view(0, close_at.min(5), false);
                }
                let tab = &app.tabs[0];
                let mut seen = std::collections::HashSet::new();
                let mut stack = vec![tab.root];
                while let Some(node) = stack.pop() {
                    match node {
                        Node::Pane(index) => {
                            assert!(index < tab.panes.len(), "{split_at}/{close_at}");
                            assert!(seen.insert(index), "a view is drawn twice");
                        }
                        Node::Split(index) => {
                            assert!(index < tab.splits.len(), "{split_at}/{close_at}");
                            stack.push(tab.splits[index].second);
                            stack.push(tab.splits[index].first);
                        }
                    }
                }
                assert_eq!(
                    seen.len(),
                    tab.panes.len(),
                    "views {split_at}/{close_at} missing from the layout"
                );
                assert!(tab.focused < tab.panes.len());
            }
        }
    }

    /// Broadcast input must reach the other views' shells, and only theirs:
    /// with it off nothing is repeated, and with it on the view that was typed
    /// into does not get the bytes twice.
    #[test]
    fn broadcast_input_repeats_a_keystroke_in_the_other_views_once() {
        use super::*;
        use crate::ssh::client::TermInput;
        use eframe::App as _;

        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        app.store.config.show_sidebar = false;
        app.store.config.show_statusbar = false;
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        app.split_tab(0, false);
        app.split_tab(0, false);
        app.tabs[0].focused = 0;

        // Three shells that record what they are sent.
        let mut rx = Vec::new();
        for pane in 0..3 {
            let (handle, receiver) = crate::ssh::client::TerminalHandle::test_channel();
            *app.tabs[0].panes[pane].backend.lock().unwrap() = Some(Backend::Ssh(handle));
            rx.push(receiver);
        }
        let typed = |ch: &str| vec![egui::Event::Text(ch.to_string())];
        let mut frame = eframe::Frame::_new_kittest();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 760.0));
        let run = |app: &mut App, frame: &mut eframe::Frame, events: Vec<egui::Event>| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    app.logic(ui.ctx(), frame);
                    app.ui(ui, frame);
                },
            );
            output.textures_delta.clear();
        };
        // Settle the layout so the focused view really holds the keyboard.
        run(&mut app, &mut frame, vec![]);
        run(&mut app, &mut frame, vec![]);
        for receiver in &mut rx {
            while receiver.try_recv().is_ok() {}
        }
        // Focus view 0 by hand: a click would need a real pointer position.
        app.tabs[0].panes[0].view.want_focus = true;

        // Broadcast off: only the typed-into view hears about it.
        app.tabs[0].broadcast = false;
        run(&mut app, &mut frame, typed("a"));
        let mut heard = Vec::new();
        for receiver in &mut rx {
            let mut bytes = Vec::new();
            while let Ok(TermInput::Data(data)) = receiver.try_recv() {
                bytes.extend(data);
            }
            heard.push(bytes);
        }
        assert!(
            !heard.iter().all(|bytes| bytes.is_empty()),
            "the focused view must receive what was typed"
        );
        assert_eq!(
            heard.iter().filter(|bytes| !bytes.is_empty()).count(),
            1,
            "with broadcast off exactly one view may hear the keys: {heard:?}"
        );

        // Broadcast on: every view hears them, and the typed-into view once.
        app.tabs[0].broadcast = true;
        run(&mut app, &mut frame, typed("b"));
        let mut heard = Vec::new();
        for receiver in &mut rx {
            let mut bytes = Vec::new();
            while let Ok(TermInput::Data(data)) = receiver.try_recv() {
                bytes.extend(data);
            }
            heard.push(bytes);
        }
        assert!(
            heard.iter().all(|bytes| bytes == b"b"),
            "every view gets exactly one copy: {heard:?}"
        );
    }

    /// The find bar has to find what is on screen and put the terminal back
    /// where it was when it closes.
    #[test]
    fn the_find_bar_finds_text_and_closes_back_to_the_terminal() {
        use super::*;
        use eframe::App as _;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        // A screen with something to look for.
        app.tabs[0].panes[0]
            .emu
            .lock()
            .unwrap()
            .feed(b"one marker here\r\ntwo\r\nthree marker here\r\n");
        let mut frame = eframe::Frame::_new_kittest();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 760.0));
        let run = |app: &mut App, frame: &mut eframe::Frame, events: Vec<egui::Event>| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    app.logic(ui.ctx(), frame);
                    app.ui(ui, frame);
                },
            );
            output.textures_delta.clear();
        };

        app.toggle_find();
        assert!(app.tabs[0].find.is_some(), "the bar did not open");
        // Type a needle through the bar's own state, then let a frame draw it.
        app.tabs[0].find.as_mut().unwrap().needle = "marker".into();
        run(&mut app, &mut frame, vec![]);
        let find = app.tabs[0].find.as_ref().unwrap();
        assert_eq!(find.hits.len(), 2, "the bar found the wrong number of hits");

        // Output that arrives while the bar is open must not leave a stale
        // hit list behind.
        app.tabs[0].panes[0]
            .emu
            .lock()
            .unwrap()
            .feed(b"four marker here\r\n");
        app.tabs[0].find.as_mut().unwrap().scanned =
            std::time::Instant::now() - std::time::Duration::from_secs(1);
        run(&mut app, &mut frame, vec![]);
        assert_eq!(
            app.tabs[0].find.as_ref().unwrap().hits.len(),
            3,
            "new output was not searched"
        );

        // Stepping moves to the other match and stays inside the list.
        run(&mut app, &mut frame, vec![]);
        let before = app.tabs[0].find.as_ref().unwrap().current;
        {
            let emu = app.tabs[0].panes[0].emu.clone();
            let find = app.tabs[0].find.as_mut().unwrap();
            find.step(&mut emu.lock().unwrap(), true);
        }
        assert_ne!(
            before,
            app.tabs[0].find.as_ref().unwrap().current,
            "stepping did not move"
        );
        let selected = app.tabs[0].find.as_ref().unwrap().current_absolute;
        // A later output burst refreshes the hit list but must not drag the
        // user back to the newest match.
        app.tabs[0].panes[0]
            .emu
            .lock()
            .unwrap()
            .feed(b"five marker here\r\n");
        app.tabs[0].find.as_mut().unwrap().scanned =
            std::time::Instant::now() - std::time::Duration::from_secs(1);
        run(&mut app, &mut frame, vec![]);
        let find = app.tabs[0].find.as_ref().unwrap();
        assert_eq!(find.hits.len(), 4, "the fifth match was not found");
        assert_eq!(
            find.current_absolute, selected,
            "the selected hit drifted to another line"
        );

        // Closing hands the keyboard back to the grid.
        app.toggle_find();
        assert!(app.tabs[0].find.is_none());
        run(&mut app, &mut frame, vec![]);
        assert!(
            app.tabs[0].panes[0].view.want_focus
                || app.tabs[0].panes[0].emu.lock().unwrap().size().0 > 0,
            "the terminal did not come back after the bar closed"
        );
    }

    /// Shortcuts that act on "the tab on screen" must survive a window with no
    /// tab in it: Ctrl+Shift+X on a fresh start used to index straight into an
    /// empty vector.
    #[test]
    fn commands_that_need_a_tab_do_nothing_without_one() {
        let (mut app, _dir) = test_app();
        assert!(app.tabs.is_empty());
        // None of these may panic on an empty window.
        app.close_focused_view();
        app.toggle_find();
        app.reconnect_active();
        app.close_active_tab();
        app.toggle_browser();
        app.cycle_view(1);
        app.restart_tab(0);
        assert!(app.tabs.is_empty(), "a command invented a tab");
        assert!(app.confirm_close.is_none());
    }

    /// A split squeezed below twice the minimum width must lay out, not panic.
    /// `f32::clamp` panics when the floor it is given is above the ceiling,
    /// which is what a fixed 80 pt floor did in a narrow nested split.
    #[test]
    fn a_split_in_a_narrow_window_still_lays_out() {
        use super::*;
        use eframe::App as _;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        // Three levels of splits, then a window too small to give each half
        // 80 pt.
        app.split_tab(0, false);
        app.split_tab(0, false);
        app.split_tab(0, true);
        let mut frame = eframe::Frame::_new_kittest();
        for width in [760.0f32, 500.0, 320.0, 240.0] {
            for index in 0..3 {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 420.0),
                        )),
                        time: Some(index as f64 / 10.0),
                        ..Default::default()
                    },
                    |ui| {
                        app.logic(ui.ctx(), &mut frame);
                        app.ui(ui, &mut frame);
                    },
                );
                output.textures_delta.clear();
            }
            assert_eq!(app.tabs[0].panes.len(), 4, "views were lost at {width}px");
        }
    }

    /// The copied `ssh` line must not be a way to run something else: a host
    /// that arrives from `--host` is a user-supplied string.
    #[test]
    fn a_copied_connection_quotes_every_field() {
        use super::*;
        let mut session = Session::new(Protocol::Ssh);
        session.username = "deploy".into();
        session.host = "example.com".into();
        assert_eq!(
            connection_string(&session).unwrap(),
            "ssh deploy@example.com",
            "a plain target gains no quotes"
        );

        session.host = "evil; rm -rf ~".into();
        let line = connection_string(&session).unwrap();
        assert!(
            line.contains("'deploy@evil; rm -rf ~'"),
            "the target must be quoted: {line}"
        );
        assert!(
            !line.contains("; rm -rf ~ ") && line.matches(';').count() == 1 && line.contains('\''),
            "an unquoted metacharacter could run: {line}"
        );

        session.username.clear();
        session.host = "my host".into();
        assert_eq!(
            connection_string(&session).unwrap(),
            "ssh 'my host'",
            "a bare host with a space is quoted too"
        );
    }

    /// A tab `restore` drops must not shift the recovery "was connected" flags
    /// onto its neighbours.
    ///
    /// The layout can hold a remote tab with no host (older builds wrote
    /// them); `restore` drops it. If the reconnect loop addressed tabs by
    /// position it would then reconnect the tab after the hole with the hole's
    /// flag - dialling a session the user never had open, from a snapshot that
    /// said so.
    #[test]
    fn a_dropped_tab_does_not_shift_the_recovery_flags() {
        use super::*;
        use crate::session_state::{PaneState, TabState, WindowState};
        let (mut app, _dir) = test_app();
        let mut good = app.store.config.new_session(Protocol::Ssh);
        good.host = "10.0.0.9".into();

        let landed = app.restore(WindowState {
            active: 0,
            tabs: vec![
                // Unusable: a remote session with no host.
                TabState::default(),
                TabState {
                    session: good.clone(),
                    panes: vec![PaneState::default()],
                    focused: 0,
                    title: None,
                    show_browser: false,
                    show_sidebar: true,
                },
            ],
        });
        assert_eq!(
            landed,
            vec![None, Some(0)],
            "the hole is recorded, not skipped"
        );
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].session.host, "10.0.0.9");
    }

    /// Recovery keeps the recorded active tab through a gap in the layout and
    /// distinguishes tabs left idle from reconnects that were started.
    #[test]
    fn recovering_selects_the_same_tab_the_file_named() {
        use super::*;
        use crate::recovery::{RecoveryFile, RecoveryTab};
        use crate::session_state::{PaneState, TabState};
        let (mut app, _dir) = test_app();
        app.ctx = None; // A reconnect with credentials cannot dispatch in this fixture.

        let mut first = app.store.config.new_session(Protocol::Ssh);
        first.host = "10.0.0.1".into();
        let mut second = app.store.config.new_session(Protocol::Ssh);
        second.host = "10.0.0.2".into();
        second.password = zeroize::Zeroizing::new("fixture".to_string());
        let tab = |session, title: &str| RecoveryTab {
            live: true,
            state: TabState {
                session,
                panes: vec![PaneState::default()],
                focused: 0,
                title: Some(title.into()),
                show_browser: false,
                show_sidebar: true,
            },
        };

        let path = "/tmp/test reports/stall.txt";
        app.restore_recovery(RecoveryFile {
            active: 2,
            report: Some(path.into()),
            tabs: vec![
                tab(first, "a"),
                RecoveryTab {
                    live: false,
                    state: TabState::default(),
                },
                tab(second, "c"),
            ],
            ..Default::default()
        });

        assert_eq!(app.tabs[app.active].session.host, "10.0.0.2");
        let notice = app.recovery_notice.as_ref().unwrap();
        assert_eq!(notice.attempted, 0);
        assert_eq!(notice.no_password, 1);
        assert_eq!(notice.unrestored, 1);
        assert_eq!(notice.not_started, 1);
        assert_eq!(notice.report.as_deref(), Some(path));
    }

    /// A recovery file written before the keepalive migration can still carry
    /// the old interval. Its restored sessions must obey the new "zero means
    /// probe forever" rule too.
    #[test]
    fn recovery_migrates_an_old_zero_keepalive() {
        use super::*;
        use crate::recovery::{RecoveryFile, RecoveryTab};
        use crate::session_state::{PaneState, TabState};
        let (mut app, _dir) = test_app();
        app.ctx = None;
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        session.legacy_keepalive = Some(0);
        session.keepalive_max = 20;
        app.restore_recovery(RecoveryFile {
            tabs: vec![RecoveryTab {
                live: false,
                state: TabState {
                    session,
                    panes: vec![PaneState::default()],
                    ..Default::default()
                },
            }],
            ..Default::default()
        });
        assert_eq!(app.tabs[0].session.keepalive_max(), 0);
    }

    #[test]
    fn recovery_banner_can_be_dismissed_with_the_keyboard() {
        use super::*;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        app.recovery_notice = Some(RecoveryNotice {
            report: Some(format!("/tmp/{}/stall.txt", "nested/".repeat(30))),
            ..Default::default()
        });
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(360.0, 300.0));
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let dismiss = app.recovery_notice.as_ref().unwrap().show(ui);
                assert!(screen.contains_rect(dismiss.rect));
                assert!(
                    ui.available_height() >= 180.0,
                    "the banner should stay compact"
                );
                dismiss.request_focus();
            },
        )
        .textures_delta
        .clear();
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| app.show_recovery_banner(ui),
        )
        .textures_delta
        .clear();
        assert!(app.recovery_notice.is_none());
    }

    /// A restored local tab must connect to the shell that survived the
    /// restart, not to a fresh one. The saved pane id is the only link.
    #[test]
    fn a_restored_local_tab_keeps_its_daemon_id() {
        use super::*;
        use crate::session_state::{PaneState, TabState, WindowState};
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Local);
        session.name = "local".into();
        session.local_shell = "/bin/sh".into();
        app.restore(WindowState {
            active: 0,
            tabs: vec![TabState {
                session,
                panes: vec![PaneState {
                    daemon_id: "saved-shell".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        });
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].panes[0].daemon_id, "saved-shell");
        assert!(
            app.tabs[0].panes[0].backend.lock().unwrap().is_none(),
            "restoring must not start the shell by itself"
        );
    }

    /// Restoring puts the tabs back but dials nothing: every view comes up
    /// idle, so opening the program never starts eight SSH handshakes.
    #[test]
    fn restored_tabs_come_back_idle_and_keep_their_split() {
        use super::*;
        use crate::session_state::{PaneState, TabState, WindowState};
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.name = "prod".into();
        session.host = "10.0.0.7".into();
        let state = WindowState {
            active: 0,
            tabs: vec![
                TabState {
                    session,
                    panes: vec![PaneState::default(), PaneState::default()],
                    focused: 1,
                    title: Some("logs".into()),
                    show_browser: true,
                    show_sidebar: true,
                },
                // A second tab that is a real session too: a default
                // `Session` has no host and is now dropped by the restore,
                // which is the behaviour the next test covers.
                {
                    let mut second = TabState::default();
                    second.session.host = "10.0.0.8".into();
                    second
                },
            ],
        };
        let _ = app.restore(state);
        assert_eq!(app.tabs.len(), 2, "both tabs came back");
        let tab = &app.tabs[0];
        assert_eq!(tab.title(), "logs", "the rename survived");
        // The panel the tab had open is remembered, but not opened yet: a
        // restored tab is idle, and an empty file browser beside an empty
        // terminal is not what the user left.
        assert!(tab.wants_browser, "the panel preference was lost");
        assert!(!tab.show_browser, "an idle tab opened its panel");
        assert_eq!(tab.panes.len(), 2, "the split survived");
        assert_eq!(tab.focused, 1);
        // Nothing connected: no backend, and the status says why it is blank.
        for pane in &tab.panes {
            assert!(
                pane.backend.lock().unwrap().is_none(),
                "a restored view must not hold a shell"
            );
            assert!(
                matches!(*pane.status.lock().unwrap(), Status::Idle),
                "a restored view must be idle"
            );
            assert!(!pane.wants_shell, "nothing may be queued to connect");
        }
        assert!(!tab.is_live(), "an idle tab is not a live one");
    }

    /// A tab that comes back with three views or more must come back as a tree
    /// that draws all of them. Rebuilding the splits by hand put every one at
    /// `first = Pane(0)`, which orphaned the middle views.
    /// The send bar puts a command into the shells it was aimed at, and only
    /// those: "current tab" must never reach a second shell.
    #[test]
    fn the_send_bar_delivers_to_the_tabs_it_was_aimed_at() {
        use super::*;
        use crate::ssh::client::TermInput;
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        let mut rx = Vec::new();
        for index in 0..2 {
            let (handle, receiver) = crate::ssh::client::TerminalHandle::test_channel();
            *app.tabs[index].pane().backend.lock().unwrap() = Some(Backend::Ssh(handle));
            *app.tabs[index].pane().status.lock().unwrap() = Status::Running;
            rx.push(receiver);
        }

        // Current tab only. The bar queues; draining the queue is what writes,
        // and the delay between commands is part of what is being tested.
        app.active = 1;
        app.send_bar = Some(send_bar::SendBar {
            text: "uptime\n\ndf -h\n".into(),
            // Deliberately not the default, to prove the field is read.
            target: send_bar::Target::Active,
            delay_ms: 0,
            ..Default::default()
        });
        app.deliver_send_bar();
        let heard = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<TermInput>| {
            let mut out = String::new();
            while let Ok(TermInput::Data(data)) = rx.try_recv() {
                out.push_str(&String::from_utf8_lossy(&data));
            }
            out
        };
        // The first command went out with `deliver_send_bar`; the rest are due.
        let first = heard(&mut rx[1]);
        assert_eq!(first, "uptime\r", "the first command goes immediately");
        while !app.send_queue.is_empty() {
            app.send_due = Some(std::time::Instant::now());
            app.pump_send_queue();
        }
        assert_eq!(heard(&mut rx[1]), "df -h\r", "the second follows");
        assert!(
            heard(&mut rx[0]).is_empty(),
            "the tab that was not aimed at must stay quiet"
        );

        // Every live tab.
        app.send_bar = Some(send_bar::SendBar {
            text: "whoami".into(),
            target: send_bar::Target::AllLive,
            delay_ms: 0,
            ..Default::default()
        });
        app.deliver_send_bar();
        assert_eq!(heard(&mut rx[0]), "whoami\r");
        assert_eq!(heard(&mut rx[1]), "whoami\r");
    }

    /// A tab with no connection is not "live", so a send to every tab must not
    /// count it.
    #[test]
    fn the_send_bar_skips_tabs_that_are_not_connected() {
        use super::*;
        use crate::ssh::client::TermInput;
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        let (handle, mut rx) = crate::ssh::client::TerminalHandle::test_channel();
        *app.tabs[0].pane().backend.lock().unwrap() = Some(Backend::Ssh(handle));
        *app.tabs[0].pane().status.lock().unwrap() = Status::Running;
        // Tab 1 stays Connecting, which is not live.
        app.send_bar = Some(send_bar::SendBar {
            text: "ls".into(),
            target: send_bar::Target::AllLive,
            ..Default::default()
        });
        app.deliver_send_bar();
        assert!(matches!(rx.try_recv(), Ok(TermInput::Data(_))));
        assert!(rx.try_recv().is_err(), "only the live tab was sent to");
    }

    /// The delay is the point of the setting: a second command must wait for
    /// it rather than arriving on the same keystroke as the first.
    #[test]
    fn the_send_bar_waits_out_its_delay_between_commands() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        let (handle, mut rx) = crate::ssh::client::TerminalHandle::test_channel();
        *app.tabs[0].pane().backend.lock().unwrap() = Some(Backend::Ssh(handle));
        *app.tabs[0].pane().status.lock().unwrap() = Status::Running;
        app.send_bar = Some(send_bar::SendBar {
            text: "one\ntwo".into(),
            target: send_bar::Target::Active,
            delay_ms: 5_000,
            ..Default::default()
        });
        app.deliver_send_bar();
        // The first is out immediately.
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::ssh::client::TermInput::Data(_))
        ));
        assert!(
            rx.try_recv().is_err(),
            "the second must wait for the delay, not follow at once"
        );
        // Looking again before the delay is up still sends nothing.
        app.pump_send_queue();
        assert!(rx.try_recv().is_err(), "the delay was not respected");
        assert_eq!(
            app.send_queue.len(),
            1,
            "the second command is still queued"
        );
    }

    /// A split's direction is read from the tree, not from a position.
    ///
    /// `split_is_stacked` used to read `splits[pane - 1]`, which only holds
    /// while `insert_split` is still appending in order. Nested splits put the
    /// parent of a leaf anywhere in the vector, so the positional read reported
    /// the wrong orientation as soon as a split was inserted *inside* an
    /// existing one - and `remove_pane`'s `swap_remove` then moved a third
    /// split under the index the read looked at, changing `window.toml` for
    /// every view past the hole.
    #[test]
    fn a_split_reads_its_direction_from_the_tree_not_the_index() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.4".into();
        app.new_tab(seeded);
        let tab = &mut app.tabs[0];
        for _ in 0..3 {
            let uid = app.uid + 1;
            app.uid = uid;
            let session = tab.session.clone();
            let scrollback = app.store.config.scrollback;
            tab.panes.push(Pane::new(
                uid,
                &session,
                scrollback,
                &app.palette,
                app.history.clone(),
                app.store.config.history_suggest,
            ));
        }
        // 0 beside 1, then 2 stacked under 1, then 3 beside 2:
        //
        //     Split(0)[ 0 , Split(1)[ 1 , Split(2)[ 2 , 3 ] ] ]
        //                flat            stacked        flat
        //
        // View 1's parent is `splits[1]` and view 2's is `splits[2]`. The old
        // positional read asked for `splits[0]` and `splits[1]`: it reported a
        // stacked view as flat and a flat one as stacked.
        tab.insert_split(0, 1, false, 100);
        tab.insert_split(1, 2, true, 101);
        tab.insert_split(2, 3, false, 102);
        assert!(!split_is_stacked(&tab.splits, 0), "0 opened flat beside 1");
        assert!(split_is_stacked(&tab.splits, 1), "1 heads a stacked split");
        assert!(!split_is_stacked(&tab.splits, 2), "2 is beside 3");
        assert!(!split_is_stacked(&tab.splits, 3), "3 sits beside 2");

        // Closing the leftmost view re-parents the middle branch and
        // `swap_remove` moves the last split into the hole. The surviving
        // views keep their own orientations.
        assert!(tab.remove_pane(0), "four views can lose one");
        assert_eq!(tab.panes.len(), 3);
        assert!(
            split_is_stacked(&tab.splits, 0),
            "the old view 1 is still stacked"
        );
        assert!(
            !split_is_stacked(&tab.splits, 1),
            "the old view 2 is still flat"
        );
        assert!(
            !split_is_stacked(&tab.splits, 2),
            "the old view 3 is still flat"
        );
    }

    /// The saved active index counts the same tabs the saved list keeps.
    ///
    /// The list drops JumpServer tabs and remote tabs with no host; when the
    /// active index was computed with a narrower filter, a tab sitting after
    /// one of those came back one place too far and the keyboard landed on a
    /// neighbouring session.
    #[test]
    fn the_saved_active_index_skips_only_what_the_save_skips() {
        use super::*;
        let (mut app, _dir) = test_app();
        // [0] a hostless remote tab: not saved.
        let mut hostless = app.store.config.new_session(Protocol::Ssh);
        hostless.host.clear();
        app.new_tab(hostless);
        // [1] a real session: saved.
        let mut first = app.store.config.new_session(Protocol::Ssh);
        first.host = "10.0.0.1".into();
        app.new_tab(first);
        // [2] the active tab: saved, and the second one in the saved list.
        let mut active = app.store.config.new_session(Protocol::Ssh);
        active.host = "10.0.0.3".into();
        app.new_tab(active);
        // [3] a session after the active one, so the clamp cannot hide an
        // over-count: with the active tab last, `tabs.len() - 1` happens to be
        // the right answer for both the correct and the drifting filter.
        let mut last = app.store.config.new_session(Protocol::Ssh);
        last.host = "10.0.0.4".into();
        app.new_tab(last);
        app.active = 2;

        let state = app.window_state();
        assert_eq!(state.tabs.len(), 3, "the hostless tab is not saved");
        assert_eq!(
            state.active, 1,
            "the active tab is the second saved one; counting the hostless tab \
             as if it were saved points the keyboard at the wrong session"
        );
        assert_eq!(state.tabs[state.active].session.host, "10.0.0.3");
    }

    /// A JumpServer tab is dropped from both the list and the index that counts
    /// into it, with the same arithmetic.
    #[test]
    fn a_gateway_tab_does_not_shift_the_saved_active_index() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut gateway = app.store.config.new_session(Protocol::Ssh);
        gateway.host = "10.0.0.2".into();
        gateway.jumpserver = true;
        app.new_tab(gateway);
        let mut first = app.store.config.new_session(Protocol::Ssh);
        first.host = "10.0.0.1".into();
        app.new_tab(first);
        let mut active = app.store.config.new_session(Protocol::Ssh);
        active.host = "10.0.0.3".into();
        app.new_tab(active);
        let mut last = app.store.config.new_session(Protocol::Ssh);
        last.host = "10.0.0.4".into();
        app.new_tab(last);
        app.active = 2;

        let state = app.window_state();
        assert_eq!(state.tabs.len(), 3);
        assert_eq!(state.active, 1);
        assert_eq!(state.tabs[state.active].session.host, "10.0.0.3");
    }

    /// A duplicate is a new bookmark with an identity of its own.
    ///
    /// Cloning kept the id, so for the rest of the run the copy and the
    /// original were the same record to `password_slot` and the editor - a
    /// password typed for the copy could be written into the original - and the
    /// next load silently re-ided one of them, changing the relation across a
    /// restart.
    #[test]
    fn a_duplicated_bookmark_gets_a_new_identity() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut original = app.store.config.new_session(Protocol::Ssh);
        original.host = "10.0.0.9".into();
        original.name = "prod".into();
        original.password = zeroize::Zeroizing::new("original-secret".to_string());
        app.store.sessions.push(original.clone());

        app.apply_sidebar_actions(super::super::sidebar::Actions {
            duplicate: Some(0),
            ..Default::default()
        });
        assert_eq!(app.store.sessions.len(), 2);
        let copy = &app.store.sessions[1];
        assert_ne!(
            copy.id, original.id,
            "a copy that shares an id is the same bookmark as far as the store \
             is concerned"
        );
        assert_ne!(copy.name, original.name);

        // The two slots are distinct, so a password written for the copy cannot
        // land on the original.
        assert_eq!(app.store.password_slot(copy), Some(1));
        assert_eq!(app.store.password_slot(&original), Some(0));
    }

    #[test]
    fn a_restored_tab_with_many_views_draws_every_one() {
        use super::*;
        use crate::session_state::{PaneState, TabState, WindowState};
        for count in 2..=5usize {
            let (mut app, _dir) = test_app();
            let mut seeded = app.store.config.new_session(Protocol::Ssh);
            seeded.host = "10.0.0.5".into();
            let _ = app.restore(WindowState {
                active: 0,
                tabs: vec![TabState {
                    session: seeded,
                    panes: (0..count).map(|_| PaneState::default()).collect(),
                    focused: count - 1,
                    title: None,
                    show_browser: false,
                    show_sidebar: true,
                }],
            });
            let tab = &app.tabs[0];
            assert_eq!(tab.panes.len(), count, "{count} views came back");
            assert_eq!(tab.focused, count - 1, "{count} views keep the focus");
            // Walk the tree and count the leaves: every view must be reachable.
            let mut seen = std::collections::HashSet::new();
            let mut stack = vec![tab.root];
            while let Some(node) = stack.pop() {
                match node {
                    Node::Pane(index) => {
                        assert!(index < tab.panes.len(), "{count} views: out of range");
                        assert!(seen.insert(index), "{count} views: a view is drawn twice");
                    }
                    Node::Split(index) => {
                        assert!(index < tab.splits.len(), "{count} views: bad split");
                        stack.push(tab.splits[index].second);
                        stack.push(tab.splits[index].first);
                    }
                }
            }
            assert_eq!(
                seen.len(),
                count,
                "{count} views restored, only {} drawn",
                seen.len()
            );
        }
    }

    /// A layout file is plain text and can be hand-edited or truncated, so the
    /// number of views it asks for is capped rather than trusted: every extra
    /// view is a shell and an emulator before the first frame is drawn.
    #[test]
    fn a_layout_cannot_ask_for_more_views_than_the_cap() {
        use super::*;
        use crate::session_state::{PaneState, TabState, WindowState};
        let (mut app, _dir) = test_app();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.6".into();
        let _ = app.restore(WindowState {
            active: 0,
            tabs: vec![TabState {
                session: seeded,
                panes: (0..200).map(|_| PaneState::default()).collect(),
                focused: 199,
                title: None,
                show_browser: false,
                show_sidebar: true,
            }],
        });
        let tab = &app.tabs[0];
        assert_eq!(tab.panes.len(), MOST_VIEWS, "the cap was not applied");
        assert!(tab.focused < tab.panes.len(), "focus points past the views");
        // The tree still has to be whole: one leaf per view, none twice.
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![tab.root];
        while let Some(node) = stack.pop() {
            match node {
                Node::Pane(index) => {
                    assert!(index < tab.panes.len(), "out of range");
                    assert!(seen.insert(index), "a view is drawn twice");
                }
                Node::Split(index) => {
                    assert!(index < tab.splits.len(), "bad split");
                    stack.push(tab.splits[index].second);
                    stack.push(tab.splits[index].first);
                }
            }
        }
        assert_eq!(seen.len(), MOST_VIEWS, "a view was orphaned");
    }

    /// A terminal is the program most likely to be killed rather than quit, so
    /// the layout is written while it runs: an unchanged window writes nothing,
    /// and a changed one is on disk within the autosave interval.
    #[test]
    fn the_layout_is_autosaved_while_the_window_is_open() {
        use super::*;
        let (mut app, dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);

        let path = dir.path().join("window.toml");
        // The first call has nothing saved yet, so it writes.
        app.layout_saved = None;
        app.autosave_layout(&ctx);
        assert!(crate::persist::flush_path(
            &path,
            std::time::Duration::from_secs(10)
        ));
        assert!(path.exists(), "the first autosave did not write a layout");
        let first = std::fs::read(&path).unwrap();

        // The same window, called again immediately: the interval has not
        // elapsed, so nothing is written - and nothing is *changed*, which is
        // what would be visible to the user.
        app.autosave_layout(&ctx);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            first,
            "an idle window rewrote its layout"
        );

        // A new tab changes the signature, and the interval is forced past so
        // the write is not skipped for a timing reason.
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        app.layout_saved = Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
        app.autosave_layout(&ctx);
        assert!(crate::persist::flush_path(
            &path,
            std::time::Duration::from_secs(10)
        ));
        assert_ne!(
            std::fs::read(&path).unwrap(),
            first,
            "a new tab did not reach the layout file"
        );
    }

    #[test]
    fn hiding_the_dock_stops_follow_from_asking_for_frames() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "127.0.0.1".into();
        app.new_tab(session);
        let mut browser = Browser::new();
        browser.follow_cwd = true;
        app.tabs[0].browser = Some(browser);
        app.tabs[0].show_browser = false;
        app.tabs[0].panes[0].request_cwd_check();
        app.tabs[0].panes[0].force_probe = true;
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.tabs[0].panes[0].probe_rx = Some(rx);
        app.tabs[0].panes[0].probed_cwd = Some("/stale".into());

        app.follow_cwd_tick(0);
        assert!(app.tabs[0].panes[0].cwd_check.is_none());
        assert!(app.tabs[0].panes[0].probe_rx.is_none());
        assert!(!app.tabs[0].panes[0].force_probe);
        assert!(app.tabs[0].panes[0].probed_cwd.is_none());
        assert!(!app.background_work(), "a hidden dock kept the UI awake");
    }

    #[test]
    fn leaving_focus_mode_rechecks_follow() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "127.0.0.1".into();
        app.new_tab(session);
        app.tabs[0].show_browser = true;
        app.tabs[0].browser = Some(Browser::new());
        app.tabs[0].panes[0].follow_checked = true;
        app.toggle_focus_mode();
        app.toggle_focus_mode();
        assert!(
            !app.tabs[0].panes[0].follow_checked,
            "the restored dock did not re-run the initial follow check"
        );
    }

    #[test]
    fn output_repaint_coalesces_bursts_and_keeps_the_trailing_frame() {
        let gate = OutputRepaint::new();
        let start = std::time::Instant::now();
        assert_eq!(gate.delay_at(start), None, "the first chunk paints now");
        assert_eq!(
            gate.delay_at(start + std::time::Duration::from_millis(5)),
            Some(std::time::Duration::from_millis(28)),
            "a burst in the same interval waits for the next slot"
        );
        assert_eq!(
            gate.delay_at(start + std::time::Duration::from_millis(20)),
            Some(std::time::Duration::from_millis(13)),
            "later chunks keep the same trailing deadline"
        );
        assert_eq!(
            gate.delay_at(start + OUTPUT_REPAINT_INTERVAL),
            None,
            "the trailing frame runs once the interval expires"
        );
        assert_eq!(
            gate.delay_at(start + OUTPUT_REPAINT_INTERVAL + std::time::Duration::from_millis(4)),
            Some(std::time::Duration::from_millis(29))
        );
    }

    #[test]
    fn output_repaint_advances_the_slot_after_a_painted_frame() {
        let gate = OutputRepaint::new();
        let start = std::time::Instant::now();
        assert_eq!(gate.delay_at(start), None, "the first chunk paints now");
        assert_eq!(
            gate.delay_at(start + std::time::Duration::from_millis(5)),
            Some(std::time::Duration::from_millis(28))
        );
        // The trailing frame runs at 33 ms and paints queued output without
        // going through the gate. The next chunk must still wait for the next
        // 30 fps slot instead of immediately requesting another frame.
        gate.note_output_frame(start + OUTPUT_REPAINT_INTERVAL, true);
        assert_eq!(
            gate.delay_at(start + std::time::Duration::from_millis(37)),
            Some(std::time::Duration::from_millis(29)),
            "a chunk just after the trailing frame belongs to the next slot"
        );
    }

    #[test]
    fn output_repaint_compensates_for_egui_predicted_frame_time() {
        let ctx = Context::default();
        let gate = OutputRepaint::new();
        // egui starts with an immediate repaint outstanding; run until the
        // viewport is idle so the delayed callback is observable.
        for _ in 0..5 {
            let mut raw = egui::RawInput::default();
            raw.predicted_dt = 1.0 / 30.0;
            let mut output = ctx.run_ui(raw, |ui| {
                gate.observe_frame(ui.ctx());
            });
            output.textures_delta.clear();
            if !ctx.has_requested_repaint() {
                break;
            }
        }
        assert!(
            !ctx.has_requested_repaint(),
            "context did not become idle for the delay check"
        );
        let predicted = gate.state.lock().unwrap().predicted_dt;
        assert!(
            predicted > std::time::Duration::from_millis(20),
            "predicted_dt must be observed from egui"
        );
        let delays = Arc::new(Mutex::new(Vec::new()));
        let seen = delays.clone();
        ctx.set_request_repaint_callback(move |info| {
            seen.lock().unwrap().push(info.delay);
        });
        gate.state.lock().unwrap().next =
            Some(std::time::Instant::now() + std::time::Duration::from_millis(100));
        gate.request(&ctx);
        let delay = delays
            .lock()
            .unwrap()
            .last()
            .copied()
            .expect("request_repaint callback fired");
        // Without compensation egui would subtract the 33 ms predicted frame
        // time and wake after ~67 ms; compensating lands near the 100 ms slot.
        assert!(
            delay >= std::time::Duration::from_millis(80)
                && delay <= std::time::Duration::from_millis(120),
            "unexpected backend delay: {delay:?}"
        );
    }

    #[test]
    fn immediate_output_repaint_avoids_egui_double_pass() {
        let ctx = Context::default();
        let gate = OutputRepaint::new();
        for _ in 0..5 {
            let mut raw = egui::RawInput::default();
            raw.predicted_dt = 1.0 / 60.0;
            let mut output = ctx.run_ui(raw, |ui| {
                gate.observe_frame(ui.ctx());
            });
            output.textures_delta.clear();
            if !ctx.has_requested_repaint() {
                break;
            }
        }
        assert!(!ctx.has_requested_repaint());
        gate.request(&ctx);
        assert!(ctx.has_requested_repaint(), "output must schedule a frame");
        let mut raw = egui::RawInput::default();
        raw.predicted_dt = 1.0 / 60.0;
        let mut output = ctx.run_ui(raw, |_| {});
        output.textures_delta.clear();
        assert!(
            !ctx.has_requested_repaint(),
            "immediate output must not trigger egui's second paint pass"
        );
    }

    #[test]
    fn output_wake_does_not_steal_the_echo_reservation() {
        let gate = OutputRepaint::new();
        gate.note_input_sent();
        let start = std::time::Instant::now();
        assert!(gate.has_pending_input());
        assert_eq!(gate.delay_at(start), None, "the first output wakes now");
        assert!(
            gate.state.lock().unwrap().typed_pending,
            "a wake callback must not consume the echo reservation"
        );
        assert_eq!(gate.delay_at(start), None);
        assert!(gate.state.lock().unwrap().typed_pending);
        gate.note_output_frame(start, true);
        {
            let state = gate.state.lock().unwrap();
            assert!(
                !state.typed_pending,
                "the first visible frame consumes the immediate reservation"
            );
            assert!(
                state.echo_until.is_some(),
                "the full-channel drain grace remains active"
            );
        }
        assert_eq!(
            gate.delay_at(start + std::time::Duration::from_millis(5)),
            Some(std::time::Duration::from_millis(28)),
            "after that frame the next output slot is anchored normally"
        );
        gate.state.lock().unwrap().echo_until =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
        assert!(!gate.has_pending_input(), "the echo grace expires");
        assert!(!gate.state.lock().unwrap().typed_pending);
    }

    fn init_repaint_context(
        app: &mut super::App,
        predicted_dt: f32,
    ) -> (Context, Arc<Mutex<Vec<std::time::Duration>>>) {
        let ctx = Context::default();
        for _ in 0..5 {
            let mut raw = egui::RawInput::default();
            raw.predicted_dt = predicted_dt;
            let mut output = ctx.run_ui(raw, |ui| {
                app.output_repaint.observe_frame(ui.ctx());
            });
            output.textures_delta.clear();
            if !ctx.has_requested_repaint() {
                break;
            }
        }
        assert!(
            !ctx.has_requested_repaint(),
            "context did not become idle for repaint callback checks"
        );
        let delays = Arc::new(Mutex::new(Vec::new()));
        let seen = delays.clone();
        ctx.set_request_repaint_callback(move |info| {
            seen.lock().unwrap().push(info.delay);
        });
        app.ctx = Some(ctx.clone());
        (ctx, delays)
    }

    #[test]
    fn a_visible_pane_backlog_requests_a_follow_up_frame() {
        let (mut app, _dir) = test_app();
        app.new_tab(app.store.config.new_session(Protocol::Ssh));
        let (_ctx, delays) = init_repaint_context(&mut app, 1.0 / 60.0);
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        app.tabs[0].panes[0].term_rx = Some(rx);
        for i in 0..20 {
            tx.try_send(TermEvent::Data(format!("line-{i:02}\r\n").into_bytes()))
                .unwrap();
        }
        tx.try_send(TermEvent::Closed { exit: Some(0) }).unwrap();
        app.pump_term_output();
        let text = app.tabs[0].panes[0].emu.lock().unwrap().all_text();
        assert!(text.contains("line-15"), "the first frame drained 16 chunks");
        assert!(!text.contains("line-16"), "the rest wait for a follow-up frame");
        {
            let delays = delays.lock().unwrap();
            assert!(
                delays
                    .iter()
                    .any(|delay| *delay >= std::time::Duration::from_millis(15)
                        && *delay <= std::time::Duration::from_millis(50)),
                "the backlog must request a trailing frame, got {delays:?}"
            );
        }
        app.pump_term_output();
        let text = app.tabs[0].panes[0].emu.lock().unwrap().all_text();
        assert!(
            text.contains("line-19"),
            "the queued tail must be drained on the follow-up frame"
        );
        assert!(
            app.tabs[0].panes[0].term_rx.is_none(),
            "Closed behind the visible backlog must run on the follow-up frame"
        );
        assert!(matches!(
            *app.tabs[0].panes[0].status.lock().unwrap(),
            Status::Closed(Some(0))
        ));
    }

    #[test]
    fn exactly_sixteen_chunks_do_not_schedule_another_frame() {
        let (mut app, _dir) = test_app();
        app.new_tab(app.store.config.new_session(Protocol::Ssh));
        let (_ctx, delays) = init_repaint_context(&mut app, 1.0 / 60.0);
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        app.tabs[0].panes[0].term_rx = Some(rx);
        for _ in 0..16 {
            tx.try_send(TermEvent::Data(b"a".to_vec())).unwrap();
        }
        app.pump_term_output();
        assert!(
            app.tabs[0].panes[0]
                .emu
                .lock()
                .unwrap()
                .all_text()
                .contains("aaaaaaaaaaaaaaaa")
        );
        assert!(
            delays.lock().unwrap().is_empty(),
            "an exactly full cap with an empty channel is not a backlog: {:?}",
            delays.lock().unwrap()
        );
    }

    #[test]
    fn a_hidden_pane_backlog_runs_at_ten_hertz_until_closed() {
        let (mut app, _dir) = test_app();
        let mut hidden = app.store.config.new_session(Protocol::Ssh);
        hidden.host = "hidden.example".into();
        app.new_tab(hidden);
        let mut visible = app.store.config.new_session(Protocol::Ssh);
        visible.host = "visible.example".into();
        app.new_tab(visible);
        let (_ctx, delays) = init_repaint_context(&mut app, 1.0 / 60.0);
        let (tx, rx) = tokio::sync::mpsc::channel(80);
        app.tabs[0].panes[0].term_rx = Some(rx);
        for i in 0..70 {
            tx.try_send(TermEvent::Data(format!("{i:02}").into_bytes()))
                .unwrap();
        }
        tx.try_send(TermEvent::Closed { exit: Some(0) }).unwrap();

        app.last_hidden_pump = std::time::Instant::now() - std::time::Duration::from_millis(200);
        app.pump_term_output();
        assert!(
            app.tabs[0].panes[0].term_rx.is_some(),
            "the queued tail and Closed event are still pending after 64 chunks"
        );
        assert!(
            delays.lock().unwrap().iter().any(|delay| {
                *delay >= std::time::Duration::from_millis(80)
                    && *delay <= std::time::Duration::from_millis(120)
            }),
            "hidden backlog must ask for a ~100 ms compensated frame: {:?}",
            delays.lock().unwrap()
        );

        // A frame arrives early (half-way through the hidden interval). It must
        // not drain, and must keep the remaining delay scheduled.
        delays.lock().unwrap().clear();
        app.last_hidden_pump = std::time::Instant::now() - std::time::Duration::from_millis(50);
        app.pump_term_output();
        assert!(
            delays.lock().unwrap().iter().any(|delay| {
                *delay >= std::time::Duration::from_millis(30)
                    && *delay <= std::time::Duration::from_millis(70)
            }),
            "an early frame must reschedule the remaining hidden wait: {:?}",
            delays.lock().unwrap()
        );

        app.last_hidden_pump = std::time::Instant::now() - std::time::Duration::from_millis(200);
        app.pump_term_output();
        assert!(
            app.tabs[0].panes[0]
                .emu
                .lock()
                .unwrap()
                .all_text()
                .contains("69"),
            "the follow-up frame drains the rest of the backlog"
        );
        assert!(
            app.tabs[0].panes[0].term_rx.is_none(),
            "Closed behind the backlog runs on the follow-up frame"
        );
        assert!(matches!(
            *app.tabs[0].panes[0].status.lock().unwrap(),
            Status::Closed(Some(0))
        ));
    }

    #[test]
    fn typed_input_drains_a_queued_flood_and_survives_a_competing_wake() {
        let (mut app, _dir) = test_app();
        app.new_tab(app.store.config.new_session(Protocol::Ssh));
        let (_ctx, _delays) = init_repaint_context(&mut app, 1.0 / 60.0);
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        app.tabs[0].panes[0].term_rx = Some(rx);
        for i in 0..48 {
            tx.try_send(TermEvent::Data(format!("{i:02}").into_bytes()))
                .unwrap();
        }
        tx.try_send(TermEvent::Data(b"echo".to_vec())).unwrap();
        app.output_repaint.note_input_sent();
        // An unrelated streaming chunk wakes the repaint scheduler before the
        // frame runs; it must not consume the echo reservation.
        assert_eq!(
            app.output_repaint.delay_at(std::time::Instant::now()),
            None
        );
        assert!(
            app.output_repaint.state.lock().unwrap().typed_pending,
            "a competing wake must not steal the echo reservation"
        );
        app.pump_term_output();
        let text = app.tabs[0].panes[0].emu.lock().unwrap().all_text();
        assert!(
            text.contains("47"),
            "an input frame drains the whole queued flood, not just 16 chunks"
        );
        assert!(
            text.contains("echo"),
            "the echo queued behind the flood is painted by the immediate frame"
        );
        assert!(
            !app.output_repaint.state.lock().unwrap().typed_pending,
            "the first visible drain consumes the immediate reservation"
        );
        assert!(
            app.output_repaint.has_pending_input(),
            "the echo grace stays active for later frames"
        );

        // A competing frame drained before the echo arrived. The grace period
        // still lets the echo frame drain a full channel in one pass.
        for i in 0..40 {
            tx.try_send(TermEvent::Data(format!("tail-{i:02}").into_bytes()))
                .unwrap();
        }
        app.pump_term_output();
        let text = app.tabs[0].panes[0].emu.lock().unwrap().all_text();
        assert!(
            text.contains("tail-39"),
            "the echo grace still drains an entire queued channel"
        );
    }

    #[test]
    fn a_background_pane_does_not_keep_the_ui_awake() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "127.0.0.1".into();
        app.new_tab(session);
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.tabs[0].panes[0].probe_rx = Some(rx);
        assert!(app.background_work());
        session = app.store.config.new_session(Protocol::Ssh);
        session.host = "127.0.0.2".into();
        app.new_tab(session);
        assert_eq!(app.active, 1);
        assert!(
            !app.background_work(),
            "a probe left behind on another tab kept the UI awake"
        );
    }

    /// A check and a probe both finish on worker timers, not on input. The
    /// UI must keep drawing until they do, or follow only moves after the
    /// next key press - the bug users described as "it does not follow".
    #[test]
    fn the_window_layout_never_carries_startup_scripts() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "example.test".into();
        session.startup_script = "export TOKEN=layout-secret".into();
        session.startup_command = "run --password layout-secret".into();
        app.new_tab(session);

        let mut state = app.window_state();
        let text = toml::to_string(&state).unwrap();
        assert!(
            !text.contains("layout-secret"),
            "a startup secret was saved"
        );
        assert!(state.tabs[0].session.startup_script.is_empty());
        assert!(state.tabs[0].session.startup_command.is_empty());

        // An old layout on disk can still contain the fields. Restoring it
        // must not execute them either.
        state.tabs[0].session.startup_script = "export TOKEN=old-layout-secret".into();
        state.tabs[0].session.startup_command = "run --password old-layout-secret".into();
        app.tabs.clear();
        app.active = 0;
        app.restore(state);
        assert!(app.tabs[0].session.startup_script.is_empty());
        assert!(app.tabs[0].session.startup_command.is_empty());
    }

    #[test]
    fn a_pending_cwd_check_keeps_the_ui_awake() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "127.0.0.1".into();
        app.new_tab(session);
        assert!(!app.background_work());
        app.tabs[0].panes[0].request_cwd_check();
        assert!(app.background_work(), "a cwd check did not ask for frames");
        app.tabs[0].panes[0].cwd_check = None;
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.tabs[0].panes[0].probe_rx = Some(rx);
        assert!(app.background_work(), "a probe did not ask for frames");
    }

    /// The whole follow chain, from an OSC 7 report to the pane's path.
    ///
    /// The end-to-end behaviour the user reported broken: a shell reports its
    /// directory, the tick reads it, and the dock walks there - then a second
    /// `cd` walks again. Nothing here needs a server: the report is fed into the
    /// emulator the same way the parser delivers it.
    #[test]
    fn an_osc7_report_moves_the_docked_browser() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "127.0.0.1".into();
        app.new_tab(session);
        app.store.config.sftp_follow_cwd = true;
        let mut browser = Browser::new();
        browser.follow_cwd = true;
        browser.path = "/start".into();
        app.tabs[0].browser = Some(browser);
        app.tabs[0].show_browser = true;

        // What the terminal parser does with `ESC ] 7 ; file://host/path BEL`.
        let report = |app: &mut super::App, dir: &str| {
            let mut bytes = b"\x1b]7;file://host".to_vec();
            bytes.extend_from_slice(dir.as_bytes());
            bytes.push(0x07);
            app.tabs[0].panes[0].emu.lock().unwrap().feed(&bytes);
        };

        report(&mut app, "/var/tmp/follow-test/a");
        // The tick needs the shell's report but not a live server; with no
        // connection it stops before loading, which is what the assertion below
        // distinguishes. Read what it decided instead.
        let (cwd, reported) = {
            let emu = app.tabs[0].panes[0].emu.lock().unwrap();
            (emu.cwd.clone(), emu.cwd_reported)
        };
        assert!(reported, "the OSC 7 report was not read as a directory");
        assert_eq!(cwd.as_deref(), Some("/var/tmp/follow-test/a"));
        // And the browser agrees that is a place to move to.
        let browser = app.tabs[0].browser.as_ref().unwrap();
        assert!(
            browser.should_follow_for_test("/var/tmp/follow-test/a"),
            "the pane would not move to the reported directory"
        );
    }

    /// Follow mode keeps working after the user browses away by hand.
    ///
    /// The pane must move when the shell names a folder it is not showing, stay
    /// when the shell repeats the folder it is showing, and - the bug this
    /// pins down - still move *back* to a folder it followed once before. The
    /// old rule remembered every folder it had walked to and skipped it from
    /// then on, so `cd` away and back left the pane behind for the rest of the
    /// session.
    #[test]
    fn follow_mode_returns_to_a_folder_it_left() {
        use super::*;
        let mut browser = Browser::new();
        browser.path = "/one".into();
        browser.requested = Some("/one".into());

        // The shell moves on: the pane follows.
        assert!(browser.should_follow_for_test("/two"));
        browser.path = "/two".into();
        browser.requested = Some("/two".into());
        // A repeat of the folder already shown is not a move.
        assert!(
            !browser.should_follow_for_test("/two"),
            "a repeated report moved the pane again"
        );

        // The user browses away by hand while the shell stays in /two.
        browser.path = "/elsewhere".into();
        browser.requested = Some("/elsewhere".into());
        // The shell now reports /two again. This is exactly the case the old
        // remembered list refused, and the pane must go back.
        assert!(
            browser.should_follow_for_test("/two"),
            "following refused a folder it had walked to before"
        );

        // A listing in flight is not re-requested.
        browser.loading = true;
        browser.requested = Some("/three".into());
        assert!(!browser.should_follow_for_test("/three"));
        // But a different folder while one is loading is a real new place.
        assert!(browser.should_follow_for_test("/four"));
    }

    /// The follow control must exist on a terminal tab's dock.
    ///
    /// It was added, read by the button and by the hint, and never assigned -
    /// so `follow_available` stayed false and the whole control disappeared.
    /// Follow was then reachable only through Settings, and the note that
    /// explains a shell which never reports its directory never appeared.
    #[test]
    fn a_terminal_tabs_dock_offers_follow() {
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        app.new_tab(session);
        let browser = app.ensure_browser(0).expect("a tab has a browser");
        assert!(
            browser.follow_available,
            "the follow control was hidden on a terminal tab"
        );

        // And a SFTP tab, where there is no shell to follow, does not offer it.
        let mut sftp = app.store.config.new_session(Protocol::Sftp);
        sftp.host = "10.0.0.2".into();
        app.new_tab(sftp);
        let index = app.tabs.len() - 1;
        assert!(matches!(app.tabs[index].kind, TabKind::Sftp));
        let browser = app.ensure_browser(index).expect("a SFTP tab has a browser");
        assert!(
            !browser.follow_available,
            "a SFTP tab offered to follow a shell it does not have"
        );
    }

    /// The switch row must not squeeze the terminal out of usable shape.
    ///
    /// The row is drawn on every tab, above the panels. It costs one row of
    /// height; a bug that made it grow, or that put it inside the terminal's
    /// own rect, would leave the shell with a handful of columns. The check is
    /// on the size the emulator was actually given, not on a constant.
    #[test]
    fn the_switch_row_leaves_the_terminal_usable() {
        use eframe::App as _;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        app.new_tab(session);
        // Both panels open, which is the widest the chrome gets.
        app.store.config.show_sidebar = true;
        app.store.config.show_statusbar = true;
        app.store.config.tab_bar_position = crate::config::TabBarPosition::Side;

        let mut frame = eframe::Frame::_new_kittest();
        for index in 0..4 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 760.0),
                    )),
                    time: Some(index as f64 / 10.0),
                    ..Default::default()
                },
                |ui| {
                    app.logic(ui.ctx(), &mut frame);
                    app.ui(ui, &mut frame);
                },
            );
            output.textures_delta.clear();
        }
        let (rows, cols) = app.tabs[0].panes[0].emu.lock().unwrap().size();
        assert!(
            rows >= 20 && cols >= 60,
            "the chrome left the terminal {cols}x{rows}"
        );
    }

    /// Hovering the collapsed tab strip must not resize the terminal.
    ///
    /// The old auto-collapse expanded the panel itself, which changed the
    /// terminal's column count and reflowed its lines. The expanded strip is
    /// an overlay now, so the terminal keeps the same grid.
    #[test]
    fn hovering_the_collapsed_tab_strip_does_not_reflow_the_terminal() {
        use eframe::App as _;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        app.store.config.tab_bar_position = crate::config::TabBarPosition::Side;
        app.store.config.tab_side_on_right = true;
        app.store.config.tab_side_auto_collapse = true;
        app.store.config.show_sidebar = false;
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        app.new_tab(session);
        app.tabs[0].mark_seen();

        let draw = |app: &mut super::App, pointer: Option<Pos2>| {
            let events = pointer
                .map(|pos| vec![egui::Event::PointerMoved(pos)])
                .unwrap_or_default();
            let mut frame = eframe::Frame::_new_kittest();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 760.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    app.logic(ui.ctx(), &mut frame);
                    app.ui(ui, &mut frame);
                },
            );
            output.textures_delta.clear();
        };

        draw(&mut app, None);
        let quiet = app.tabs[0].panes[0].emu.lock().unwrap().size();
        assert!(!app.tab_side_hovered, "the strip started expanded");

        // The collapsed strip is the rightmost 48 points.
        draw(&mut app, Some(egui::pos2(1180.0, 300.0)));
        draw(&mut app, Some(egui::pos2(1180.0, 300.0)));
        assert!(app.tab_side_hovered, "the pointer did not expand the strip");
        let hovered = app.tabs[0].panes[0].emu.lock().unwrap().size();
        assert_eq!(
            hovered, quiet,
            "expanding the side strip resized the terminal grid"
        );
    }

    /// An empty switch row must not push the file dock below the side strip.
    ///
    /// `tab_content` draws the fallback switches above the panels. When both
    /// panels are open there is nothing to draw, and an empty `ui.horizontal`
    /// still costs one text row - the blank line the dock showed at the top.
    #[test]
    fn the_panel_switch_row_is_skipped_when_empty() {
        assert!(
            !panel_switch_row_needed(true, true, true),
            "both panels open: the row has no switches and must not be allocated"
        );
        assert!(
            panel_switch_row_needed(false, true, true),
            "a hidden session list still needs its fallback switch"
        );
        assert!(
            panel_switch_row_needed(true, true, false),
            "a closed dock still needs its fallback switch"
        );
        assert!(
            !panel_switch_row_needed(true, false, false),
            "a local tab with the list open has no side-panel switch"
        );
    }

    /// The panel switches must not live inside the panels they hide.
    ///
    /// Both used to: the dock's switch was the first button of the browser's
    /// own toolbar, and the session list's was in its own header. Hiding either
    /// panel therefore removed the only control that could bring it back - the
    /// dock stayed gone until the next launch, and the list could not be
    /// reopened once the tab strip stopped drawing its spare switch.
    ///
    /// The switches are drawn by `tab_content` before the panels, so the thing
    /// worth pinning down is that the actions they trigger really work in the
    /// states a user gets stuck in: a hidden list, a closed dock, and a session
    /// that never had a dock at all.
    #[test]
    fn the_panel_switches_reopen_what_they_hid() {
        use eframe::App as _;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "10.0.0.1".into();
        app.new_tab(session);
        app.store.config.tab_bar_position = crate::config::TabBarPosition::Side;

        let draw = |app: &mut super::App| {
            let mut frame = eframe::Frame::_new_kittest();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 760.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    app.logic(ui.ctx(), &mut frame);
                    app.ui(ui, &mut frame);
                },
            );
            output.textures_delta.clear();
        };

        // The list goes away and comes back through the same action the switch
        // fires, in every tab-bar position.
        for position in [
            crate::config::TabBarPosition::Top,
            crate::config::TabBarPosition::Side,
        ] {
            app.store.config.tab_bar_position = position;
            app.store.config.show_sidebar = true;
            app.tabs[0].show_sidebar = true;
            drag_frames(&mut app, &ctx);

            app.toggle_sidebar();
            app.tabs[0].show_sidebar = false;
            drag_frames(&mut app, &ctx);
            assert!(!app.sidebar_visible(), "the list did not hide");

            // The switch is still there to press: nothing in the drawing code
            // gates it on the list, and pressing it brings the list back.
            app.toggle_sidebar();
            drag_frames(&mut app, &ctx);
            assert!(app.sidebar_visible(), "the list never came back");
        }

        // The dock has the same round trip, including from "never opened".
        app.tabs[0].show_browser = false;
        app.tabs[0].browser = None;
        app.toggle_browser();
        assert!(
            app.tabs[0].show_browser && app.tabs[0].browser.is_some(),
            "the dock did not open from nothing"
        );
        app.toggle_browser();
        assert!(!app.tabs[0].show_browser, "the dock did not close");
        app.toggle_browser();
        assert!(app.tabs[0].show_browser, "the dock never came back");

        // And drawing with both panels hidden must not panic or flip them.
        app.tabs[0].show_sidebar = false;
        app.tabs[0].show_browser = false;
        draw(&mut app);
        assert!(!app.tabs[0].show_sidebar && !app.tabs[0].show_browser);

        fn drag_frames(app: &mut super::App, ctx: &egui::Context) {
            let mut frame = eframe::Frame::_new_kittest();
            for _ in 0..2 {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1200.0, 760.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        app.logic(ui.ctx(), &mut frame);
                        app.ui(ui, &mut frame);
                    },
                );
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn closing_the_last_restored_tab_clears_the_saved_layout() {
        use super::*;
        let (mut app, dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.host = "test.example".into();
        app.new_tab(session);
        app.autosave_layout(&ctx);
        assert!(crate::persist::flush_path(
            &dir.path().join("window.toml"),
            std::time::Duration::from_secs(10)
        ));
        let saved = crate::session_state::WindowState::load_from(dir.path()).unwrap();
        assert_eq!(saved.tabs.len(), 1);

        let (mut reopened, _other_dir) = test_app();
        reopened.store = Store::load_from(dir.path(), false);
        reopened.restore(saved);
        assert_eq!(reopened.tabs.len(), 1);
        reopened.close_tab(0);
        assert!(crate::persist::flush_path(
            &dir.path().join("window.toml"),
            std::time::Duration::from_secs(10)
        ));

        let saved = crate::session_state::WindowState::load_from(dir.path()).unwrap();
        assert!(saved.tabs.is_empty(), "the closed tab would reopen again");
    }

    /// A launch that has not restored its tabs yet must not record "no tabs":
    /// the layout on disk is the thing the user wants back, and the first frame
    /// arrives before an encrypted session store has been unlocked.
    #[test]
    fn an_empty_first_frame_does_not_wipe_the_saved_layout() {
        use super::*;
        let (mut app, dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let path = dir.path().join("window.toml");
        // What the previous run left behind.
        std::fs::write(&path, b"active = 0\ntabs = []\n").unwrap();
        let before = std::fs::read(&path).unwrap();

        app.tabs.clear();
        app.layout_saved = None;
        app.autosave_layout(&ctx);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "the first frame wiped the layout it was meant to restore"
        );

        // Once a tab exists - its own, or a restored one - saving is normal
        // again; an empty window is only protected until something has loaded.
        let mut seeded = app.store.config.new_session(Protocol::Ssh);
        seeded.host = "10.0.0.1".into();
        app.new_tab(seeded);
        app.layout_saved = Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
        app.autosave_layout(&ctx);
        assert!(crate::persist::flush_path(
            &path,
            std::time::Duration::from_secs(10)
        ));
        assert_ne!(
            std::fs::read(&path).unwrap(),
            before,
            "a loaded window never saved"
        );
    }

    /// The layout file must never carry a credential: it is plain text, while
    /// sessions.toml can be encrypted, so writing a password here would defeat
    /// the vault. JumpServer tabs hold a gateway token and are skipped whole.
    #[test]
    fn the_saved_layout_carries_no_credentials() {
        use super::*;
        let (mut app, _dir) = test_app();
        let mut session = app.store.config.new_session(Protocol::Ssh);
        session.name = "prod".into();
        session.host = "10.0.0.4".into();
        session.password = zeroize::Zeroizing::new("hunter2".to_string());
        app.new_tab(session);
        // A gateway tab's password is a live token, not a saved one. It has a
        // host of its own, so the only reason it is skipped is the gateway
        // flag - which is what this test is about.
        let mut gateway = app.store.config.new_session(Protocol::Ssh);
        gateway.jumpserver = true;
        gateway.host = "gateway.example".into();
        gateway.password = zeroize::Zeroizing::new("gateway-token".to_string());
        app.new_tab(gateway);

        let state = app.window_state();
        assert_eq!(state.tabs.len(), 1, "the gateway tab must not be stored");
        for tab in &state.tabs {
            assert!(
                tab.session.password.is_empty(),
                "the layout carried a password"
            );
        }
        assert_eq!(
            state.tabs[0].session.name, "prod",
            "the session itself is kept"
        );
    }

    #[test]
    fn typing_keeps_the_native_window_layout_stable() {
        use super::*;
        use eframe::App as _;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        app.store.config.show_server_monitor = true;
        let session = app.store.config.new_session(Protocol::Ssh);
        app.new_tab(session);
        app.tabs[0].monitor.set_test_info(ServerInfo {
            hostname: "production-server-long-hostname".into(),
            mem_total: 32 * 1024 * 1024 * 1024,
            mem_used: 16 * 1024 * 1024 * 1024,
            users: vec!["admin".repeat(8)],
            ..Default::default()
        });
        *app.tabs[0].status.lock().unwrap() = Status::Running;
        let (handle, mut rx) = crate::ssh::client::TerminalHandle::test_channel();
        *app.tabs[0].backend.lock().unwrap() = Some(Backend::Ssh(handle));
        let mut frame = eframe::Frame::_new_kittest();
        for scale in [1.0, 1.25, 1.5, 2.0] {
            ctx.set_pixels_per_point(scale);
            let mut positions = Vec::new();
            for index in 0..20 {
                let events = if index > 3 {
                    vec![egui::Event::Text("a".into())]
                } else {
                    vec![]
                };
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1200.0, 760.0),
                        )),
                        time: Some(index as f64 / 10.0),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        app.logic(ui.ctx(), &mut frame);
                        app.ui(ui, &mut frame);
                    },
                );
                output.textures_delta.clear();
                if index > 3 {
                    assert!(
                        output.viewport_output[&egui::ViewportId::ROOT]
                            .commands
                            .iter()
                            .all(|cmd| !matches!(
                                cmd,
                                egui::ViewportCommand::InnerSize(_)
                                    | egui::ViewportCommand::OuterPosition(_)
                                    | egui::ViewportCommand::Decorations(_)
                                    | egui::ViewportCommand::StartDrag
                                    | egui::ViewportCommand::BeginResize(_)
                            )),
                        "typing must not move, resize or reframe the window"
                    );
                }
                let ime = output.platform_output.ime.expect("terminal lost focus");
                positions.push((
                    ime.rect.top(),
                    ime.rect.bottom(),
                    app.tabs[0].emu.lock().unwrap().size(),
                ));
                while let Ok(crate::ssh::client::TermInput::Data(data)) = rx.try_recv() {
                    app.tabs[0].emu.lock().unwrap().feed(&data);
                }
            }
            assert!(
                positions[4..].iter().all(|pos| *pos == positions[4]),
                "layout changes at {scale}x: {positions:?}"
            );
        }
    }

    use super::*;

    // The coverage probe is the whole basis for choosing a face, so it has to see
    // the glyphs a face does own. Asking `has_glyph` instead reported none of
    // them, which quietly left the terminal on the embedded fallback no matter
    // what a machine had installed.
    #[test]
    fn the_coverage_probe_sees_the_glyphs_a_face_owns() {
        // egui's own face ships with the binary, so this says nothing about
        // whatever fonts the machine running the test happens to have.
        let embedded = FontDefinitions::default();
        let hack = &embedded.font_data["Hack"];
        let covered = face_coverage("Hack", hack, &grid_glyphs());
        assert!(covered > 0, "the probe sees no glyph in the embedded face");
        assert!(
            covered < grid_glyphs().len(),
            "the probe claims the embedded face paints every grid glyph"
        );
    }

    /// A terminal face that has to borrow grid glyphs from a fallback paints
    /// them at another advance, and the columns drift. Either the face covers the
    /// whole grid, or egui's own embedded one - which is the same on every machine
    /// - is left to paint it.
    #[test]
    fn the_terminal_font_covers_the_grid_or_defers_to_the_embedded_one() {
        let mut fonts = FontDefinitions::default();
        install_terminal_font(&mut fonts, "", 14.0);
        let head = fonts.families[&FontFamily::Monospace]
            .first()
            .cloned()
            .expect("the monospace family must not be empty");
        let grid = grid_glyphs();
        let covered = face_coverage(&head, &fonts.font_data[&head], &grid) == grid.len();
        assert!(
            covered || head == "Hack",
            "{head} cannot paint the terminal grid"
        );
    }

    /// Whatever heads the family has to paint the glyphs that meet a neighbour
    /// itself, and may only borrow the ones that stand alone in their cell. A
    /// chosen face like Consolas is kept on those terms; an unasked-for one is
    /// not, and egui's embedded face is the last resort, borrowed glyphs and all.
    #[test]
    fn the_terminal_font_owns_the_glyphs_that_join_a_row() {
        for family in ["", "Consolas", "Cascadia Mono", "no-such-font"] {
            let mut fonts = FontDefinitions::default();
            install_terminal_font(&mut fonts, family, 14.0);
            let head = fonts.families[&FontFamily::Monospace]
                .first()
                .cloned()
                .expect("the monospace family must not be empty");
            if head == "Hack" {
                continue;
            }
            let joined = joined_glyphs();
            let data = fonts.font_data[&head].as_ref().clone();
            assert_eq!(
                face_coverage(&head, &data, &joined),
                joined.len(),
                "{head} was chosen for {family:?} but cannot paint box drawing"
            );
        }
    }

    /// A borrowed glyph is laid out at the partner's own advance, so the partner
    /// is scaled onto the head's column: without that, every eighth block in a
    /// progress bar lands a fraction of a cell off the grid.
    #[test]
    fn borrowed_grid_glyphs_cost_one_column() {
        let mut fonts = FontDefinitions::default();
        // The embedded proportional face is a head that owns the Latin letters
        // and precious little of the grid, so the borrow happens on every
        // platform the test runs on, whatever fonts the machine has.
        let head = "Ubuntu-Light";
        let data = fonts.font_data[head].as_ref().clone();
        install_head(&mut fonts, head, data.clone());
        let size = 14.0;
        install_grid_partner(&mut fonts, head, size).expect("egui embeds a grid partner");

        let column = advance(&fonts, 'M', size);
        assert!(column > 0.0, "the head face painted nothing");

        let font = FontId::monospace(size);
        let borrowed: Vec<char> = measure(&lone_face(head, &data), |fonts| {
            grid_glyphs()
                .into_iter()
                .filter(|ch| fonts.glyph_width(&font, *ch) <= 0.0)
                .collect()
        });
        assert!(!borrowed.is_empty(), "the head face owned the grid");

        // What the shaper charges, not what `FontsView::glyph_width` reports:
        // that helper prices a glyph at the face's own size and ignores
        // `FontTweak::scale`, which is the very thing being checked here.
        let off_grid: Vec<(char, f32)> = measure(&fonts, |fonts| {
            borrowed
                .iter()
                .map(|ch| {
                    let width = fonts
                        .layout_no_wrap(ch.to_string(), font.clone(), Color32::WHITE)
                        .size()
                        .x;
                    (*ch, width)
                })
                .filter(|(_, width)| *width <= 0.0 || (width - column).abs() > 0.1)
                .collect()
        });
        assert!(
            off_grid.is_empty(),
            "borrowed glyphs came in off the {column:.2} pt column: {off_grid:?}"
        );
    }

    /// What a terminal would say about a session, drawn from a real `Ui`
    /// because the colours it writes the reason in come from the theme it is
    /// painted in.
    fn noticed(status: &Status, local: bool) -> Option<term_widget::Notice> {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 300.0),
            )),
            ..Default::default()
        };
        let mut notice = None;
        let mut output = ctx.run_ui(raw, |ui| {
            notice = closed_notice(ui, status, local);
        });
        // There is no renderer here to apply the font texture to.
        output.textures_delta.clear();
        notice
    }

    /// The grey dot in a corner is not enough. A session that has stopped has to
    /// be explained where the user is looking, in words that fit why it stopped,
    /// with the button that starts it over.
    #[test]
    fn a_session_that_stopped_explains_itself() {
        for status in [Status::Connecting, Status::Running] {
            assert!(
                noticed(&status, false).is_none(),
                "{status:?} is not over yet",
            );
        }

        let peer =
            noticed(&Status::Closed(None), false).expect("a peer that hung up is worth mentioning");
        let shell =
            noticed(&Status::Closed(None), true).expect("a shell that exited is worth mentioning");
        assert_ne!(peer.text, shell.text, "a shell is not a peer");
        assert_ne!(peer.action, shell.action, "reconnecting is not reopening");

        let ended =
            noticed(&Status::Closed(Some(3)), false).expect("an exit code is worth mentioning");
        assert!(
            ended.text.contains('3'),
            "{} says nothing about the exit code",
            ended.text
        );
        let clean =
            noticed(&Status::Closed(Some(0)), false).expect("a clean exit is worth mentioning");
        let failed = noticed(&Status::Failed("no route to host".to_string()), false)
            .expect("a session that never started is worth mentioning");
        // The reason comes first and the way back is added to it, so a failure
        // is still reported in the server's own words.
        assert!(
            failed.text.starts_with("no route to host"),
            "the reason a session failed is the error itself: {}",
            failed.text
        );
        // The way back is appended to the reason; the wording is translated,
        // so the test asks for the separator rather than an English phrase.
        assert!(
            failed.text.len() > "no route to host".len(),
            "and the strip says how to try again: {}",
            failed.text
        );
        assert_ne!(clean.tone, failed.tone, "a courtesy is not a failure");
        assert_ne!(ended.tone, failed.tone, "an exit code is not a failure");
    }

    /// The default shortcut table, for the tests that prove a key maps to a
    /// command.
    fn defaults() -> crate::shortcuts::Bindings {
        crate::shortcuts::Bindings::resolve(&Default::default())
    }

    fn mods(ctrl: bool, shift: bool, alt: bool) -> egui::Modifiers {
        egui::Modifiers {
            ctrl,
            shift,
            alt,
            mac_cmd: false,
            command: false,
        }
    }

    /// A shell binds almost every bare `Ctrl` chord, so the application must
    /// leave them alone.
    #[test]
    fn bare_ctrl_chords_reach_the_shell() {
        for key in [
            egui::Key::T,
            egui::Key::N,
            egui::Key::W,
            egui::Key::A,
            egui::Key::B,
            egui::Key::C,
            egui::Key::H,
            egui::Key::K,
            egui::Key::L,
            egui::Key::R,
            egui::Key::U,
            egui::Key::Z,
        ] {
            assert_eq!(
                match_shortcut(&defaults(), key, mods(true, false, false)),
                None,
                "Ctrl+{key:?}"
            );
        }
    }

    #[test]
    fn application_shortcuts_use_ctrl_shift_or_alt() {
        use egui::Key as K;
        assert!(matches!(
            match_shortcut(&defaults(), K::T, mods(true, true, false)),
            Some(Shortcut::NewTab)
        ));
        assert!(matches!(
            match_shortcut(&defaults(), K::W, mods(true, true, false)),
            Some(Shortcut::CloseTab)
        ));
        assert!(matches!(
            match_shortcut(&defaults(), K::C, mods(true, true, false)),
            Some(Shortcut::Copy)
        ));
        assert!(matches!(
            match_shortcut(&defaults(), K::V, mods(true, true, false)),
            Some(Shortcut::Paste)
        ));
        assert!(matches!(
            match_shortcut(&defaults(), K::R, mods(true, true, false)),
            Some(Shortcut::Reconnect)
        ));
        // The strip is stepped with `Alt+]` and `Alt+[`; a bare `Ctrl+Tab`
        // belongs to the shell.
        assert!(matches!(
            match_shortcut(&defaults(), K::CloseBracket, mods(false, false, true)),
            Some(Shortcut::NextTab)
        ));
        assert!(matches!(
            match_shortcut(&defaults(), K::OpenBracket, mods(false, false, true)),
            Some(Shortcut::PrevTab)
        ));
        assert!(matches!(
            match_shortcut(&defaults(), K::Num3, mods(false, false, true)),
            Some(Shortcut::GotoTab(2))
        ));
        assert!(matches!(
            match_shortcut(&defaults(), K::Num0, mods(false, false, true)),
            Some(Shortcut::GotoTab(9))
        ));
    }

    /// Alt alone is how readline moves by words; only arrows and digits are ours.
    #[test]
    fn alt_letters_are_left_to_the_shell() {
        for key in [egui::Key::B, egui::Key::F, egui::Key::D, egui::Key::T] {
            assert_eq!(
                match_shortcut(&defaults(), key, mods(false, false, true)),
                None,
                "Alt+{key:?}"
            );
        }
    }

    fn draw_terminal_menu(
        ctx: &Context,
        screen: egui::Rect,
        events: Vec<egui::Event>,
    ) -> (
        Option<egui::Rect>,
        Option<TerminalMenuAction>,
        egui::FullOutput,
    ) {
        let mut rect = None;
        let mut action = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                let response = ui.interact(
                    screen,
                    ui.id().with("terminal"),
                    egui::Sense::click_and_drag(),
                );
                action = terminal_context_menu(&response, true);
                if response.context_menu_opened() {
                    rect = ctx
                        .read_response(egui::Popup::default_response_id(&response))
                        .map(|popup| popup.rect);
                }
            },
        );
        output.textures_delta.clear();
        (rect, action, output)
    }

    fn menu_click(pos: egui::Pos2, button: egui::PointerButton) -> Vec<egui::Event> {
        let mut events = vec![egui::Event::PointerMoved(pos)];
        events.extend([true, false].map(|pressed| egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }));
        events
    }

    #[test]
    fn terminal_context_menu_closes_on_action_outside_click_and_escape() {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        let ctx = Context::default();
        let open = || {
            draw_terminal_menu(&ctx, screen, vec![]);
            let click = menu_click(screen.center(), egui::PointerButton::Secondary);
            draw_terminal_menu(&ctx, screen, click);
            let (rect, action, output) = draw_terminal_menu(&ctx, screen, vec![]);
            assert!(rect.is_some(), "the right click must open the menu");
            assert_eq!(action, None);
            output
        };

        let output = open();
        let copy = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == t!("Copy\tCtrl+Shift+C") => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                _ => None,
            })
            .expect("Copy was not rendered");
        let click = menu_click(copy, egui::PointerButton::Primary);
        let (rect, action, _) = draw_terminal_menu(&ctx, screen, click);
        assert_eq!(action, Some(TerminalMenuAction::Copy));
        assert!(rect.is_none());

        open();
        let click = menu_click(egui::pos2(20.0, 20.0), egui::PointerButton::Primary);
        let (rect, action, _) = draw_terminal_menu(&ctx, screen, click);
        assert!(rect.is_none());
        assert_eq!(action, None);

        open();
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (rect, action, _) = draw_terminal_menu(&ctx, screen, vec![escape]);
        assert!(rect.is_none());
        assert_eq!(action, None);
    }

    #[test]
    fn saving_an_editor_uses_identity_after_the_list_shifts() {
        let (mut app, _dir) = test_app();
        let mut a = app.store.config.new_session(Protocol::Ssh);
        a.name = "A".into();
        a.host = "a.example".into();
        let mut b = app.store.config.new_session(Protocol::Ssh);
        b.name = "B".into();
        b.host = "b.example".into();
        let mut c = app.store.config.new_session(Protocol::Ssh);
        c.name = "C".into();
        c.host = "c.example".into();
        let (a, b, c) = (a, b, c);
        app.store.sessions = vec![a.clone(), b.clone(), c.clone()];

        // Editing B, then deleting A, shifts B's old index onto C.
        app.editor_origin = Some(b.clone());
        app.store.sessions.remove(0);
        let mut edited = b.clone();
        edited.host = "b-new.example".into();
        app.apply_editor_save(edited);

        assert_eq!(app.store.sessions[0].id, b.id);
        assert_eq!(app.store.sessions[0].host, "b-new.example");
        assert_eq!(app.store.sessions[1].id, c.id);
        assert_eq!(app.store.sessions[1].host, "c.example");
        assert!(app.editor_deleted.is_none());
    }

    #[test]
    fn saving_after_the_edited_bookmark_was_deleted_never_overwrites_another() {
        let (mut app, _dir) = test_app();
        let mut a = app.store.config.new_session(Protocol::Ssh);
        a.name = "A".into();
        a.host = "a.example".into();
        let mut b = app.store.config.new_session(Protocol::Ssh);
        b.name = "B".into();
        b.host = "b.example".into();
        let mut c = app.store.config.new_session(Protocol::Ssh);
        c.name = "C".into();
        c.host = "c.example".into();
        app.store.sessions = vec![a, b.clone(), c.clone()];

        app.editor_origin = Some(b.clone());
        app.store.sessions.remove(1);
        let mut edited = b;
        edited.host = "edited.example".into();
        app.apply_editor_save(edited);

        // The edit is held for the "save as new / discard" question; C is
        // untouched and nothing was written into its slot.
        assert!(app.editor_deleted.is_some());
        assert_eq!(app.store.sessions.len(), 2);
        assert_eq!(app.store.sessions[1].id, c.id);
        assert_eq!(app.store.sessions[1].host, "c.example");
    }

    #[test]
    fn terminal_menu_stays_inside_the_viewport_at_the_edges() {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        for pos in [
            screen.right_bottom() - Vec2::splat(2.0),
            egui::pos2(30.0, 598.0),
        ] {
            let ctx = Context::default();
            draw_terminal_menu(&ctx, screen, vec![]);
            draw_terminal_menu(
                &ctx,
                screen,
                menu_click(pos, egui::PointerButton::Secondary),
            );
            draw_terminal_menu(&ctx, screen, vec![]);
            let rect = draw_terminal_menu(&ctx, screen, vec![]).0.unwrap();
            assert!(
                screen.expand(1.0).contains_rect(rect),
                "menu at {pos:?} is clipped: {rect:?}"
            );
        }
    }
}
