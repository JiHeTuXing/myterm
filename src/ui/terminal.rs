//! The terminal widget: paints a `vt100` screen and turns egui input into PTY
//! bytes. Transport agnostic - the same widget drives SSH shells and local
//! pseudo-consoles.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align, Align2, Color32, Context, CornerRadius, CursorIcon, EventFilter, FontId, Layout,
    Modifiers, Painter, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};
use vt100::{Color, MouseProtocolMode};

use crate::config::Palette;
use crate::ssh::Backend;
use crate::terminal::{
    encode_mouse, Emulator, InputEncoder, KeyCode, Mods, MouseReport, TermState, MOUSE_LEFT,
    MOUSE_MIDDLE, MOUSE_RELEASE, MOUSE_RIGHT, MOUSE_WHEEL_DOWN, MOUSE_WHEEL_UP,
};

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A cell selection, inclusive on both ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub start: (u16, u16),
    pub end: (u16, u16),
}

impl Selection {
    fn normalized(self) -> Self {
        if (self.start.0, self.start.1) <= (self.end.0, self.end.1) {
            self
        } else {
            Self {
                start: self.end,
                end: self.start,
            }
        }
    }

    /// True when the drag never covered a single cell.
    fn is_empty(self) -> bool {
        let s = self.normalized();
        s.start == s.end
    }

    fn contains(self, row: u16, col: u16) -> bool {
        let s = self.normalized();
        if row < s.start.0 || row > s.end.0 {
            return false;
        }
        if s.start.0 == s.end.0 {
            return col >= s.start.1 && col <= s.end.1;
        }
        if row == s.start.0 {
            col >= s.start.1
        } else if row == s.end.0 {
            col <= s.end.1
        } else {
            true
        }
    }
}

/// Per-tab widget state.
pub struct State {
    pub selection: Option<Selection>,
    pub dragging: bool,
    pub reported_button: Option<u16>,
    pub last_cell: Option<(u16, u16)>,
    /// Ask the grid for the keyboard as soon as it is drawn again, used to
    /// hand focus back after the right-click menu ate the click.
    pub want_focus: bool,
    /// Fractional wheel points waiting to become a zoom notch.
    ///
    /// `Line` events are already notches; `Point` events from a touchpad are
    /// many small deltas, and treating each one as a full notch made Ctrl+wheel
    /// race from 14 to 35 points in one flick.
    wheel_points: f32,
    /// Focus once the shell, rather than just authentication, is ready.
    connected_focus: bool,
    /// The id the grid's own response was given on the last frame, so the
    /// application can tell "the terminal has the keyboard" from "a text field
    /// does" without knowing how the id is derived.
    pub focused_id: Option<egui::Id>,
    ime: Composition,
    /// The last spot sent to the IME server, and whether a composition was
    /// active on the previous frame.
    ///
    /// Every new spot is a synchronous `XSetICValues` to fcitx with no
    /// deadline. Typing a Latin character moves the terminal cursor, and the
    /// old code sent the new spot on every move, so a half-dead fcitx froze the
    /// UI one keypress after it stopped answering. The spot only matters while
    /// a composition (candidate window) is up, so hold it steady otherwise and
    /// refresh it when a composition starts or ends. The IME context itself is
    /// still kept alive every frame.
    ime_spot: Option<Rect>,
    ime_composing: bool,
    /// A clipboard read in flight. The worker may be slow or wedged, but the
    /// UI never waits for it: the result is polled on a later frame.
    clipboard_rx: Option<std::sync::mpsc::Receiver<Option<String>>>,
    clipboard_deadline: Option<std::time::Instant>,
    /// Expected glyph advances, kept so that every cell can be dropped back
    /// onto its own column.
    guesses: Guesses,
    /// What has been typed since the shell last saw an Enter.
    ///
    /// The emulator cannot answer this: after a keystroke the character exists
    /// only on the far side of the wire, and reading it back off the screen
    /// would mean knowing where the prompt ended. Keeping our own copy is what
    /// makes a suggestion drop-down possible at all.
    pub line: String,
    /// Where the caret sat while this line was still empty.
    ///
    /// `(row, column, cols)` - the column and the grid width are both needed,
    /// because a line longer than the screen wraps and the rows above the caret
    /// are part of it. This is what makes a Tab completion visible: the shell
    /// rewrites the line on the far side of the wire, so `line` still says
    /// `kvi` while the screen shows `kvirsh`. At Enter the screen is read from
    /// here and the buffer is corrected, so the history gets the command that
    /// actually ran.
    line_origin: Option<(u16, u16, u16)>,
    /// The current line holds pasted text, which nobody typed and which is not
    /// filed as a command. A paste is how a certificate or a here-document body
    /// arrives, and those used to fill the history.
    pasted: bool,
    /// The user pressed Tab/BackTab on this line, so a screen result longer
    /// than the buffer may be a shell completion rather than unrelated output.
    tabbed: bool,
    /// The last committed line looked like `cd`, `pushd` or `popd`. The app
    /// uses this as a one-shot trigger for the /proc fallback, not as a path.
    cwd_command: bool,
    /// The history the drop-down reads, shared by every session.
    pub history: Option<std::sync::Arc<Mutex<crate::history::History>>>,
    /// Whether the drop-down may open at all; the history is recorded either
    /// way.
    pub suggest: bool,
    /// Which suggestion the arrow keys are standing on, and whether the list is
    /// showing at all.
    pub pick: usize,
    pub suggesting: bool,
    /// Whether the arrows have actually moved the pick since the list opened.
    ///
    /// Gating Tab and Enter on this is what keeps the drop-down from stealing
    /// the shell's own completion: a list that merely *appeared* must not eat
    /// the first Tab, or `cd Doc<Tab>` inserts history instead of completing.
    pub pick_moved: bool,
    /// A suggestion picked this frame, to be written to the shell by the
    /// caller that owns the backend.
    pub apply: Option<String>,
    /// Whether the clock gutter is drawn to the left of the grid.
    ///
    /// The times themselves are recorded either way - the emulator keeps one
    /// per row - so this only decides whether the column is on screen.
    pub show_marks: bool,
    /// The alternate-screen state seen on the previous frame, so entering a
    /// full-screen program clears the tracked command line even when the
    /// first event is not a key this view recognises.
    alternate_screen: bool,
    /// Emulator generation at the previous frame. Unlike the boolean, this
    /// notices a program that entered and left between two draws.
    alternate_generation: u64,
}

#[derive(Default)]
struct Composition {
    text: String,
    active_range: Option<std::ops::Range<usize>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            selection: None,
            dragging: false,
            reported_button: None,
            last_cell: None,
            want_focus: false,
            wheel_points: 0.0,
            connected_focus: false,
            focused_id: None,
            ime: Composition::default(),
            ime_spot: None,
            ime_composing: false,
            clipboard_rx: None,
            clipboard_deadline: None,
            guesses: Guesses::default(),
            line: String::new(),
            line_origin: None,
            pasted: false,
            tabbed: false,
            cwd_command: false,
            history: None,
            // Suggesting is the default; the setting turns it off.
            suggest: true,
            pick: 0,
            pick_moved: false,
            suggesting: false,
            apply: None,
            show_marks: false,
            alternate_screen: false,
            alternate_generation: 0,
        }
    }
}

impl State {
    /// Mark the current line as pasted, so Enter does not file it.
    ///
    /// The application's Ctrl+Shift+V, middle-click and Shift+Insert paths send
    /// bytes directly to the shell; they do not arrive as `Event::Paste`, so
    /// they have to say so explicitly.
    pub fn note_paste(&mut self) {
        self.pasted = true;
    }

    /// Start reading the clipboard without waiting for the owner to answer.
    pub(crate) fn request_clipboard(&mut self) {
        if self.clipboard_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("myterm-clipboard".into())
            .spawn(move || {
                let text = arboard::Clipboard::new()
                    .ok()
                    .and_then(|mut clip| clip.get_text().ok());
                let _ = tx.send(text);
            });
        if spawned.is_ok() {
            self.clipboard_rx = Some(rx);
            self.clipboard_deadline =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
        }
    }

    /// Return a finished clipboard read, if one is ready. Never blocks.
    pub(crate) fn poll_clipboard(&mut self) -> Option<String> {
        let deadline = self.clipboard_deadline?;
        if std::time::Instant::now() >= deadline {
            self.clipboard_rx = None;
            self.clipboard_deadline = None;
            return None;
        }
        let text = match self.clipboard_rx.as_ref()?.try_recv() {
            Ok(text) => text,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
        };
        self.clipboard_rx = None;
        self.clipboard_deadline = None;
        // The selection owner decides how much text there is, and nothing on
        // the path capped it: a huge clipboard became one copy here, one in
        // `paste`, and one more appended to the tracked line. Refusing is the
        // only safe answer - truncating could cut a command in half.
        match text {
            Some(text) if text.len() <= MAX_PASTE_BYTES => Some(text),
            Some(text) => {
                log::warn!(
                    "refusing a {}-byte clipboard paste; the limit is {MAX_PASTE_BYTES}",
                    text.len()
                );
                None
            }
            None => None,
        }
    }
}

/// A physical wheel notch in egui's `Point` units.
///
/// `Line` events are one notch each; touchpads send many small `Point` deltas
/// for one gesture. Accumulating them keeps Ctrl+wheel from racing.
const WHEEL_POINTS_PER_NOTCH: f32 = 50.0;

/// The largest clipboard paste accepted. The selection owner decides how much
/// text there is, so without a cap one paste could hold three copies of a
/// multi-hundred-megabyte string at once.
const MAX_PASTE_BYTES: usize = 8 * 1024 * 1024;

/// How much of the line being typed is tracked for history and suggestions.
/// Nothing reads past this, and a line this long is not a command anyone will
/// run again.
const MAX_TRACKED_LINE: usize = 64 * 1024;

/// Turn accumulated wheel points into whole zoom notches.
fn wheel_notches(accumulator: &mut f32, points: f32) -> i32 {
    *accumulator += points;
    let notches = (*accumulator / WHEEL_POINTS_PER_NOTCH).trunc() as i32;
    if notches != 0 {
        *accumulator -= notches as f32 * WHEEL_POINTS_PER_NOTCH;
    }
    notches
}

/// Colours and metrics for one frame.
pub struct Style<'a> {
    pub font: FontId,
    /// What a cell costs, and where the glyphs of a row sit inside it.
    pub grid: Grid,
    pub palette: &'a Palette,
    /// Cursor phase, driven by the blink timer.
    pub cursor_on: bool,
    /// Air between the well wall and the first cell, in points.
    pub pad: f32,
    /// Corner radius of the well the grid sits in.
    pub radius: f32,
    /// Hairline around the well.
    pub border: Color32,
    /// Report what the user typed, so the owner can repeat it in the tab's
    /// other views (broadcast input).
    pub report_input: bool,
    /// Put a fresh selection on the clipboard as soon as the drag ends.
    pub copy_on_select: bool,
    /// Right-click pastes, Shift+right-click opens the menu. The PuTTY habit,
    /// and the reason the menu is reachable another way.
    pub right_click_paste: bool,
}

/// The grid a terminal paints into: what one cell costs, and where the glyphs of
/// a row sit inside the band it owns.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Grid {
    /// The box one character cell takes, in points.
    pub cell: Vec2,
    /// Points from the top of a row band to the top of the box its glyphs are
    /// laid out in.
    pub inset: f32,
    /// Points from the top of a row band to the baseline those glyphs are drawn
    /// on, which is where an underline is struck.
    pub baseline: f32,
    /// Points from that baseline to the bottom of the ink that hangs below it.
    pub descent: f32,
}

/// The ascenders, descenders and rules that say how tall a row of ink is.
const INK_PROBE: &str = "Hxlp|_";

impl Grid {
    /// The grid for one terminal face at one size.
    ///
    /// The width is the advance and nothing else: every column is placed from
    /// this number, so it has to be the width the shaper itself charges for a
    /// glyph. The height is the text box as `line_spacing` wants it. Latin asks
    /// for little; a page of Chinese fills its box from edge to edge, and the
    /// same row height reads as lines pressed against each other.
    ///
    /// What a row centres on the band is the ink of a face, not the box its
    /// glyphs are laid out in. egui keeps a face's whole line gap under the
    /// descent, so a row that centres its box parks the letters wherever that
    /// gap happens to leave them. A face that keeps the gap below, as Consolas
    /// does, then writes its text a couple of points above the block cursor -
    /// which fills the cell, the way a terminal cursor does - and the two read
    /// as two different lines.
    pub fn measure(ctx: &Context, font: &FontId, line_spacing: f32) -> Self {
        let (advance, glyph_box, ascent, ink) = ctx.fonts_mut(|fonts| {
            let advance = fonts.glyph_width(font, 'M');
            let laid = fonts.layout_no_wrap("M".to_string(), font.clone(), Color32::WHITE);
            let ascent = laid
                .rows
                .first()
                .and_then(|row| row.glyphs.first())
                .map(|glyph| glyph.pos.y)
                .unwrap_or(0.0);
            let ink = fonts
                .layout_no_wrap(INK_PROBE.to_string(), font.clone(), Color32::WHITE)
                .mesh_bounds;
            (advance, laid.size(), ascent, ink)
        });
        let box_height = glyph_box.y;
        let width = if advance > 0.0 { advance } else { glyph_box.x };
        if width <= 0.0 || box_height <= 0.0 {
            return Self {
                cell: Vec2::new(8.0, 16.0),
                inset: 1.0,
                baseline: 12.0,
                descent: 3.0,
            };
        }
        let ascent = if ascent > 0.0 {
            ascent
        } else {
            box_height * 0.75
        };
        let height = box_height * line_spacing.clamp(0.6, 3.0);
        let inked = ink.max.y > ink.min.y;
        // The middle of the ink sits `(min.y + max.y) / 2` below the top of the
        // box it is painted in, so a box this far below the top of the band puts
        // that middle in the middle of the band. A face whose probe inked
        // nothing has no ink to aim at and falls back on its box.
        let inset = if inked {
            (height - ink.min.y - ink.max.y) * 0.5
        } else {
            (height - box_height) * 0.5
        };
        Self {
            cell: Vec2::new(width, height),
            inset,
            baseline: inset + ascent,
            descent: if inked {
                (ink.max.y - ascent).max(1.0)
            } else {
                (height - inset - ascent).max(1.0)
            },
        }
    }
}

/// What the widget asks of its owner after a frame.
#[derive(Default)]
pub struct Output {
    /// The grid changed size; the backend must be told.
    pub resized: Option<(u16, u16)>,
    /// Text to put on the system clipboard.
    pub copy: Option<String>,
    /// The notice asked for the session to be started again.
    pub restart: bool,
    /// The bytes this widget just wrote to its own shell, so a tab that
    /// broadcasts its input can repeat them in its other views.
    pub typed: Vec<u8>,
    /// Input bytes (typing, paste, or mouse report) were accepted for the
    /// shell this frame; the owner can let the shell's response paint
    /// immediately.
    pub input_sent: bool,
    /// A URL was clicked: the grid must not also treat the press as the start
    /// of a selection.
    pub link_clicked: bool,
    /// Alt+wheel asked for a font size change, in points.
    ///
    /// Zero for none. Kept as a request rather than applied here because the
    /// font size is the application's setting, shared by every view.
    pub zoom: i32,
    /// The committed line looked like a directory-changing shell command.
    ///
    /// Deliberately a flag, not the text: the app only needs to trigger one
    /// probe, and passwords must not travel any further than the terminal.
    pub cwd_command: bool,
    /// The notice strip was clicked, so the grid should take the keyboard.
    ///
    /// Returned as a request because the strip is drawn after the grid and
    /// does not hold its `Response`. Requesting focus on an id nothing
    /// registered - which is what the strip used to do - left egui to drop it
    /// at the next `end_pass`, so the "press Enter to reconnect" hint was true
    /// for no keypress at all and the keyboard was taken *away* from the
    /// terminal in the meantime.
    pub refocus: bool,
}

// ---------------------------------------------------------------------------
// Input plumbing
// ---------------------------------------------------------------------------

/// Input accepted before an asynchronous local backend is installed. The
/// installer flushes it in chunks, so this is the same budget the daemon
/// applies to a view's pending input.
const MAX_PENDING_INPUT: usize = 16 * 1024 * 1024;

fn send(
    backend: &Arc<Mutex<Option<Backend>>>,
    pending: &Arc<Mutex<Vec<u8>>>,
    bytes: Vec<u8>,
) -> bool {
    if bytes.is_empty() {
        return false;
    }
    // Keep the backend lock while appending: the installer takes the same
    // order (backend, then pending). If the lock were dropped here, input
    // could slip in after the installer flushed and before it stored the
    // backend, and then wait forever for another attach.
    let slot = backend.lock().unwrap();
    if let Some(b) = slot.as_ref() {
        b.send(bytes);
        return true;
    }
    let mut pending = pending.lock().unwrap();
    if pending.len().saturating_add(bytes.len()) > MAX_PENDING_INPUT {
        log::warn!("terminal input is waiting for a backend; dropping the excess");
        return false;
    }
    pending.extend_from_slice(&bytes);
    true
}

/// Scroll back to the live prompt, then write.
fn type_into(
    emu: &Arc<Mutex<Emulator>>,
    backend: &Arc<Mutex<Option<Backend>>>,
    pending: &Arc<Mutex<Vec<u8>>>,
    bytes: Vec<u8>,
) -> bool {
    emu.lock().unwrap().scroll_to_bottom();
    send(backend, pending, bytes)
}

/// Handle a key that the suggestion list owns, when it is open.
///
/// Returns true when the key was consumed, which keeps it from reaching the
/// shell: an Up that opened a suggestion must not also walk the shell's own
/// history, or the two lists would move at once.
fn take_suggestion_key(st: &mut State, event: &egui::Event) -> bool {
    if !st.suggesting {
        // Closed: every key belongs to the shell, including the arrows, which
        // is what keeps the shell's own history working.
        return false;
    }
    let egui::Event::Key {
        key,
        pressed: true,
        modifiers,
        ..
    } = event
    else {
        return false;
    };
    if modifiers.ctrl || modifiers.alt || modifiers.command {
        // Ctrl+C and friends still belong to the shell; only the bare keys that
        // navigate a list are taken.
        return false;
    }
    match key {
        egui::Key::ArrowDown => {
            st.pick = st.pick.saturating_add(1) % crate::history::SUGGESTIONS;
            st.pick_moved = true;
            true
        }
        egui::Key::ArrowUp => {
            st.pick = st
                .pick
                .checked_sub(1)
                .unwrap_or(crate::history::SUGGESTIONS - 1);
            st.pick_moved = true;
            true
        }
        // Tab and Enter both take the highlighted line: Tab is what a shell's
        // own completion answers to, and Enter is what the eye expects after
        // walking a list. The command is inserted, not run - a second Enter
        // sends it, which is how every completion behaves.
        egui::Key::Tab | egui::Key::Enter if st.pick_moved => {
            if let Some(history) = &st.history {
                let line = st.line.clone();
                let found = history
                    .lock()
                    .unwrap()
                    .matches(&line, crate::history::SUGGESTIONS);
                if let Some(picked) = found.get(st.pick.min(found.len().saturating_sub(1))) {
                    st.apply = Some(picked.clone());
                }
            }
            true
        }
        egui::Key::Escape => {
            st.suggesting = false;
            st.pick = 0;
            st.pick_moved = false;
            true
        }
        _ => false,
    }
}

fn mods_of(m: &Modifiers) -> Mods {
    Mods {
        ctrl: m.ctrl,
        alt: m.alt,
        shift: m.shift,
    }
}

/// Follow the line being typed, so a suggestion list knows what to match on.
///
/// This is deliberately a small model of a shell's line editor, not a faithful
/// one. It tracks the two things a suggestion needs - the text so far, and when
/// the line is finished - and treats everything else as the shell's business.
/// A user who moves the caret into the middle of a line will make this buffer
/// disagree with what is on screen; the caller checks that before showing
/// anything, so a disagreement costs a suggestion rather than sending the wrong
/// command.
///
/// The buffer is only ever an estimate. When Enter is pressed the screen is the
/// authority: see [`commit_line`].
fn track_line(st: &mut State, event: &egui::Event, held: Modifiers, emu: &Arc<Mutex<Emulator>>) {
    match event {
        // A `Text` produced while Ctrl or Alt is held is the side effect of a
        // chord, not typing. `Alt+[` switches tabs and also emits `Text("[")`;
        // recording that bracket is what put `[` and `]` into the history.
        egui::Event::Text(text) if held.ctrl || held.alt => {
            let _ = text;
        }
        egui::Event::Text(text) => {
            if st.line_origin.is_none() && !text.is_empty() {
                st.line_origin = caret_origin(emu);
            }
            append_tracked_line(st, text, true);
        }
        // A Chinese/IME commit is typing too, but it does not arrive as a
        // `Text` event. Without this arm every IME-entered command was sent to
        // the shell and never reached the history or the suggestions.
        egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
            if st.line_origin.is_none() && !text.is_empty() {
                st.line_origin = caret_origin(emu);
            }
            append_tracked_line(st, text, true);
        }
        egui::Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } => {
            let ctrl = modifiers.ctrl || modifiers.command;
            match key {
                egui::Key::Enter => commit_line(st, emu),
                egui::Key::Backspace => {
                    st.line.pop();
                    if st.line.is_empty() {
                        st.line_origin = None;
                        st.pasted = false;
                        st.tabbed = false;
                    }
                }
                // Ctrl+C and Ctrl+U both throw the line away in every shell
                // worth the name.
                _ if ctrl && matches!(key, egui::Key::C | egui::Key::U) => {
                    st.line.clear();
                    st.line_origin = None;
                    st.pasted = false;
                    st.tabbed = false;
                    st.suggesting = false;
                    st.pick = 0;
                    st.pick_moved = false;
                }
                // The shell's line editor moves the caret, and this buffer does
                // not follow it. Dropping the origin makes the next Enter read
                // the whole visible row instead of trusting a stale start, and
                // costs only a suggestion until the line is retyped.
                egui::Key::ArrowLeft | egui::Key::ArrowRight | egui::Key::Home | egui::Key::End => {
                    st.line_origin = None;
                }
                _ => {}
            }
        }
        egui::Event::Paste(text) => {
            // A paste is not typing: a certificate, a here-document body or a
            // block copied from a web page arrives this way, and none of them
            // is a command the user will type again. The line is still
            // followed so a later Enter clears it, but it is marked and never
            // filed in the history.
            st.pasted = true;
            if !text.contains('\n') {
                if st.line_origin.is_none() && !text.is_empty() {
                    st.line_origin = caret_origin(emu);
                }
                // `st.line` is only ever read to decide what a later Enter
                // filed, so a line too long to be a command does not need to be
                // held in full. Without a cap one paste parked the whole
                // clipboard here for as long as the prompt stayed open.
                append_tracked_line(st, text, false);
            }
        }
        _ => {}
    }
}

/// Append as much of `text` as fits in the tracked-line byte budget.
///
/// The budget is in bytes, while `chars()` is not, so each character's UTF-8
/// length is charged explicitly. `drop_controls` keeps the line model from
/// accepting control characters as typed text.
fn append_tracked_line(st: &mut State, text: &str, drop_controls: bool) {
    if st.line.len() >= MAX_TRACKED_LINE {
        return;
    }
    let room = MAX_TRACKED_LINE - st.line.len();
    let mut used = 0usize;
    for ch in text.chars() {
        if drop_controls && ch.is_control() {
            continue;
        }
        let width = ch.len_utf8();
        if used + width > room {
            break;
        }
        st.line.push(ch);
        used += width;
    }
}

/// Where the caret is now, with the grid width, for [`Emulator::typed_since`].
fn caret_origin(emu: &Arc<Mutex<Emulator>>) -> Option<(u16, u16, u16)> {
    let term = emu.lock().unwrap();
    let (row, col) = term.cursor();
    let (_, cols) = term.size();
    Some((row, col, cols))
}

/// Whether `seen` looks like a shell completion of `typed`.
///
/// The common case is a completed first token: `kvi --flag` becomes
/// `kvirsh --flag`. Requiring the tail to survive prevents a redrawn/masked
/// prompt from being mistaken for a command.
fn line_was_completed(typed: &str, seen: &str) -> bool {
    let Some((first, rest)) = typed.split_once(' ') else {
        return false;
    };
    !first.is_empty() && !rest.is_empty() && seen.starts_with(first) && seen.ends_with(rest)
}

/// File the finished line and clear the buffer.
///
/// The buffer is only an estimate of what the shell's line editor holds - a Tab
/// completion rewrites the line without telling us - so at Enter the screen is
/// read back from where the line started. That is what turns `kvi` followed by
/// `<Tab>` into `kvirsh` in the history instead of the fragment that was typed.
fn commit_line(st: &mut State, emu: &Arc<Mutex<Emulator>>) {
    let typed = std::mem::take(&mut st.line);
    let pasted = std::mem::replace(&mut st.pasted, false);
    let tabbed = std::mem::replace(&mut st.tabbed, false);
    let origin = st.line_origin.take();
    st.suggesting = false;
    st.pick = 0;
    st.pick_moved = false;
    if pasted {
        // A pasted `cd` is not history (the line is a script or a secret, and
        // nobody typed it), but it still moves the shell. Use it as a trigger
        // only; the path is never taken from this text.
        st.cwd_command = looks_like_directory_command(&typed);
        return;
    }
    // The directory trigger does not need the screen: it is a boolean that
    // only starts a probe, never a path. Keep it independent of the history
    // decision below, or a slow echo also loses `cd` following.
    let mut directory_command = looks_like_directory_command(&typed);
    let term = emu.lock().unwrap();
    // The screen answers with everything from the origin to the caret, prompt
    // included; the origin was taken at the prompt's end, so what comes back is
    // the command as the shell has it - Tab completion included.
    let seen = origin
        .and_then(|(row, col, cols)| {
            // A resize between the two moments makes the columns meaningless.
            let (_, now_cols) = term.size();
            (now_cols == cols).then_some((row, col))
        })
        .and_then(|origin| term.typed_since(origin))
        .unwrap_or_default();
    // An echo-off prompt (sudo, ssh, mysql) leaves the screen unchanged. The
    // buffer still holds the password, but filing it would put a secret in the
    // plaintext history file and the history window. The `cd` trigger is still
    // allowed: it is only a boolean probe request.
    if origin.is_some() && seen.trim().is_empty() && !typed.trim().is_empty() {
        st.cwd_command = directory_command;
        drop(term);
        return;
    }
    // History is written only when the screen proves the whole line. A remote
    // echo that is a true prefix of the local buffer is a slow link, not a
    // complete echo; record nothing, but keep the directory trigger. This is
    // deliberate: a password prompt that echoes one character is exactly a
    // prefix too, and history is plaintext once the vault is off.
    let line = if !typed.is_empty() && seen == typed {
        Some(seen)
    } else if tabbed
        && !typed.is_empty()
        && (seen.starts_with(typed.as_str()) || line_was_completed(&typed, &seen))
    {
        // A longer screen result is only a completion when the user asked for
        // one. Without this, unrelated output that happened to follow the
        // prompt could be filed as the command.
        Some(seen)
    } else {
        None
    };
    if let Some(line) = line.as_deref() {
        directory_command |= looks_like_directory_command(line);
    }
    drop(term);
    st.cwd_command = directory_command;
    let Some(line) = line else {
        return;
    };
    let Some(history) = &st.history else {
        return;
    };
    if !line.trim().is_empty() {
        history.lock().unwrap().push(&line);
    }
}

/// Whether a committed shell line may have changed the shell's directory.
///
/// This is a trigger, never a path parser. `cd` may be aliased, `cd -` needs
/// the old directory, `CDPATH` and variables are resolved by the shell, so the
/// caller runs one `/proc` probe instead of trusting the words. False
/// positives cost one probe; false negatives fall back to OSC 7.
fn looks_like_directory_command(line: &str) -> bool {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            current.push(ch);
            escaped = true;
            continue;
        }
        if let Some(open) = quote {
            current.push(ch);
            if ch == open {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                current.push(ch);
            }
            '\n' | ';' | '(' | ')' => {
                segments.push(std::mem::take(&mut current));
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                segments.push(std::mem::take(&mut current));
            }
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                segments.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    segments.push(current);
    segments
        .iter()
        .any(|segment| segment_starts_with_directory_command(segment))
}

fn segment_starts_with_directory_command(segment: &str) -> bool {
    let mut words = segment.split_whitespace().peekable();
    // Drop variable assignments and control words that can precede a command.
    while let Some(word) = words.peek().copied() {
        let word = word.trim_matches(|ch| matches!(ch, '"' | '\'' | '{' | '}'));
        if word.is_empty()
            || is_shell_assignment(word)
            || matches!(
                word,
                "then" | "do" | "else" | "elif" | "if" | "while" | "until" | "!" | "time"
            )
        {
            words.next();
            continue;
        }
        break;
    }
    let Some(first) = words.next() else {
        return false;
    };
    let first = first.trim_matches(|ch| matches!(ch, '"' | '\'' | '{' | '}'));
    if matches!(first, "builtin" | "command") {
        let Some(second) = words.next() else {
            return false;
        };
        let second = second.trim_matches(|ch| matches!(ch, '"' | '\'' | '{' | '}'));
        return matches!(second, "cd" | "pushd" | "popd");
    }
    matches!(first, "cd" | "pushd" | "popd")
}

fn is_shell_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

// ---------------------------------------------------------------------------
// Colour mapping
// ---------------------------------------------------------------------------

fn ansi(palette: &Palette, index: u8, bold: bool) -> Color32 {
    let idx = if bold && index < 8 { index + 8 } else { index };
    match idx {
        0..=15 => {
            let [r, g, b] = palette.ansi[idx as usize];
            Color32::from_rgb(r, g, b)
        }
        16..=231 => {
            let n = idx - 16;
            let steps: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let (r, g, b) = (n / 36, (n % 36) / 6, n % 6);
            Color32::from_rgb(steps[r as usize], steps[g as usize], steps[b as usize])
        }
        _ => {
            let v = (8 + (idx as u16 - 232) * 10).min(255) as u8;
            Color32::from_rgb(v, v, v)
        }
    }
}

fn resolve(color: Color, palette: &Palette, foreground: bool, bold: bool) -> Color32 {
    match color {
        Color::Default => {
            if foreground {
                rgb(palette.foreground)
            } else {
                rgb(palette.background)
            }
        }
        Color::Idx(index) => ansi(palette, index, bold),
        Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
    }
}

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

/// Everything that distinguishes one run of cells from the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    fg: Color32,
    bg: Color32,
    bold: bool,
    italic: bool,
    dim: bool,
    underline: bool,
    selected: bool,
    /// True when the cell is drawn by a glyph meant to fill it, which is
    /// laid out with the other such glyphs of the row: see [`fills_cell`].
    fills: bool,
}

/// The two jobs the glyphs of one row are laid out in: the letters, and the
/// glyphs that are drawn as their whole cell.
const LETTERS: usize = 0;
const CELLS: usize = 1;

/// Which of the two a run of cells belongs to.
fn the_job(fills: bool) -> usize {
    if fills {
        CELLS
    } else {
        LETTERS
    }
}

/// Whether `ch` is drawn as the cell it stands in rather than as a mark on the
/// baseline.
///
/// The blocks and shades a progress bar is built from are cut to fill a cell
/// from floor to ceiling, which is more than a line of text asks for: Consolas
/// inks the shade behind a bar a sixth of a row past the top of it and still
/// stops short of the floor. Laid out beside the letters they bleed into the rows
/// either side, so a dashboard bar arrives with its background painted across
/// the words above it. They are grouped and drawn apart instead, standing on the
/// floor of their own row.
fn fills_cell(ch: char) -> bool {
    (0x2580..=0x259f).contains(&(ch as u32))
}

/// Whether a glyph that fills its cell hangs from the ceiling of it rather than
/// standing on the floor.
///
/// Four glyphs of the block range are drawn from the top of the cell down: the
/// upper half block, the upper eighth, and the two quadrants that have nothing
/// under the middle line. For those the edge that has to meet the cell is the
/// top one. Every other block, shade, eighth and quadrant is bounded below by
/// the floor of the cell, which is where the row has to put it.
fn hangs_from_the_ceiling(ch: char) -> bool {
    matches!(ch, '\u{2580}' | '\u{2594}' | '\u{2598}' | '\u{259d}')
}

/// How far a group of cells may be laid out before the pen is snapped back onto
/// the grid, in points.
const MAX_DRIFT: f32 = 0.25;

/// The advance each character is expected to cost, in points.
///
/// Only the tables inside the font know that, and a character the terminal face
/// does not own is not in them: it comes from a fallback face, or from the box
/// egui paints when no face has it at all. A guess is good enough to decide where
/// a group of cells ends, which is all it is used for - the width a group actually
/// takes is measured before the pen moves on.
#[derive(Default)]
struct Guesses {
    size: f32,
    advances: HashMap<char, f32>,
}

impl Guesses {
    /// The advance `ch` is expected to cost at `font.size`, looked up once.
    fn guess(&mut self, ctx: &Context, font: &FontId, ch: char) -> f32 {
        if self.size != font.size {
            self.size = font.size;
            self.advances.clear();
        }
        if let Some(advance) = self.advances.get(&ch) {
            return *advance;
        }
        let advance = ctx.fonts_mut(|fonts| fonts.glyph_width(font, ch));
        self.advances.insert(ch, advance);
        advance
    }
}

/// Append one run of cells to whichever of the two jobs it belongs to, closing a
/// group as soon as the glyphs drift off the grid so that a wide fallback glyph,
/// or a missing one, cannot take the rest of the row with it.
#[allow(clippy::too_many_arguments)]
fn append_cells(
    jobs: &mut [LayoutJob; 2],
    fills: bool,
    guesses: &mut Guesses,
    ctx: &Context,
    font: &FontId,
    cell_x: f32,
    cells: &[(char, u16)],
    format: TextFormat,
) {
    let mut text = String::new();
    let mut guessed = 0.0;
    let mut allotted = 0.0;
    for &(ch, count) in cells {
        let advance = guesses.guess(ctx, font, ch);
        let budget = cell_x * f32::from(count);
        // Nothing is known about a character the tables have no advance for.
        let unknown = advance <= 0.0;
        if !text.is_empty()
            && (unknown || (guessed + advance - allotted - budget).abs() > MAX_DRIFT)
        {
            close_group(jobs, fills, ctx, &text, allotted, &format);
            text.clear();
            guessed = 0.0;
            allotted = 0.0;
        }
        text.push(ch);
        guessed += advance.max(0.0);
        allotted += budget;
        if unknown {
            close_group(jobs, fills, ctx, &text, allotted, &format);
            text.clear();
            guessed = 0.0;
            allotted = 0.0;
        }
    }
    if !text.is_empty() {
        close_group(jobs, fills, ctx, &text, allotted, &format);
    }
}

/// Lay `text` out once to learn how wide it really is, then append it with just
/// enough space in front of its neighbour to leave the pen on a cell boundary.
///
/// Only one of the two jobs gets the glyphs; the other is walked past all the
/// same, because the two pens have to go on agreeing about where a column is.
fn close_group(
    jobs: &mut [LayoutJob; 2],
    fills: bool,
    ctx: &Context,
    text: &str,
    allotted: f32,
    format: &TextFormat,
) {
    let mut measured = LayoutJob::default();
    measured.append(text, 0.0, format.clone());
    let width = ctx.fonts_mut(|fonts| fonts.layout_job(measured)).size().x;
    jobs[the_job(fills)].append(text, allotted - width, format.clone());
    jobs[the_job(!fills)].append("", allotted, format.clone());
}

/// egui centres fallback faces within the primary face's line box. A terminal
/// instead needs one baseline, even when Chinese or emoji come from another
/// face. Move both the glyph positions and their already tessellated vertices;
/// changing only the positions would leave the painted text where it was.
/// Keep egui's cached galley untouched, and avoid a copy for aligned Latin rows.
fn align_baseline(galley: &mut Arc<egui::Galley>, baseline: f32) {
    if galley.rows.iter().all(|row| {
        row.glyphs
            .iter()
            .all(|glyph| (glyph.pos.y - baseline).abs() < 0.001)
    }) {
        return;
    }
    let galley = Arc::make_mut(galley);
    galley.mesh_bounds = Rect::NOTHING;
    for placed in &mut galley.rows {
        let row = Arc::make_mut(&mut placed.row);
        for index in 0..row.glyphs.len() {
            let glyph = row.glyphs[index];
            let shift = baseline - glyph.pos.y;
            let start = glyph.first_vertex as usize;
            // Whitespace has no vertices; its range ends at the next glyph's
            // start just like any other glyph. Decorations are painted apart.
            let end = row
                .glyphs
                .get(index + 1)
                .map_or(row.visuals.glyph_vertex_range.end, |next| {
                    next.first_vertex as usize
                });
            for vertex in &mut row.visuals.mesh.vertices[start..end] {
                vertex.pos.y += shift;
            }
            row.glyphs[index].pos.y = baseline;
        }
        row.visuals.mesh_bounds = row.visuals.mesh.calc_bounds();
        galley.mesh_bounds |= row.visuals.mesh_bounds.translate(placed.pos.to_vec2());
    }
}

#[allow(clippy::too_many_arguments)]
/// Paint the time each visible row was written, in the gutter left of the grid.
///
/// The stamps live beside the grid rather than inside it, so the text a program
/// wrote is exactly what is on screen - writing into the grid would corrupt
/// output a program may read back. A row with no stamp is left blank rather
/// than filled with a guess.
fn paint_stamps(
    painter: &Painter,
    well: Rect,
    cells: Rect,
    style: &Style<'_>,
    stamps: &std::collections::VecDeque<std::time::SystemTime>,
    rows: u16,
    scroll_offset: usize,
) {
    if stamps.is_empty() || style.grid.cell.x <= 0.0 {
        return;
    }
    let cell = style.grid.cell;
    let colour = rgb(style.palette.foreground).gamma_multiply(0.45);
    // The newest stamp is the row the shell last wrote. The view may be
    // scrolled back, so the page starts that many stamps from the end.
    let total = stamps.len();
    let page_end = total.saturating_sub(scroll_offset);
    let page_start = page_end.saturating_sub(rows as usize);
    // A screenful printed in one go shares a timestamp, so the rows in front of
    // the eye almost always repeat the same clock. Formatting once per distinct
    // moment rather than once per row keeps this off the frame's hot path.
    let mut last: Option<(std::time::SystemTime, String)> = None;
    for (index, at) in stamps
        .iter()
        .skip(page_start)
        .take(rows as usize)
        .enumerate()
    {
        let y = cells.min.y + index as f32 * cell.y + cell.y * 0.5;
        if last.as_ref().map(|(when, _)| when) != Some(at) {
            last = Some((*at, format!("[{}]", crate::util::clock_time(*at))));
        }
        let text = last.as_ref().map(|(_, text)| text.as_str()).unwrap_or("");
        painter.text(
            Pos2::new(well.left() + 2.0, y),
            Align2::LEFT_CENTER,
            text,
            FontId::proportional(9.5),
            colour,
        );
    }
}

fn paint(
    painter: &Painter,
    ctx: &Context,
    rect: Rect,
    term: &Emulator,
    style: &Style<'_>,
    guesses: &mut Guesses,
    selection: Option<Selection>,
    rows: u16,
    cols: u16,
    scroll_offset: usize,
    focused: bool,
) {
    let default_bg = rgb(style.palette.background);
    let default_fg = rgb(style.palette.foreground);
    let selection_bg = rgb(style.palette.selection);
    let cell = style.grid.cell;
    // A row is usually taller than the text in it. The glyphs keep their own
    // height and take the middle of the band - the middle of their ink, not of
    // the box egui laid them out in - so the block cursor, which fills the
    // cell, has the text it stands for in the middle of it.
    let inset = style.grid.inset;
    let screen = term.screen();
    let mut cells: Vec<(char, u16)> = Vec::new();

    for row in 0..rows {
        let y = rect.min.y + row as f32 * cell.y;
        let mut jobs = [LayoutJob::default(), LayoutJob::default()];
        let mut col = 0u16;
        while col < cols {
            let Some(first) = screen.cell(row, col) else {
                col += 1;
                continue;
            };
            let run = run_style(first, style.palette, selection, row, col);
            let start = col;
            cells.clear();
            while col < cols {
                let Some(c) = screen.cell(row, col) else {
                    break;
                };
                if c.is_wide_continuation() {
                    // The glyph was already emitted by the cell on its left.
                    col += 1;
                    continue;
                }
                if run_style(c, style.palette, selection, row, col) != run {
                    break;
                }
                // A wide glyph owns its own cell and the one that follows it.
                let wide = col.checked_add(1).is_some_and(|next| {
                    screen
                        .cell(row, next)
                        .is_some_and(|following| following.is_wide_continuation())
                });
                let count = if wide { 2 } else { 1 };
                match c.contents().chars().next() {
                    Some(ch) => cells.push((ch, count)),
                    None => cells.push((' ', count)),
                }
                col += count;
            }
            if cells.is_empty() {
                continue;
            }

            let x = rect.min.x + start as f32 * cell.x;
            let width = (col - start) as f32 * cell.x;
            let box_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, cell.y));
            if run.selected {
                painter.rect_filled(box_rect, 0.0, selection_bg);
            } else if run.bg != default_bg {
                painter.rect_filled(box_rect, 0.0, run.bg);
            }
            if run.underline {
                // Struck just under the letters rather than at the foot of the
                // cell, so it stays with the text as the row grows taller.
                painter.hline(
                    x..=x + width,
                    y + style.grid.baseline + style.grid.descent * 0.5,
                    Stroke::new(1.0, run.fg),
                );
            }

            let font_id = style.font.clone();
            let color = if run.selected { default_bg } else { run.fg };
            let color = if run.dim {
                color.linear_multiply(0.65)
            } else {
                color
            };
            append_cells(
                &mut jobs,
                run.fills,
                guesses,
                ctx,
                &style.font,
                cell.x,
                &cells,
                TextFormat {
                    font_id,
                    color,
                    italics: run.italic,
                    ..TextFormat::default()
                },
            );
        }

        // The glyphs that fill a cell reach past the row they stand in, and a bar
        // whose ink is let out of its row paints its background across the words
        // above it and the words below. Every terminal cuts a cell to the grid it
        // is drawn on, and so does this one - of those glyphs alone, because a
        // row of letters is measured to sit in the middle of the band and asks to
        // be allowed past it when the band is squeezed shorter than the face.
        let band = Rect::from_min_size(Pos2::new(rect.min.x, y), Vec2::new(rect.width(), cell.y));
        for fills in [false, true] {
            let job = std::mem::take(&mut jobs[the_job(fills)]);
            if job.text.is_empty() {
                continue;
            }
            // Whatever stands on the floor of a cell among them decides which
            // edge of the row the run is measured from: a run of nothing but
            // upper halves has no bottom edge to aim at.
            let on_the_floor = job.text.chars().any(|ch| !hangs_from_the_ceiling(ch));
            let mut galley = painter.layout_job(job);
            if !fills {
                align_baseline(&mut galley, style.grid.baseline - inset);
            }
            // The glyphs that fill a cell are measured against the cell rather
            // than against the line they stand in: left on the baseline an eighth
            // block hangs into the row below, and a bar misses the floor.
            let ink = galley.mesh_bounds;
            let at = match (fills, on_the_floor, ink.is_finite()) {
                (true, true, true) => Pos2::new(rect.min.x, y + cell.y - ink.max.y),
                (true, false, true) => Pos2::new(rect.min.x, y - ink.min.y),
                _ => Pos2::new(rect.min.x, y + inset),
            };
            if fills {
                painter.with_clip_rect(band).galley(at, galley, default_fg);
            } else {
                painter.galley(at, galley, default_fg);
            }
        }
    }

    // The cursor belongs to the live screen, not to scrollback.
    let state = term.state();
    if scroll_offset == 0 && !state.hide_cursor && (style.cursor_on || !focused) {
        let (crow, ccol) = term.cursor();
        if crow < rows && ccol < cols {
            let at = Rect::from_min_size(
                Pos2::new(
                    rect.min.x + ccol as f32 * cell.x,
                    rect.min.y + crow as f32 * cell.y,
                ),
                cell,
            )
            .shrink(1.0);
            let color = rgb(style.palette.cursor);
            if focused {
                painter.rect_filled(at, 0.0, color);
            } else {
                painter.rect_stroke(at, 0.0, Stroke::new(1.0, color), StrokeKind::Middle);
            }
        }
    }
}

fn run_style(
    c: &vt100::Cell,
    palette: &Palette,
    selection: Option<Selection>,
    row: u16,
    col: u16,
) -> Run {
    // Resolve defaults and bold against their original roles before swapping:
    // inverse default ink must become the default ground, not light ink again.
    let fg = resolve(c.fgcolor(), palette, true, c.bold());
    let bg = resolve(c.bgcolor(), palette, false, false);
    let (fg, bg) = if c.inverse() { (bg, fg) } else { (fg, bg) };
    Run {
        fg,
        bg,
        bold: c.bold(),
        italic: c.italic(),
        dim: c.dim(),
        underline: c.underline(),
        selected: selection.is_some_and(|s| s.contains(row, col)),
        fills: c.contents().chars().next().is_some_and(fills_cell),
    }
}
// ---------------------------------------------------------------------------
// Widget
// ---------------------------------------------------------------------------

/// The strip a finished session is announced in, in points.
const STRIP: f32 = 30.0;

/// How many columns the timestamp gutter takes from the left of the grid.
///
/// `[10:03:35] ` is ten characters, plus one for the gap before the text.
const GUTTER_COLS: f32 = 11.0;

/// What a terminal says about a session that is no longer running.
///
/// A grid that only stops moving is easily mistaken for one that is still
/// thinking, so a dead session gets the bottom of the well to say so in, and
/// the button that starts the whole thing over.
pub struct Notice {
    /// Why the session is over: drawn in `tone`.
    pub text: String,
    /// Label of the button that opens the session again.
    pub action: Option<String>,
    /// The colour of the message: grey for a clean exit, red for a failure.
    pub tone: Color32,
}

/// Draw one terminal and read its input.
///
/// `notice` is what the owner of the session wants said about it no longer
/// running. It gets the bottom strip of the well, and its button comes back as
/// [`Output::restart`].
pub fn show(
    ui: &mut Ui,
    emu: &Arc<Mutex<Emulator>>,
    backend: &Arc<Mutex<Option<Backend>>>,
    pending: &Arc<Mutex<Vec<u8>>>,
    st: &mut State,
    style: &Style<'_>,
    notice: Option<&Notice>,
) -> (Output, egui::Response) {
    let mut out = Output::default();

    // ---- geometry -------------------------------------------------------
    // A session that is over gets the bottom of the well to say so in. The strip
    // comes off the grid rather than being painted over it: a reason with a row
    // of glyphs through it is worth less than a row of scrollback. A window too
    // short to spare one is a window with the notice left out rather than one
    // whose grid is squeezed to nothing.
    let room = ui.available_size_before_wrap();
    let notice = notice.filter(|_| room.y > 5.0 * STRIP);
    let strip = if notice.is_some() { STRIP } else { 0.0 };
    let available = room - Vec2::new(2.0 * style.pad, 2.0 * style.pad + strip);
    // The gutter comes out of the width before the column count is worked out,
    // so the shell is told a width that matches what is actually painted.
    let gutter_width = if st.show_marks {
        GUTTER_COLS * style.grid.cell.x
    } else {
        0.0
    };
    let fits = Vec2::new(
        (available.x - gutter_width).max(style.grid.cell.x),
        available.y,
    );
    let (want_cols, want_rows) = fit(fits, style.grid.cell);
    let (rows, cols) = {
        let mut term = emu.lock().unwrap();
        let (cell_width, cell_height) = cell_pixels(style.grid.cell, ui.ctx().pixels_per_point());
        term.set_cell_pixels(cell_width, cell_height);
        if (want_cols, want_rows) != term.size() {
            out.resized = Some(term.resize(want_rows, want_cols));
        }
        term.size()
    };

    let span = Vec2::new(
        cols as f32 * style.grid.cell.x,
        rows as f32 * style.grid.cell.y,
    );
    // The widget is as wide as the grid *plus* the gutter. `span.x` already
    // describes only the columns, because `fits` above had the gutter taken out
    // before the count was worked out - subtracting it again here would paint
    // the last eleven columns outside the widget and clip them.
    let size = Vec2::new(
        (span.x + gutter_width)
            .min(available.x)
            .max(style.grid.cell.x),
        span.y.min(available.y).max(style.grid.cell.y),
    ) + Vec2::new(2.0 * style.pad, 2.0 * style.pad + strip);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let menu_open = response.context_menu_opened() || response.secondary_clicked();
    let ready = backend.lock().unwrap().is_some();
    let can_focus =
        ui.is_enabled() && !menu_open && ui.memory(|mem| mem.is_above_modal_layer(ui.layer_id()));
    let requested_focus = st.want_focus;
    if can_focus
        && (requested_focus
            || (ready && !st.connected_focus)
            || response.clicked_by(egui::PointerButton::Primary))
    {
        st.want_focus = false;
        st.connected_focus |= ready;
        response.request_focus();
    }
    // A request made in this frame may only become `response.has_focus()` on
    // the next one. Treat the view as focused now, or the very key or paste
    // that asked for focus is dropped - clicking a terminal and typing
    // immediately lost the first character.
    let focused = can_focus && (response.has_focus() || requested_focus);
    st.focused_id = Some(response.id);
    if !focused || response.gained_focus() {
        st.ime = Composition::default();
        st.ime_spot = None;
        st.ime_composing = false;
    }
    // The cells live inside a rounded well: the padding keeps the first column
    // off the border and the radius keeps the corner from cutting glyphs.
    let well = Rect::from_min_size(
        rect.min + Vec2::splat(style.pad),
        rect.size() - Vec2::splat(2.0 * style.pad),
    );
    // The notice takes the last `strip` points of the well and the cells stop
    // above it, so a pointer reaching for the button cannot select a cell that
    // is no longer there. The wheel still scrolls from anywhere in the widget,
    // notice included.
    let cells = Rect::from_min_size(well.min, well.size() - Vec2::new(0.0, strip));
    // The timestamp gutter takes columns off the left of the well. The grid is
    // drawn to the right of it and the shell is told a correspondingly narrower
    // width, so nothing is ever painted over a glyph: the terminal really is
    // that many columns narrower while the times are showing.
    let gutter = if st.show_marks {
        GUTTER_COLS * style.grid.cell.x
    } else {
        0.0
    };
    let cells = Rect::from_min_size(
        Pos2::new(cells.left() + gutter, cells.top()),
        Vec2::new(
            (cells.width() - gutter).max(style.grid.cell.x),
            cells.height(),
        ),
    );
    ui.painter().rect(
        rect,
        style.radius,
        rgb(style.palette.background),
        (1.0, style.border),
        StrokeKind::Inside,
    );

    // A terminal owns its keys: Tab is shell completion, the arrows are history
    // and cursor movement, Escape cancels. Tell egui not to spend them on
    // keyboard focus navigation while this grid holds the focus.
    if focused {
        ui.memory_mut(|mem| {
            mem.set_focus_lock_filter(
                response.id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
    }

    if let Some(notice) = notice {
        out.restart = notice_strip(ui, notice, style, well, strip, focused, &mut out.refocus);
    }
    // ---- scrollbar ------------------------------------------------------
    // A terminal with history needs a thumb that says how much of it there is
    // and where in it the user is standing: without one, scrolling back looks
    // exactly like a screen that stopped updating.
    if scrollbar(ui, emu, cells, rows) {
        ui.ctx().request_repaint();
    }
    let (term_state, alternate_generation) = {
        let term = emu.lock().unwrap();
        (term.state(), term.alternate_generation())
    };
    if alternate_generation != st.alternate_generation {
        // Entering vim/less/top must discard the shell line even if the
        // program starts without a keyboard event of its own. The generation
        // also catches a full-screen program that entered and left between
        // two draws.
        st.line.clear();
        st.line_origin = None;
        st.pasted = false;
        st.tabbed = false;
        st.suggesting = false;
        st.pick = 0;
    }
    st.alternate_generation = alternate_generation;
    st.alternate_screen = term_state.alternate_screen;

    // A clipboard read started by a previous frame may have landed. The UI
    // never waits for `arboard`: a slow owner used to park the whole window
    // for two seconds.
    if let Some(text) = st.poll_clipboard() {
        st.note_paste();
        if type_into(emu, backend, pending, InputEncoder(term_state).paste(&text)) {
            out.input_sent = true;
        }
    }

    // ---- pointer --------------------------------------------------------
    let pointer = ui.input(|i| i.pointer.clone());
    let hover = response.hover_pos();
    if response.middle_clicked() {
        st.request_clipboard();
    }

    let modifiers = ui.input(|i| i.modifiers);
    // Right-click pastes when the setting says so; Shift+right-click is the
    // way back to the menu, which is why the menu keeps working either way.
    if style.right_click_paste && !modifiers.shift && response.secondary_clicked() {
        st.request_clipboard();
    }
    // A press belongs to us only when it started inside the grid; a release
    // belongs to us whenever we are still holding our own drag state.
    let started_inside = !menu_open && pointer.press_origin().is_some_and(|p| rect.contains(p));
    let active_cell = pointer
        .interact_pos()
        .or(hover)
        .and_then(|p| cell_at(cells, style.grid.cell, p));

    // ---- links ----------------------------------------------------------
    // A URL under the pointer turns into a hand, and Ctrl+click opens it. The
    // click is only taken when it really is a link, so Ctrl+click still starts
    // a selection anywhere else on the grid.
    let link = hover.and_then(|pos| link_at(emu, cells, style.grid.cell, pos));
    if let Some(link) = &link {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        response.clone().on_hover_text(&link.url);
        if modifiers.ctrl && pointer.primary_clicked() {
            ui.ctx().open_url(egui::OpenUrl::new_tab(&link.url));
            out.link_clicked = true;
        }
    }
    let _ = &link;

    if started_inside && !out.link_clicked {
        if let Some(cell) = active_cell {
            let mods = mods_of(&modifiers);
            if pointer.primary_pressed() {
                st.selection = None;
                st.reported_button = None;
                st.dragging = false;
                if term_state.mouse_mode != MouseProtocolMode::None {
                    st.reported_button = Some(MOUSE_LEFT);
                    st.last_cell = Some(cell);
                    out.input_sent |= type_report(
                        backend,
                        pending,
                        &term_state,
                        MouseReport::Press { button: MOUSE_LEFT },
                        cell,
                        mods,
                    );
                } else {
                    st.selection = Some(Selection {
                        start: cell,
                        end: cell,
                    });
                    st.dragging = true;
                }
            } else {
                let button = if pointer.secondary_pressed() {
                    Some(MOUSE_RIGHT)
                } else if pointer.button_pressed(egui::PointerButton::Middle) {
                    Some(MOUSE_MIDDLE)
                } else {
                    None
                };
                if let Some(button) = button {
                    if term_state.mouse_mode != MouseProtocolMode::None {
                        st.reported_button = Some(button);
                        st.last_cell = Some(cell);
                        out.input_sent |= type_report(
                            backend,
                            pending,
                            &term_state,
                            MouseReport::Press { button },
                            cell,
                            mods,
                        );
                    }
                }
            }
        }
    }
    if st.dragging || st.reported_button.is_some() {
        // Keep tracking even if the pointer wanders off the last row.
        if let Some(cell) = active_cell {
            if let Some(button) = st.reported_button {
                if st.last_cell != Some(cell) {
                    st.last_cell = Some(cell);
                    out.input_sent |= type_report(
                        backend,
                        pending,
                        &term_state,
                        MouseReport::Drag { button },
                        cell,
                        mods_of(&modifiers),
                    );
                }
            } else if let Some(sel) = &mut st.selection {
                sel.end = cell;
            }
        }
    }

    if pointer.any_released() && (st.dragging || st.reported_button.is_some()) {
        let mods = mods_of(&modifiers);
        if let Some(button) = st.reported_button.take() {
            if let Some(cell) = st.last_cell.take() {
                out.input_sent |= type_report(
                    backend,
                    pending,
                    &term_state,
                    MouseReport::Release,
                    cell,
                    mods,
                );
                let _ = button;
            }
        } else if let Some(sel) = st.selection.take() {
            let deliberate = pointer.button_double_clicked(egui::PointerButton::Primary)
                || pointer.button_triple_clicked(egui::PointerButton::Primary);
            let sel = widen(emu, sel, &pointer);
            if sel.is_empty() && !deliberate {
                // A plain click: clear the old selection.
            } else {
                st.selection = Some(sel);
                // The selection stays on screen either way; the setting only
                // decides whether letting go of the drag also copies it.
                if style.copy_on_select {
                    let text = emu.lock().unwrap().text_between(sel.start, sel.end);
                    if !text.is_empty() {
                        out.copy = Some(text);
                    }
                }
            }
        }
        st.dragging = false;
    }
    // ---- wheel ----------------------------------------------------------
    let hovered = ui.input(|i| i.pointer.hover_pos().is_some_and(|p| rect.contains(p)));
    if hovered {
        // The wheel is read from the raw events, not from `smooth_scroll_delta`.
        //
        // egui treats ctrl+wheel as a zoom gesture and moves it out of
        // `smooth_scroll_delta` into `zoom_factor_delta` - so with Ctrl held the
        // scroll delta is exactly zero, and a terminal asking for it saw nothing
        // at all. Ctrl+wheel was reported dead for that reason. The raw events
        // are still in `i.events`, so the notches are counted there.
        let (line_notches, points, ctrl) = ui.input(|i| {
            let mut line_notches = 0i32;
            let mut points = 0.0f32;
            for event in &i.events {
                if let egui::Event::MouseWheel { unit, delta, .. } = event {
                    match unit {
                        egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => {
                            line_notches += delta.y.signum() as i32;
                        }
                        egui::MouseWheelUnit::Point => points += delta.y,
                    }
                }
            }
            (line_notches, points, i.modifiers.ctrl)
        });
        let scroll = ui.input(|i| i.smooth_scroll_delta).y;
        // Ctrl turns the wheel into a font size control, the gesture every
        // browser and editor uses. Without the modifier the wheel is
        // scrollback. Ctrl rather than Alt because Alt+wheel belongs to the
        // program in the terminal - vim, tmux and less all bind it - while
        // Ctrl+wheel is already the zoom key everywhere else on the desktop.
        if ctrl {
            // A mouse reports `Line` notches; a touchpad reports many small
            // `Point` deltas. Count whole notches from the accumulated points
            // so a flick cannot take the font from 14 to 35 in one gesture.
            out.zoom += line_notches + wheel_notches(&mut st.wheel_points, points);
        } else if scroll.abs() > 1.0 {
            let lines = (scroll / style.grid.cell.y).trunc() as isize;
            if lines != 0 {
                if term_state.mouse_mode != MouseProtocolMode::None {
                    // vim, less and tmux asked for mouse reports: the wheel
                    // belongs to them, and scrolling the local scrollback at
                    // the same time would move the view away from the cursor.
                    if let Some(cell) = active_cell
                        .or_else(|| hover.and_then(|p| cell_at(cells, style.grid.cell, p)))
                    {
                        let button = if lines > 0 {
                            MOUSE_WHEEL_UP
                        } else {
                            MOUSE_WHEEL_DOWN
                        };
                        for _ in 0..lines.unsigned_abs().min(16) {
                            out.input_sent |= type_report(
                                backend,
                                pending,
                                &term_state,
                                MouseReport::Press { button },
                                cell,
                                mods_of(&modifiers),
                            );
                        }
                    }
                } else {
                    // The selection is stored in visible rows. Once the
                    // viewport moves those rows no longer name the same text,
                    // so a later Copy would take the wrong cells.
                    st.selection = None;
                    emu.lock().unwrap().scroll(lines);
                    ui.ctx().request_repaint();
                }
            }
        }
    }

    // ---- keyboard -------------------------------------------------------
    if focused {
        keyboard(
            ui,
            emu,
            backend,
            pending,
            st,
            term_state,
            &mut out,
            style.report_input,
        );
    }

    // Paint after input so a drag's new endpoint is visible in this frame,
    // even when the pointer stops moving before the next repaint.
    {
        let term = emu.lock().unwrap();
        paint(
            &ui.painter_at(rect),
            ui.ctx(),
            cells,
            &term,
            style,
            &mut st.guesses,
            st.selection,
            rows,
            cols,
            term.scroll_offset,
            focused,
        );
        if st.show_marks {
            paint_stamps(
                &ui.painter_at(rect),
                well,
                cells,
                style,
                term.stamps(),
                rows,
                term.scroll_offset,
            );
        }
        if focused && ui.memory(|mem| mem.owns_ime_events(response.id)) {
            ime_output(
                ui,
                cells,
                term.cursor(),
                style,
                &st.ime,
                &mut st.ime_spot,
                &mut st.ime_composing,
            );
        }
        if focused {
            // Whether the caret sits on a plain shell prompt. Asked while the
            // emulator lock is still held; `suggestions` only gets the mode
            // flags, which cannot tell a shell from a TUI drawn in the normal
            // screen.
            let on_prompt = term.prompt_line().is_some();
            suggestions(
                ui,
                cells,
                term.cursor(),
                style,
                st,
                term_state,
                term.scroll_offset,
                on_prompt,
            );
        }
    }

    // A suggestion clicked this frame is written now rather than next frame:
    // the list is drawn after the keyboard has been read, so waiting would
    // leave the click looking unresponsive. Done outside the emulator lock
    // above, because writing to the shell takes it again.
    if let Some(line) = st.apply.take() {
        let mut bytes = vec![0x7f; st.line.chars().count()];
        st.line.clear();
        st.suggesting = false;
        st.pick = 0;
        st.pick_moved = false;
        bytes.extend_from_slice(line.as_bytes());
        st.line.push_str(&line);
        let sent = type_into(emu, backend, pending, bytes.clone());
        if sent {
            out.input_sent = true;
        }
        if style.report_input {
            out.typed = bytes;
        }
    }

    // The strip's click becomes a focus request on the grid's own id, which is
    // a widget egui knows about - `request_focus` on it survives the pass.
    if out.refocus {
        out.refocus = false;
        st.want_focus = true;
        response.request_focus();
    }

    out.cwd_command = std::mem::take(&mut st.cwd_command);
    (out, response)
}

/// Preedit stays local; the shell only receives the committed UTF-8 text.
/// Publish the live cursor position so the OS can place its candidate window.
/// Draw the history suggestions under the cursor.
///
/// The list is anchored one cell below the caret, the way a shell's own
/// completion appears, and it is drawn as its own layer so it can hang over
/// the rows below without disturbing the grid.
///
/// It stays shut unless every one of these holds: the shell is not running a
/// full-screen program (whose screen the list would scribble over), something
/// has been typed, the list has something to offer, and nothing is scrolling
/// back to look at history.
fn suggestions(
    ui: &Ui,
    cells: Rect,
    (row, col): (u16, u16),
    style: &Style<'_>,
    st: &mut State,
    term_state: TermState,
    scroll_offset: usize,
    on_prompt: bool,
) {
    st.suggesting = false;
    // A full-screen program owns every cell of the screen; a list drawn over it
    // would be scribbling inside someone else's picture. Scrolled-back output
    // is the same problem in a quieter form: the caret is not where the list
    // would be anchored.
    if term_state.alternate_screen || scroll_offset > 0 {
        st.pick = 0;
        return;
    }
    if !st.suggest {
        st.pick = 0;
        return;
    }
    // Not a shell prompt: qoder, claude code and other full-screen programs
    // draw their own input box in the *normal* screen, so `alternate_screen`
    // above does not cover them. The list would land inside their UI.
    if !on_prompt {
        st.pick = 0;
        return;
    }
    let Some(history) = &st.history else {
        return;
    };
    if st.line.trim().is_empty() {
        return;
    }
    let matches = history
        .lock()
        .unwrap()
        .matches(&st.line, crate::history::SUGGESTIONS);
    if matches.is_empty() {
        st.pick = 0;
        return;
    }
    st.suggesting = true;
    let pick = st.pick.min(matches.len() - 1);
    st.pick = pick;

    let cell = style.grid.cell;
    let anchor = Pos2::new(
        (cells.left() + col as f32 * cell.x).min(cells.right() - cell.x),
        (cells.top() + (row + 1) as f32 * cell.y).min(cells.bottom()),
    );
    let to_global = ui
        .ctx()
        .layer_transform_to_global(ui.layer_id())
        .unwrap_or_default();
    let anchor = to_global * anchor;

    let mut apply = None;
    egui::Area::new(egui::Id::new(("history-suggest", ui.id())))
        .order(egui::Order::Tooltip)
        .fixed_pos(anchor)
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style())
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(4, 4))
                .show(ui, |ui| {
                    ui.set_min_width(220.0);
                    for (index, line) in matches.iter().enumerate() {
                        let chosen = index == pick;
                        let text = egui::RichText::new(line).monospace().size(12.0);
                        if ui.selectable_label(chosen, text).clicked() {
                            apply = Some(line.clone());
                        }
                    }
                });
        });
    if let Some(line) = apply {
        st.apply = Some(line);
    }
}

/// Whether this frame should send a new IME spot.
///
/// Sending one is a synchronous `XSetICValues`; typing a Latin character moves
/// the terminal cursor but must not turn into one XIM round trip. Only the
/// first focus, a running composition, and the frame it ends need a new spot.
fn ime_spot_needs_sending(spot: Option<Rect>, composing: bool, was_composing: bool) -> bool {
    spot.is_none() || composing || was_composing
}

fn ime_output(
    ui: &Ui,
    cells: Rect,
    (row, col): (u16, u16),
    style: &Style<'_>,
    composition: &Composition,
    spot: &mut Option<Rect>,
    was_composing: &mut bool,
) {
    let cell = style.grid.cell;
    let origin = Pos2::new(
        (cells.left() + col as f32 * cell.x).min(cells.right() - cell.x),
        (cells.top() + row as f32 * cell.y).min(cells.bottom() - cell.y),
    );
    let mut cursor = Rect::from_min_size(origin, Vec2::new(1.0, cell.y));
    if !composition.text.is_empty() {
        let mut job = LayoutJob::default();
        for (index, ch) in composition.text.chars().enumerate() {
            let selected = composition
                .active_range
                .as_ref()
                .is_some_and(|range| range.contains(&index));
            job.append(
                &ch.to_string(),
                0.0,
                TextFormat {
                    font_id: style.font.clone(),
                    color: rgb(if selected {
                        style.palette.background
                    } else {
                        style.palette.foreground
                    }),
                    background: rgb(if selected {
                        style.palette.foreground
                    } else {
                        style.palette.background
                    }),
                    underline: Stroke::new(1.0, rgb(style.palette.cursor)),
                    ..Default::default()
                },
            );
        }
        let painter = ui.painter_at(cells);
        let mut galley = painter.layout_job(job);
        align_baseline(&mut galley, style.grid.baseline - style.grid.inset);
        let at = Pos2::new(
            origin
                .x
                .min((cells.right() - galley.size().x).max(cells.left())),
            origin.y + style.grid.inset,
        );
        let cursor_char = composition
            .active_range
            .as_ref()
            .map_or_else(|| composition.text.chars().count(), |range| range.end);
        cursor.min.x = (at.x
            + galley
                .pos_from_cursor(egui::text::CCursor::new(cursor_char))
                .left())
        .clamp(cells.left(), cells.right() - 1.0);
        cursor.max.x = cursor.min.x + 1.0;
        painter.rect_filled(
            Rect::from_min_size(
                Pos2::new(at.x, origin.y),
                Vec2::new(galley.size().x, cell.y),
            ),
            0.0,
            rgb(style.palette.background),
        );
        painter.galley(at, galley, rgb(style.palette.foreground));
    }
    let composing = !composition.text.is_empty();
    // A new spot is only needed when the candidate window is (or was) up, and
    // when the terminal has just gained focus. Send one on the transition and
    // keep the old one while ordinary typing moves the cursor.
    if ime_spot_needs_sending(*spot, composing, *was_composing) {
        *spot = Some(cursor);
    }
    *was_composing = composing;
    let reported = spot.unwrap_or(cursor);
    let to_global = ui
        .ctx()
        .layer_transform_to_global(ui.layer_id())
        .unwrap_or_default();
    ui.output_mut(|out| {
        out.ime = Some(egui::output::IMEOutput {
            purpose: egui::IMEPurpose::Terminal,
            // egui-winit 0.36 forwards `rect`, not `cursor_rect`, to winit.
            // Sending the entire terminal made Windows exclude the whole
            // screen when positioning IME UI on every keyboard event.
            rect: to_global * reported,
            cursor_rect: to_global * reported,
            should_interrupt_composition: false,
        });
    });
}

/// Paint the strip a finished session is announced in, and report whether its
/// button was pressed.
///
/// The reason the grid stopped moving and the way to start it again belong
/// together, so the strip lives inside the well rather than in a bar nobody
/// looks at. The message is one line and truncates: the strip is only so tall,
/// and the beginning of a long reason is more use than all of a short one
/// pushed off the edge.
fn notice_strip(
    ui: &mut Ui,
    notice: &Notice,
    style: &Style<'_>,
    well: Rect,
    strip: f32,
    focused: bool,
    refocus: &mut bool,
) -> bool {
    let band = Rect::from_min_size(
        Pos2::new(well.min.x, well.max.y - strip),
        Vec2::new(well.width(), strip),
    );
    if band.width() <= 0.0 || band.height() <= 0.0 {
        return false;
    }
    let painter = ui.painter_at(band);
    painter.hline(band.x_range(), band.min.y, Stroke::new(1.0, style.border));

    // No button. The strip is the thing to press: it is the only live part of a
    // dead terminal, and a target the width of the panel cannot be missed the
    // way a small button in the corner can. The hint that says so is part of
    // the message, so it truncates with it instead of colliding.
    let inset = 12.0;
    let room = (band.width() - 2.0 * inset).max(0.0);
    let message = Rect::from_min_size(
        Pos2::new(band.min.x + inset, band.min.y),
        Vec2::new(room, strip),
    );
    let _ = ui
        .new_child(
            UiBuilder::new()
                .id_salt("notice message")
                .max_rect(message)
                .layout(Layout::left_to_right(Align::Center)),
        )
        .add(
            egui::Label::new(
                RichText::new(notice.text.as_str())
                    .size(12.5)
                    .color(notice.tone),
            )
            .truncate()
            .selectable(false),
        );

    if notice.action.is_none() {
        return false;
    }
    // Pressing anywhere on the strip, or Enter, starts the session again. A
    // click was the only way before and the button was easy to miss; a keypress
    // is what a user's hands are already on. The hint in the message says so.
    //
    // The key only counts when this terminal holds the keyboard. `ui.input` is
    // the frame's whole event list, not this widget's: read without the guard,
    // an Enter typed into a search box, the send bar or a password prompt
    // reconnected whichever restored tab happened to be behind it - and a
    // restored tab shows this strip on every launch, so the first Enter
    // anywhere in the window re-dialled and cleared the screen of a session
    // the user was not looking at.
    let band_response = ui.interact(band, ui.id().with("notice band"), Sense::click());
    // Clicking the strip also takes the keyboard, so the "press Enter to
    // reconnect" hint is true for the next keypress. Without this the click
    // reconnected the session but left the keyboard where it was, and in a
    // split the hint pointed at a view that would not hear it.
    let pressed_here = band_response
        .on_hover_cursor(CursorIcon::PointingHand)
        .clicked();
    let entered_here = focused && ui.input(|i| i.key_pressed(egui::Key::Enter));
    if pressed_here {
        *refocus = true;
    }
    pressed_here || entered_here
}

/// How many cells fit in `available`.
pub fn fit(available: Vec2, cell: Vec2) -> (u16, u16) {
    if cell.x <= 0.0 || cell.y <= 0.0 {
        return (80, 24);
    }
    let cols = (available.x / cell.x).floor().clamp(2.0, 1000.0) as u16;
    let rows = (available.y / cell.y).floor().clamp(2.0, 1000.0) as u16;
    (cols, rows)
}

/// Widen a fresh selection for a double or triple click.
///
/// egui reports both on the *release*, by which time the press has already put
/// a single cell in `sel`. A double click takes the word under it and a triple
/// click the whole row; anything else keeps the drag's own bounds.
///
/// Kept as a free function so the gesture can be tested without synthesising
/// pointer timing: egui decides double/triple from its own click history, which
/// a test cannot set up from raw events.
fn widen(emu: &Arc<Mutex<Emulator>>, sel: Selection, pointer: &egui::PointerState) -> Selection {
    let (start, end) = if pointer.button_triple_clicked(egui::PointerButton::Primary) {
        emu.lock().unwrap().line_bounds(sel.end.0, sel.end.1)
    } else if pointer.button_double_clicked(egui::PointerButton::Primary) {
        emu.lock().unwrap().word_bounds(sel.end.0, sel.end.1)
    } else {
        (sel.start, sel.end)
    };
    Selection { start, end }
}

/// Actual painted cell size in physical pixels, for `CSI 16 t`.
///
/// `style.grid.cell` is in egui points. A 2x display paints each point as two
/// pixels, and reporting the point value made full-screen programs size their
/// images for a window half as large as the real one.
fn cell_pixels(cell: Vec2, pixels_per_point: f32) -> (u16, u16) {
    let scale = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    let convert = |value: f32| (value * scale).round().clamp(1.0, f32::from(u16::MAX)) as u16;
    (convert(cell.x), convert(cell.y))
}

/// Grid coordinates of a pixel position.
fn cell_at(rect: Rect, cell: Vec2, pos: Pos2) -> Option<(u16, u16)> {
    if !rect.contains(pos) || cell.x <= 0.0 || cell.y <= 0.0 {
        return None;
    }
    let col = ((pos.x - rect.min.x) / cell.x).floor();
    let row = ((pos.y - rect.min.y) / cell.y).floor();
    if col < 0.0 || row < 0.0 {
        return None;
    }
    Some((row as u16, col as u16))
}

/// A URL found on a row of the grid.
struct Link {
    /// The whole address, as it would be opened.
    url: String,
}

/// The URL under the pointer, if there is one.
///
/// A terminal cannot tell a link from any other text, so this reads the row
/// the pointer is on and looks for an address the way a reader would: `http(s)`
/// or `ftp` up to the next space, with trailing punctuation that belongs to the
/// sentence rather than to the address trimmed off.
fn link_at(emu: &Arc<Mutex<Emulator>>, cells: Rect, cell: Vec2, pos: Pos2) -> Option<Link> {
    let (row, col) = cell_at(cells, cell, pos)?;
    let explicit = {
        let term = emu.lock().unwrap();
        term.screen().hyperlink_at(row, col).map(str::to_owned)
    };
    if let Some(url) = explicit {
        // An application-declared link wins over text scanning, including
        // overlapping visible URLs. Unsupported schemes are not clickable:
        // OSC 8 can name `file:` or a custom handler.
        return allowed_link(&url).then_some(Link { url });
    }
    // The row is collected one column at a time, so a wide character - which
    // occupies two grid columns but one string position - cannot shift the
    // mapping between what the pointer is over and what the scan found.
    let mut columns: Vec<String> = Vec::new();
    {
        let term = emu.lock().unwrap();
        let (_, cols) = term.size();
        for column in 0..cols {
            columns.push(match term.screen().cell(row, column) {
                Some(cell) if !cell.contents().is_empty() => cell.contents().to_string(),
                _ => " ".to_string(),
            });
        }
    }
    url_at(&columns, col as usize).map(|url| Link { url })
}

/// Whether a link target is safe to hand to the desktop opener.
fn allowed_link(url: &str) -> bool {
    const MAX_LINK: usize = 4096;
    !url.is_empty()
        && url.len() <= MAX_LINK
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
        && ["https://", "http://", "ftp://"].iter().any(|scheme| {
            url.get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        })
}

/// The URL covering `column` in a row given one cell per grid column, if any.
///
/// Takes the row as cells rather than as a string because a grid column and a
/// string byte are not the same thing: an ideograph is one cell, two columns
/// wide, and several bytes. Working in cells keeps the answer aligned with what
/// the pointer is over.
///
/// Split out from the pointer path so the test exercises the same scan the
/// application runs rather than a copy of it.
fn url_at(columns: &[String], column: usize) -> Option<String> {
    // The row as text, plus the grid column each *character* of it came from.
    //
    // Every column contributes exactly one character here - a blank cell
    // becomes a space - so the text and `starts` stay index-aligned and a byte
    // offset into the text can be turned back into the column the pointer is
    // over. Skipping the spaces instead would break that alignment, which is
    // the bug this function used to have.
    let mut text = String::new();
    let mut starts: Vec<usize> = Vec::new();
    for (index, cell) in columns.iter().enumerate() {
        let ch = if cell == " " {
            ' '
        } else {
            cell.chars().next().unwrap_or(' ')
        };
        text.push(ch);
        starts.push(index);
    }
    let trimmed = text.trim_end();
    let mut search_from = 0;
    while let Some(at) = ["https://", "http://", "ftp://"]
        .iter()
        .filter_map(|scheme| {
            trimmed[search_from..]
                .find(scheme)
                .map(|i| (i + search_from, *scheme))
        })
        .min_by_key(|(start, _)| *start)
    {
        let (start, scheme) = at;
        let rest = &trimmed[start..];
        // The address ends at the first space, which is where the column pad
        // above turns an empty cell back into one.
        let end = rest.find(' ').unwrap_or(rest.len());
        let raw = &rest[..end];
        // A full stop, comma or closing bracket after a URL is punctuation,
        // not part of it - unless the address itself balances the bracket.
        let url = trim_sentence_punctuation(raw, scheme);
        if url.len() > scheme.len() {
            // `start` is a byte offset into `text`, but `starts` is indexed by
            // character: the two only agree while the row before the link is
            // pure ASCII. An ideograph before the link is three bytes and one
            // character, so the byte offset would land past the end of the URL
            // and the link would never answer. Count the characters instead.
            let first = text[..start].chars().count();
            let last = first + url.chars().count().saturating_sub(1);
            let (Some(&from), Some(&to)) = (starts.get(first), starts.get(last)) else {
                break;
            };
            if (from..=to).contains(&column) {
                return Some(url.to_string());
            }
        }
        search_from = start + scheme.len();
        if search_from >= trimmed.len() {
            break;
        }
    }
    None
}

/// Drop the punctuation that ends a sentence rather than a URL.
fn trim_sentence_punctuation<'a>(url: &'a str, scheme: &str) -> &'a str {
    let mut end = url.len();
    loop {
        let candidate = &url[..end];
        let drop = candidate.chars().last().is_some_and(|last| match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | '>' | ']' | '}' => true,
            ')' => {
                // Keep it when the address opened one: a Wikipedia link.
                candidate.matches(')').count() > candidate.matches('(').count()
            }
            _ => false,
        });
        if !drop || end <= scheme.len() {
            break;
        }
        end -= candidate.chars().last().map_or(1, char::len_utf8);
    }
    &url[..end]
}

/// The history thumb down the right edge of the grid.
///
/// It only appears once there is anything to scroll back through, so a fresh
/// screen keeps every pixel. Dragging it walks the scrollback; clicking beside
/// it jumps the view to that point.
fn scrollbar(ui: &mut Ui, emu: &Arc<Mutex<Emulator>>, cells: Rect, rows: u16) -> bool {
    let (history, mut offset) = {
        let mut term = emu.lock().unwrap();
        (term.history_len(), term.scroll_offset)
    };
    if history == 0 {
        return false;
    }
    let width = 4.0;
    let track = Rect::from_min_max(
        Pos2::new(cells.right() - width - 1.0, cells.top()),
        Pos2::new(cells.right() - 1.0, cells.bottom()),
    );
    if track.height() <= 4.0 {
        return false;
    }
    // The thumb is as tall as the live screen is of the whole buffer, and its
    // position is how far back the view is standing. The minimum shrinks with
    // the track: a grid too short to spare 14 points would otherwise be asked
    // to clamp into an inverted range, which panics.
    let total = (history + rows as usize).max(1) as f32;
    let floor = 14.0f32.min(track.height());
    let thumb_h = (track.height() * (rows as f32 / total)).clamp(floor, track.height());
    let scrollable = track.height() - thumb_h;
    let accent = crate::ui::theme::accent(ui);
    let idle = crate::ui::theme::muted(ui).gamma_multiply(0.55);
    let response = ui.interact(
        track.expand2(Vec2::new(4.0, 0.0)),
        ui.id().with("scrollbar"),
        Sense::click_and_drag(),
    );
    let previous = offset;
    if scrollable > 0.0 && (response.dragged() || response.clicked()) {
        if let Some(pos) = response.interact_pointer_pos() {
            let fraction = (pos.y - track.top() - thumb_h / 2.0) / scrollable;
            offset = emu
                .lock()
                .unwrap()
                .scroll_to(scrollbar_offset(history, fraction));
        }
    }
    let thumb = Rect::from_min_size(
        Pos2::new(
            track.left(),
            track.top() + scrollable * scrollbar_fraction(history, offset),
        ),
        Vec2::new(track.width(), thumb_h),
    );
    ui.painter()
        .rect_filled(track, CornerRadius::same(2), idle.gamma_multiply(0.35));
    ui.painter().rect_filled(
        thumb,
        CornerRadius::same(2),
        if response.hovered() || response.dragged() {
            accent
        } else {
            idle
        },
    );
    offset != previous
}

fn scrollbar_fraction(history: usize, offset: usize) -> f32 {
    history.saturating_sub(offset) as f32 / history as f32
}

fn scrollbar_offset(history: usize, fraction: f32) -> usize {
    ((1.0 - fraction.clamp(0.0, 1.0)) * history as f32).round() as usize
}

fn type_report(
    backend: &Arc<Mutex<Option<Backend>>>,
    pending: &Arc<Mutex<Vec<u8>>>,
    state: &TermState,
    report: MouseReport,
    (row, col): (u16, u16),
    mods: Mods,
) -> bool {
    if let Some(bytes) = encode_mouse(*state, report, row, col, mods) {
        send(backend, pending, bytes)
    } else {
        false
    }
}

// ---------------------------------------------------------------------------
// Keyboard
// ---------------------------------------------------------------------------

fn keyboard(
    ui: &mut Ui,
    emu: &Arc<Mutex<Emulator>>,
    backend: &Arc<Mutex<Option<Backend>>>,
    pending: &Arc<Mutex<Vec<u8>>>,
    st: &mut State,
    state: TermState,
    out: &mut Output,
    broadcast: bool,
) {
    // The modifier state of this frame, for the `Event::Text` filter below.
    //
    // egui-winit decides whether to emit a `Text` event by checking
    // `ctrl || command` and *not* alt, so `Alt+[` arrives as two events: a
    // `Key` with `alt` set, and a `Text("[")`. The application shortcut eats
    // the key and the text went to the shell - which is why every `Alt+[` /
    // `Alt+]` tab switch also typed a bracket into the terminal.
    let held = ui.input(|i| i.modifiers);
    let mut events = ui.input(|i| i.events.clone());
    let bytes = keyboard_events(&mut events, emu, st, state, out, held);
    ui.input_mut(|i| i.events = events);
    if !bytes.is_empty() {
        let sent = type_into(emu, backend, pending, bytes.clone());
        if sent {
            out.input_sent = true;
        }
        if broadcast {
            out.typed = bytes;
        }
    }
}

#[allow(deprecated)] // Enabled/Disabled are our fallback bridge until egui replaces them.
fn keyboard_events(
    events: &mut Vec<egui::Event>,
    emu: &Arc<Mutex<Emulator>>,
    st: &mut State,
    state: TermState,
    out: &mut Output,
    held: egui::Modifiers,
) -> Vec<u8> {
    let encoder = InputEncoder(state);
    // IME and key events can arrive in either order within a frame. Reserve
    // the whole batch for composition, including the key that accepts/cancels
    // a candidate, so Enter cannot accidentally execute the shell command.
    let has_composition = events.iter().any(|event| {
        matches!(event,
            egui::Event::Ime(egui::ImeEvent::Preedit { text, .. } | egui::ImeEvent::Commit(text))
                if !text.is_empty())
    });
    let mut composing = !st.ime.text.is_empty() || has_composition;
    // `Event::Text` already carries the keyboard layout and the shift state, so
    // printable keys must not be encoded a second time from their key event.
    // Text that accompanies a Ctrl/Alt key is a chord side effect, not typing;
    // it is not counted here so `map_key` still encodes Alt+B etc. A text
    // event with no matching key (AltGr) is kept and sent as text below.
    let chord_chars: std::collections::HashSet<char> = events
        .iter()
        .filter_map(|event| match event {
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } if modifiers.ctrl || modifiers.alt => printable_of(*key),
            _ => None,
        })
        .collect();
    let text_seen = events.iter().any(|event| {
        matches!(event, egui::Event::Text(text)
            if !(held.ctrl || held.alt)
                && text.chars().any(|c| !c.is_control()))
    });
    let mut keep = Vec::new();
    let mut bytes = Vec::new();
    // A commit ends composition, but an accepting key can arrive after it in
    // the same frame. Keep swallowing that key; stop swallowing ordinary text,
    // which is real typing that followed the candidate.
    let mut committed = false;
    for event in std::mem::take(events) {
        // While the list is open the arrow keys belong to it, not to the
        // shell. When it is closed nothing is intercepted, so Up and Down keep
        // reaching the shell's own history - the suggestion list adds to that
        // behaviour rather than replacing it.
        if st.suggesting && take_suggestion_key(st, &event) {
            continue;
        }
        // A program on the alternate screen (vim, less, top) owns the grid and
        // its own input; whatever is typed there is not a command line, so the
        // buffer is neither followed nor filed. Without this, quitting vim with
        // `:wq` put `:wq` in the shell history.
        //
        // A key the input method owns is skipped here too: an Enter consumed by
        // a candidate still ran `commit_line`, which took the tracked line and
        // reset the suggestion state while no CR ever reached the shell.
        let swallowed = match &event {
            egui::Event::Key { .. } => composing || committed,
            egui::Event::Text(_) => composing && !committed,
            _ => false,
        };
        if swallowed {
            // Nothing to track; the match below drops the event.
        } else if state.alternate_screen {
            st.line.clear();
            st.line_origin = None;
            st.pasted = false;
            st.tabbed = false;
            st.suggesting = false;
        } else {
            track_line(st, &event, held, emu);
        }
        match event {
            egui::Event::Ime(event) => match event {
                egui::ImeEvent::Preedit {
                    text,
                    active_range_chars,
                } => {
                    if !text.is_empty() {
                        // A fresh composition can begin in the same frame that
                        // committed the previous one; its keys are the IME's
                        // again.
                        committed = false;
                    }
                    st.ime.text = text;
                    st.ime.active_range = active_range_chars;
                    if st.ime.text.is_empty() && !has_composition {
                        composing = false;
                    }
                }
                egui::ImeEvent::Commit(text) => {
                    bytes.extend_from_slice(text.as_bytes());
                    st.ime = Composition::default();
                    committed = true;
                }
                // The input method went away mid-composition. Nothing else
                // will ever clear the preedit, so leaving it set made
                // `composing` true on every later frame and swallowed every
                // keystroke from then on - the terminal looked like it had no
                // keyboard at all until focus moved away and back.
                egui::ImeEvent::Disabled => {
                    st.ime = Composition::default();
                    composing = false;
                    committed = false;
                }
                egui::ImeEvent::Enabled => {}
                // The terminal grid is not an editable text buffer; deleting
                // surrounding text is the IME's business, not the shell's.
                egui::ImeEvent::DeleteSurrounding { .. } => {}
            },
            // Keys stay reserved after a commit in the same batch (the Enter
            // that accepted the candidate must not run the command), but text
            // that follows the commit is ordinary typing.
            egui::Event::Text(_) if composing && !committed => {}
            egui::Event::Key { .. } if composing || committed => {}
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                let mods = mods_of(&modifiers);
                let copy_shortcut = (mods.ctrl && key == egui::Key::Insert)
                    || (modifiers.command && modifiers.shift && key == egui::Key::C);
                let paste_shortcut = (mods.shift && key == egui::Key::Insert)
                    || (modifiers.command && modifiers.shift && key == egui::Key::V);
                if copy_shortcut {
                    if let Some(sel) = st.selection {
                        let text = emu.lock().unwrap().text_between(sel.start, sel.end);
                        if !text.is_empty() {
                            out.copy = Some(text);
                        }
                    }
                } else if paste_shortcut {
                    // Start the read; the result is pasted on a later frame.
                    st.request_clipboard();
                } else if let Some(seq) = map_key(key, mods, text_seen, &encoder) {
                    // Only a Tab that actually reaches the shell can request
                    // completion. A Tab consumed by the history list or an
                    // IME candidate is not evidence for the screen result.
                    if key == egui::Key::Tab {
                        st.tabbed = true;
                    }
                    bytes.extend(seq);
                } else {
                    keep.push(egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        repeat: false,
                        physical_key: None,
                    });
                }
            }
            egui::Event::Text(ref text) => {
                // A `Text` event produced while Ctrl or Alt is held is the
                // *side effect* of a chord, not typing. Drop only when a
                // matching printable key is also present; that is the chord
                // branch in `map_key`. AltGr can also report Ctrl+Alt with no
                // key event, and that character must still reach the shell.
                if held.ctrl || held.alt {
                    let first = text.chars().next();
                    if first.is_some_and(|c| {
                        chord_chars.contains(&c.to_ascii_lowercase()) || chord_chars.contains(&c)
                    }) {
                        continue;
                    }
                }
                let first = text.chars().next();
                if text.chars().count() == 1 && first.is_some_and(|c| !c.is_control()) {
                    bytes.extend(
                        encoder
                            .encode(KeyCode::Char(first.unwrap()), Mods::default())
                            .unwrap_or_default(),
                    );
                } else if text.chars().count() > 1 {
                    if text.len() > MAX_PASTE_BYTES {
                        log::warn!(
                            "refusing a {}-byte text event; the limit is {MAX_PASTE_BYTES}",
                            text.len()
                        );
                        continue;
                    }
                    bytes.extend_from_slice(text.as_bytes());
                } else {
                    keep.push(event.clone());
                }
            }
            egui::Event::Paste(ref text) => {
                if text.len() > MAX_PASTE_BYTES {
                    log::warn!(
                        "refusing a {}-byte paste event; the limit is {MAX_PASTE_BYTES}",
                        text.len()
                    );
                    continue;
                }
                bytes.extend(encoder.paste(text));
            }
            egui::Event::Copy | egui::Event::Cut => match st.selection {
                Some(sel) => {
                    let text = emu.lock().unwrap().text_between(sel.start, sel.end);
                    if text.is_empty() {
                        bytes.push(0x03);
                    } else {
                        out.copy = Some(text);
                    }
                }
                None => bytes.push(0x03),
            },
            _ => keep.push(event.clone()),
        }
    }

    *events = keep;
    bytes
}

/// Map one physical key to bytes, or `None` to let `Event::Text` handle it.
fn map_key(key: egui::Key, mods: Mods, text_seen: bool, encoder: &InputEncoder) -> Option<Vec<u8>> {
    use egui::Key as K;
    let code = match key {
        K::ArrowUp => KeyCode::Up,
        K::ArrowDown => KeyCode::Down,
        K::ArrowLeft => KeyCode::Left,
        K::ArrowRight => KeyCode::Right,
        K::Home => KeyCode::Home,
        K::End => KeyCode::End,
        K::PageUp => KeyCode::PageUp,
        K::PageDown => KeyCode::PageDown,
        K::Insert => KeyCode::Insert,
        K::Delete => KeyCode::Delete,
        K::Enter => KeyCode::Enter,
        // Shift+Tab is reverse completion in zsh/fish and undo in readline-ish
        // shells; plain Tab is the classic completion key.
        K::Tab if mods.shift => KeyCode::BackTab,
        K::Tab => KeyCode::Tab,
        K::Backspace => KeyCode::Backspace,
        K::Escape => KeyCode::Escape,
        K::F1 => KeyCode::F(1),
        K::F2 => KeyCode::F(2),
        K::F3 => KeyCode::F(3),
        K::F4 => KeyCode::F(4),
        K::F5 => KeyCode::F(5),
        K::F6 => KeyCode::F(6),
        K::F7 => KeyCode::F(7),
        K::F8 => KeyCode::F(8),
        K::F9 => KeyCode::F(9),
        K::F10 => KeyCode::F(10),
        K::F11 => KeyCode::F(11),
        K::F12 => KeyCode::F(12),
        other => {
            // Printable keys are the text events' job. Only a Ctrl/Alt chord
            // needs the key event (Ctrl+A, Alt+B, ...), and even then a text
            // event for the same press wins so nothing is sent twice.
            let ch = printable_of(other)?;
            if mods.ctrl || mods.alt {
                if text_seen {
                    return None;
                }
                return encoder.encode(KeyCode::Char(ch), mods);
            }
            return None;
        }
    };
    encoder.encode(code, mods)
}

/// The unshifted character a key produces, used for Ctrl/Alt chords only.
pub fn printable_of(key: egui::Key) -> Option<char> {
    use egui::Key as K;
    let letter = match key {
        K::A => 'a',
        K::B => 'b',
        K::C => 'c',
        K::D => 'd',
        K::E => 'e',
        K::F => 'f',
        K::G => 'g',
        K::H => 'h',
        K::I => 'i',
        K::J => 'j',
        K::K => 'k',
        K::L => 'l',
        K::M => 'm',
        K::N => 'n',
        K::O => 'o',
        K::P => 'p',
        K::Q => 'q',
        K::R => 'r',
        K::S => 's',
        K::T => 't',
        K::U => 'u',
        K::V => 'v',
        K::W => 'w',
        K::X => 'x',
        K::Y => 'y',
        K::Z => 'z',
        K::Num0 => '0',
        K::Num1 => '1',
        K::Num2 => '2',
        K::Num3 => '3',
        K::Num4 => '4',
        K::Num5 => '5',
        K::Num6 => '6',
        K::Num7 => '7',
        K::Num8 => '8',
        K::Num9 => '9',
        K::Space => ' ',
        K::Minus => '-',
        K::Period => '.',
        K::Comma => ',',
        K::Slash => '/',
        K::Backslash => '\\',
        K::Semicolon => ';',
        K::Quote => '\'',
        K::OpenBracket => '[',
        K::CloseBracket => ']',
        K::Backtick => '`',
        K::Equals => '=',
        _ => return None,
    };
    Some(letter)
}

/// Mouse wheel buttons, re-exported for the caller's context menu.
pub const WHEEL: [u16; 2] = [MOUSE_WHEEL_UP, MOUSE_WHEEL_DOWN];
/// The release code, used by the mouse protocol.
pub const RELEASE: u16 = MOUSE_RELEASE;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrollbar_live_screen_is_at_the_bottom() {
        assert_eq!(scrollbar_fraction(17, 0), 1.0);
        assert_eq!(scrollbar_fraction(17, 17), 0.0);
        assert_eq!(scrollbar_offset(17, 1.1), 0);
        assert_eq!(scrollbar_offset(17, -0.1), 17);
        for offset in 0..=17 {
            assert_eq!(scrollbar_offset(17, scrollbar_fraction(17, offset)), offset);
        }
    }

    #[test]
    fn scrollbar_click_and_drag_reach_both_ends() {
        let emu = Arc::new(Mutex::new(Emulator::new(5, 10, 100)));
        emu.lock().unwrap().feed(&b"row\r\n".repeat(30));
        let history = emu.lock().unwrap().history_len();
        let cells = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 200.0));
        let ctx = Context::default();
        let frame = |events| {
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| {
                scrollbar(ui, &emu, cells, 5);
            });
            output.textures_delta.clear();
            let thumb = output
                .shapes
                .iter()
                .rev()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Rect(rect) if rect.rect.width() == 4.0 => Some(rect.rect),
                    _ => None,
                })
                .expect("thumb must also be painted during interaction");
            (emu.lock().unwrap().scroll_offset, thumb)
        };
        let top = Pos2::new(97.0, 2.0);
        let bottom = Pos2::new(97.0, 198.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let (offset, thumb) = frame(vec![]);
        assert!(thumb.height() < cells.height(), "the track is not the thumb");
        assert_eq!((offset, thumb.bottom()), (0, cells.bottom()));
        frame(vec![egui::Event::PointerMoved(top), button(top, true)]);
        let (offset, thumb) = frame(vec![button(top, false)]);
        assert_eq!((offset, thumb.top()), (history, cells.top()));
        frame(vec![button(top, true)]);
        let (offset, thumb) = frame(vec![egui::Event::PointerMoved(bottom)]);
        assert_eq!((offset, thumb.bottom()), (0, cells.bottom()));
    }

    /// The follow trigger only needs to know "may this have changed the cwd".
    /// False positives cost one probe; the words are never used as a path.
    #[test]
    fn directory_commands_are_recognised_without_trusting_their_words() {
        for line in [
            "cd /tmp",
            " cd ..",
            "FOO=bar cd /tmp",
            "builtin cd /tmp",
            "command cd /tmp",
            "cd /tmp && ls",
            "cd /tmp; ls",
            "pushd /tmp",
            "popd",
            "if true; then cd /tmp; fi",
        ] {
            assert!(looks_like_directory_command(line), "missed {line:?}");
        }
        for line in [
            "echo cd /tmp",
            "grep cd file",
            "cdrom /tmp",
            "sudo cd /tmp",
            "git commit -m 'cd /tmp'",
            "printf 'pushd'",
        ] {
            assert!(
                !looks_like_directory_command(line),
                "false positive {line:?}"
            );
        }
    }

    /// Typing is followed until Enter, which files the line in the history and
    /// starts a new one; Backspace and Ctrl+C take it back.
    #[test]
    fn the_typed_line_is_followed_until_enter() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let mut st = State::default();
        st.history = Some(history.clone());

        for ch in "ls -l".chars() {
            track_line(
                &mut st,
                &egui::Event::Text(ch.to_string()),
                Modifiers::default(),
                &emu,
            );
        }
        assert_eq!(st.line, "ls -l");

        // Backspace takes one character, as a shell does before the prompt.
        track_line(
            &mut st,
            &egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::default(),
            },
            Modifiers::default(),
            &emu,
        );
        assert_eq!(st.line, "ls -");

        // Make the screen echo the line, as a real shell does; otherwise the
        // echo-off guard correctly refuses to file it.
        emu.lock().unwrap().feed(b"ls -");
        // Enter files it and clears the buffer.
        track_line(
            &mut st,
            &key_event(egui::Key::Enter, Modifiers::default()),
            Modifiers::default(),
            &emu,
        );
        assert!(st.line.is_empty(), "the next line starts empty");
        assert_eq!(
            history.lock().unwrap().recent().next().map(String::as_str),
            Some("ls -"),
            "the finished line should be in the history"
        );
    }

    /// A chord's stray `Text` event is not typing.
    ///
    /// `Alt+[` switches tabs and, because egui-winit does not filter alt, also
    /// emits `Text("[")`. The bracket reached the shell before this filter and
    /// was recorded as the command line, so every tab switch put `[` in the
    /// history.
    #[test]
    fn a_chord_does_not_enter_the_command_line() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let mut st = State::default();
        st.history = Some(history.clone());

        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        track_line(&mut st, &egui::Event::Text("[".into()), alt, &emu);
        track_line(&mut st, &egui::Event::Text("]".into()), alt, &emu);
        assert!(
            st.line.is_empty(),
            "the bracket never became a command line"
        );
        track_line(
            &mut st,
            &key_event(egui::Key::Enter, Modifiers::default()),
            Modifiers::default(),
            &emu,
        );
        assert_eq!(history.lock().unwrap().len(), 0, "nothing was recorded");

        // Typing with shift held is still typing.
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        track_line(&mut st, &egui::Event::Text("A".into()), shift, &emu);
        assert_eq!(st.line, "A");
    }

    /// Alt+letter is a readline chord and must reach the shell, while its
    /// accompanying Text event is not sent a second time.
    #[test]
    fn an_alt_letter_chord_reaches_the_shell_once() {
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        let mut st = State::default();
        let events = vec![
            egui::Event::Key {
                key: egui::Key::B,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: alt,
            },
            egui::Event::Text("b".into()),
        ];
        assert_eq!(input_bytes_with(&mut st, events, alt), b"\x1bb");
    }

    /// Tab completion followed by another argument still records the completed
    /// command, not the pre-completion prefix.
    #[test]
    fn a_completed_first_token_survives_a_later_argument() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        emu.lock().unwrap().feed(b"kvirsh --flag");
        let mut st = State::default();
        st.history = Some(history.clone());
        st.line = "kvi --flag".into();
        st.line_origin = Some((0, 0, 40));
        st.tabbed = true;
        commit_line(&mut st, &emu);
        assert_eq!(
            history.lock().unwrap().recent().next().map(String::as_str),
            Some("kvirsh --flag")
        );
    }

    /// A masked prompt is not an echo; its text must never reach history.
    #[test]
    fn a_masked_prompt_is_not_recorded() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        emu.lock().unwrap().feed(b"*******");
        let mut st = State::default();
        st.history = Some(history.clone());
        st.line = "hunter2".into();
        st.line_origin = Some((0, 0, 40));
        commit_line(&mut st, &emu);
        assert_eq!(history.lock().unwrap().len(), 0);
    }

    /// A screen that is one character behind the buffer is a slow echo. The
    /// `cd` probe still runs, but the unverified tail is not written to history.
    #[test]
    fn a_lagging_echo_still_triggers_follow_without_filing_the_tail() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        emu.lock().unwrap().feed(b"cd /t");
        let mut st = State::default();
        st.history = Some(history.clone());
        st.line = "cd /tmp".into();
        st.line_origin = Some((0, 0, 40));
        commit_line(&mut st, &emu);
        assert!(st.cwd_command, "the cd trigger was lost");
        assert_eq!(
            history.lock().unwrap().recent().next(),
            None,
            "an unproven tail was written to history"
        );
    }

    /// Output that follows the prompt must not be filed as the command when
    /// the user never asked for completion.
    #[test]
    fn extra_screen_output_is_not_filed_without_a_tab() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(6, 40, 0)));
        emu.lock().unwrap().feed(b"ls -l\nfile-a\nfile-b\n");
        let mut st = State::default();
        st.history = Some(history.clone());
        st.line = "ls -l".into();
        st.line_origin = Some((0, 0, 40));
        commit_line(&mut st, &emu);
        assert_eq!(history.lock().unwrap().recent().next(), None);
    }

    /// A password prompt that echoed only its first character is a prefix, not
    /// permission to file the whole secret.
    #[test]
    fn a_partial_password_echo_is_not_recorded() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        emu.lock().unwrap().feed(b"h");
        let mut st = State::default();
        st.history = Some(history.clone());
        st.line = "hunter2".into();
        st.line_origin = Some((0, 0, 40));
        commit_line(&mut st, &emu);
        assert_eq!(history.lock().unwrap().recent().next(), None);
    }

    /// A pasted line is followed but never filed: a certificate or a
    /// here-document body is not a command the user will type again.
    #[test]
    fn a_pasted_line_is_not_recorded() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let mut st = State::default();
        st.history = Some(history.clone());

        track_line(
            &mut st,
            &egui::Event::Paste("-----BEGIN CERTIFICATE-----".into()),
            Modifiers::default(),
            &emu,
        );
        assert_eq!(st.line, "-----BEGIN CERTIFICATE-----");
        track_line(
            &mut st,
            &key_event(egui::Key::Enter, Modifiers::default()),
            Modifiers::default(),
            &emu,
        );
        assert_eq!(history.lock().unwrap().len(), 0, "a paste is not a command");
        assert!(st.line.is_empty(), "the next line still starts empty");

        // Typing after the paste is a fresh line and is recorded normally.
        for ch in "ls".chars() {
            track_line(
                &mut st,
                &egui::Event::Text(ch.to_string()),
                Modifiers::default(),
                &emu,
            );
        }
        emu.lock().unwrap().feed(b"ls");
        track_line(
            &mut st,
            &key_event(egui::Key::Enter, Modifiers::default()),
            Modifiers::default(),
            &emu,
        );
        assert_eq!(history.lock().unwrap().len(), 1);
    }

    /// Ctrl+C throws the line away without recording it, and a line holding
    /// only blanks is not worth keeping.
    #[test]
    fn a_cancelled_or_blank_line_is_not_recorded() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let mut st = State::default();
        st.history = Some(history.clone());

        for ch in "rm -rf /".chars() {
            track_line(
                &mut st,
                &egui::Event::Text(ch.to_string()),
                Modifiers::default(),
                &emu,
            );
        }
        track_line(
            &mut st,
            &key_event(
                egui::Key::C,
                Modifiers {
                    ctrl: true,
                    ..Default::default()
                },
            ),
            Modifiers::default(),
            &emu,
        );
        assert!(st.line.is_empty(), "Ctrl+C clears the line");
        assert_eq!(history.lock().unwrap().len(), 0, "nothing was recorded");

        for ch in "   ".chars() {
            track_line(
                &mut st,
                &egui::Event::Text(ch.to_string()),
                Modifiers::default(),
                &emu,
            );
        }
        track_line(
            &mut st,
            &key_event(egui::Key::Enter, Modifiers::default()),
            Modifiers::default(),
            &emu,
        );
        assert_eq!(history.lock().unwrap().len(), 0, "blanks are not commands");
    }

    /// The line the history keeps is the one the shell ended up with.
    ///
    /// `kvi<Tab>` is completed by the shell to `kvirsh`, and the completion is
    /// written on the far side of the wire: the widget's buffer still says
    /// `kvi`. At Enter the screen is read from where the line started, so the
    /// command that actually ran is what gets filed.
    #[test]
    fn a_completed_line_is_filed_as_the_shell_has_it() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(6, 40, 0)));
        // The prompt is already on screen when the user starts typing, and the
        // shell echoes what is typed, as a real one does.
        emu.lock().unwrap().feed(b"[root@host ~]# ");
        let mut st = State::default();
        st.history = Some(history.clone());
        let origin = caret_origin(&emu);
        st.line_origin = origin;

        for ch in "kvi".chars() {
            emu.lock().unwrap().feed(ch.to_string().as_bytes());
            track_line(
                &mut st,
                &egui::Event::Text(ch.to_string()),
                Modifiers::default(),
                &emu,
            );
        }
        assert_eq!(st.line, "kvi");
        // The shell receives the Tab and completes; the buffer knows nothing.
        st.tabbed = true;
        emu.lock().unwrap().feed(b"rsh");
        assert_eq!(st.line, "kvi", "the model does not see the completion");

        track_line(
            &mut st,
            &key_event(egui::Key::Enter, Modifiers::default()),
            Modifiers::default(),
            &emu,
        );
        assert_eq!(
            history.lock().unwrap().recent().next().map(String::as_str),
            Some("kvirsh"),
            "the completed command, not the fragment that was typed"
        );
    }

    /// A typed line whose screen never echoed is not filed: that is what a
    /// password prompt looks like, and history is plaintext.
    #[test]
    fn an_unechoed_line_is_not_recorded() {
        let history = Arc::new(Mutex::new(crate::history::History::default()));
        let emu = Arc::new(Mutex::new(Emulator::new(6, 40, 0)));
        let mut st = State::default();
        st.history = Some(history.clone());
        for ch in "hunter2".chars() {
            track_line(
                &mut st,
                &egui::Event::Text(ch.to_string()),
                Modifiers::default(),
                &emu,
            );
        }
        track_line(
            &mut st,
            &key_event(egui::Key::Enter, Modifiers::default()),
            Modifiers::default(),
            &emu,
        );
        assert_eq!(
            history.lock().unwrap().recent().next(),
            None,
            "an echo-off line was written to the history"
        );
    }

    /// The arrow keys belong to the list only while it is open: with it shut,
    /// Up must reach the shell's own history untouched.
    #[test]
    fn the_arrows_only_move_the_list_while_it_is_open() {
        let mut st = State::default();
        st.suggesting = false;
        let up = key_event(egui::Key::ArrowUp, Modifiers::default());
        assert!(
            !take_suggestion_key(&mut st, &up),
            "closed: the shell gets it"
        );

        st.suggesting = true;
        assert!(take_suggestion_key(&mut st, &up), "open: the list takes it");
        assert_eq!(
            st.pick,
            crate::history::SUGGESTIONS - 1,
            "Up wraps to the end"
        );

        let down = key_event(egui::Key::ArrowDown, Modifiers::default());
        assert!(take_suggestion_key(&mut st, &down));
        assert_eq!(st.pick, 0, "Down wraps back to the start");

        // Escape shuts the list and is swallowed, so it does not also reach
        // whatever program is running.
        let escape = key_event(egui::Key::Escape, Modifiers::default());
        assert!(take_suggestion_key(&mut st, &escape));
        assert!(!st.suggesting);

        // A Ctrl chord is not the list's business.
        st.suggesting = true;
        let ctrl_c = key_event(
            egui::Key::C,
            Modifiers {
                ctrl: true,
                ..Default::default()
            },
        );
        assert!(!take_suggestion_key(&mut st, &ctrl_c));
    }

    /// A list that merely appeared does not eat the shell's Tab.
    ///
    /// The drop-down opens whenever the typed line has any history match, which
    /// in a long session is most of the time. Taking Tab on that basis meant
    /// `cd Doc<Tab>` inserted a history line instead of reaching bash, and the
    /// same for the first Enter. Both are taken only after the arrows have
    /// picked something, which is the user saying they want the list.
    #[test]
    fn an_unpicked_list_leaves_tab_and_enter_to_the_shell() {
        let mut st = State::default();
        st.suggesting = true;
        assert!(!st.pick_moved);

        let tab = key_event(egui::Key::Tab, Modifiers::default());
        let enter = key_event(egui::Key::Enter, Modifiers::default());
        assert!(
            !take_suggestion_key(&mut st, &tab),
            "a list nobody has walked through must not take Tab"
        );
        assert!(!take_suggestion_key(&mut st, &enter), "nor Enter");

        // Once an arrow moves the pick, both belong to the list.
        let down = key_event(egui::Key::ArrowDown, Modifiers::default());
        assert!(take_suggestion_key(&mut st, &down));
        assert!(st.pick_moved);
        assert!(
            take_suggestion_key(&mut st, &tab),
            "after a pick, Tab inserts it"
        );

        // Closing the list clears the claim.
        st.pick_moved = false;
        st.suggesting = false;
        assert!(!take_suggestion_key(&mut st, &enter));
    }

    fn key_event(key: egui::Key, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// A URL is read off the row it sits on, and the punctuation that ends a
    /// sentence is not part of it - otherwise every link in prose would open
    /// the wrong page.
    /// One cell per grid column, the way the pointer path builds a row.
    fn cells(line: &str) -> Vec<String> {
        line.chars().map(|ch| ch.to_string()).collect()
    }

    /// The grid column a substring starts at.
    ///
    /// Counted in characters, not bytes, because a row is one cell per column:
    /// an ideograph before the needle is three bytes and one cell.
    fn column_of(line: &str, needle: &str) -> usize {
        let at = line
            .find(needle)
            .expect("the test line contains the needle");
        line[..at].chars().count()
    }

    /// The column the scheme itself starts at, given a line holding a URL.
    ///
    /// The last run of ASCII letters and digits before "://" is the scheme's
    /// name; the column that name begins at is where a pointer on the link
    /// would be.
    fn scheme_column(line: &str) -> usize {
        let slashes = column_of(line, "://");
        let name = line[..line.find("://").expect("the test line holds a URL")]
            .chars()
            .rev()
            .take_while(|ch| ch.is_ascii_alphanumeric())
            .count();
        slashes - name
    }

    #[test]
    fn a_url_is_found_up_to_its_punctuation() {
        let cases = [
            (
                "see https://example.com/docs for more",
                "https://example.com/docs",
            ),
            ("https://example.com/a.", "https://example.com/a"),
            ("(https://example.com/x)", "https://example.com/x"),
            (
                "https://en.wikipedia.org/wiki/Rust_(language)",
                "https://en.wikipedia.org/wiki/Rust_(language)",
            ),
            (
                "http://localhost:8080/path?q=1,",
                "http://localhost:8080/path?q=1",
            ),
            ("ftp://files.example.org/pub", "ftp://files.example.org/pub"),
        ];
        for (line, want) in cases {
            // Point at the first column of the scheme itself, which is what a
            // pointer sitting on the link would report.
            let row = cells(line);
            let found = url_at(&row, scheme_column(line));
            assert_eq!(found.as_deref(), Some(want), "line: {line:?}");
        }
        assert_eq!(url_at(&cells("no link here"), 0), None);
        assert_eq!(
            url_at(&cells("https://"), 0),
            None,
            "a bare scheme is not a link"
        );
    }

    /// A row with ideographs before the link: a wide character occupies two
    /// grid columns, so a byte offset would point at the wrong column and the
    /// link would only answer when the pointer was several cells away.
    #[test]
    fn a_url_after_wide_characters_is_hit_at_its_own_columns() {
        // Each character is one cell in this test, so the ideographs count as
        // one column each and the URL starts at column 3.
        let line = "中文 https://a.example/x";
        let row = cells(line);
        let start = scheme_column(line);
        assert_eq!(start, 3, "the test line is not shaped as expected");
        assert_eq!(
            url_at(&row, start).as_deref(),
            Some("https://a.example/x"),
            "the scheme's own column must find the link"
        );
        assert_eq!(
            url_at(&row, start - 1),
            None,
            "the space before it is not part of the link"
        );
        // Every column the address covers answers, and the last one too.
        for column in start..start + "https://a.example/x".chars().count() {
            assert_eq!(
                url_at(&row, column).as_deref(),
                Some("https://a.example/x"),
                "column {column} is inside the link"
            );
        }
        assert_eq!(
            url_at(&row, start + "https://a.example/x".chars().count()),
            None,
            "the column after the link is not part of it"
        );
    }

    #[test]
    fn inverse_colours_swap_resolved_defaults_and_preserve_background_intensity() {
        let palette = Palette::preset("Classic");
        let mut parser = vt100::Parser::new(1, 8, 0);
        parser.process(b"\x1b[36;7mA\x1b[0;1;32;7mB\x1b[0;1;46;7mC\x1b[0;7mD");
        let screen = parser.screen();
        let runs: Vec<_> = (0..4)
            .map(|col| run_style(screen.cell(0, col).unwrap(), &palette, None, 0, col))
            .collect();
        assert_eq!(runs[0].fg, rgb(palette.background));
        assert_eq!(runs[0].bg, rgb(palette.ansi[6]));
        assert_eq!(runs[1].fg, rgb(palette.background));
        assert_eq!(runs[1].bg, rgb(palette.ansi[10]));
        assert_eq!(runs[2].fg, rgb(palette.ansi[6]));
        assert_eq!(runs[2].bg, rgb(palette.foreground));
        assert_eq!(runs[3].fg, rgb(palette.background));
        assert_eq!(runs[3].bg, rgb(palette.foreground));
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::default(),
        }
    }

    fn preedit(text: &str) -> egui::Event {
        egui::Event::Ime(egui::ImeEvent::Preedit {
            text: text.into(),
            active_range_chars: Some(0..text.chars().count()),
        })
    }

    fn input_bytes(st: &mut State, events: Vec<egui::Event>) -> Vec<u8> {
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let mut events = events;
        keyboard_events(
            &mut events,
            &emu,
            st,
            TermState {
                bracketed_paste: true,
                ..Default::default()
            },
            &mut Output::default(),
            Modifiers::default(),
        )
    }

    /// The same, with modifiers held - what a real frame looks like while a
    /// chord is being pressed.
    fn input_bytes_with(st: &mut State, events: Vec<egui::Event>, held: Modifiers) -> Vec<u8> {
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let mut events = events;
        keyboard_events(
            &mut events,
            &emu,
            st,
            TermState {
                bracketed_paste: true,
                ..Default::default()
            },
            &mut Output::default(),
            held,
        )
    }

    #[test]
    fn ime_candidates_stay_local_and_commit_utf8_once() {
        let mut st = State::default();
        assert!(input_bytes(&mut st, vec![key(egui::Key::N), preedit("ni hao")]).is_empty());
        assert_eq!(st.ime.text, "ni hao");
        for key in [
            egui::Key::Enter,
            egui::Key::Backspace,
            egui::Key::ArrowDown,
            egui::Key::Space,
            egui::Key::Num1,
        ] {
            assert!(input_bytes(&mut st, vec![self::key(key)]).is_empty());
        }
        let commit = egui::Event::Ime(egui::ImeEvent::Commit("你好、日本語、한글🙂".into()));
        assert_eq!(
            input_bytes(&mut st, vec![preedit(""), key(egui::Key::Enter), commit]),
            "你好、日本語、한글🙂".as_bytes(),
        );
        assert!(st.ime.text.is_empty());
        assert_eq!(input_bytes(&mut st, vec![key(egui::Key::Enter)]), b"\r");
    }

    #[test]
    fn ime_commit_before_accept_key_does_not_execute_command() {
        let mut st = State::default();
        assert_eq!(
            input_bytes(
                &mut st,
                vec![
                    egui::Event::Ime(egui::ImeEvent::Commit("中文".into())),
                    key(egui::Key::Enter),
                ]
            ),
            "中文".as_bytes()
        );
        assert_eq!(
            input_bytes(&mut st, vec![key(egui::Key::Backspace)]),
            b"\x7f"
        );
    }

    #[test]
    #[allow(deprecated)] // Disabled is the XIM fallback signal this test covers.
    fn a_new_composition_after_a_commit_reserves_keys_again() {
        let mut st = State::default();
        assert_eq!(
            input_bytes(
                &mut st,
                vec![
                    egui::Event::Ime(egui::ImeEvent::Commit("你好".into())),
                    preedit("ni"),
                    key(egui::Key::Enter),
                    egui::Event::Ime(egui::ImeEvent::Commit("你".into())),
                ]
            ),
            "你好你".as_bytes()
        );
        // If the input method disappears, the same key is ordinary input
        // again.
        assert_eq!(
            input_bytes(
                &mut st,
                vec![
                    egui::Event::Ime(egui::ImeEvent::Commit("x".into())),
                    egui::Event::Ime(egui::ImeEvent::Disabled),
                    key(egui::Key::Enter),
                ]
            ),
            "x\r".as_bytes()
        );
    }

    #[test]
    fn text_after_a_commit_in_the_same_frame_is_not_swallowed() {
        let mut st = State::default();
        assert_eq!(
            input_bytes(
                &mut st,
                vec![
                    egui::Event::Ime(egui::ImeEvent::Commit("你好".into())),
                    egui::Event::Text("a".into()),
                ]
            ),
            "你好a".as_bytes()
        );
        // The accepting Enter still cannot run the command, whichever side of
        // the commit it arrives on.
        assert_eq!(
            input_bytes(
                &mut st,
                vec![
                    egui::Event::Ime(egui::ImeEvent::Commit("你好".into())),
                    key(egui::Key::Enter),
                ]
            ),
            "你好".as_bytes()
        );
    }

    #[test]
    fn cancelling_composition_restores_normal_terminal_keys() {
        let mut st = State::default();
        input_bytes(&mut st, vec![preedit("zhong")]);
        assert!(input_bytes(&mut st, vec![key(egui::Key::Escape), preedit("")]).is_empty());
        assert!(st.ime.text.is_empty());
        assert_eq!(
            input_bytes(&mut st, vec![key(egui::Key::ArrowUp)]),
            b"\x1b[A"
        );
    }

    #[test]
    fn fallback_keys_after_preedit_dismissal_survive_in_the_same_frame() {
        let mut st = State::default();
        input_bytes(&mut st, vec![preedit("nihao")]);
        assert_eq!(
            input_bytes(
                &mut st,
                vec![
                    preedit(""),
                    egui::Event::Text("firstkey".into()),
                    key(egui::Key::Enter)
                ]
            ),
            b"firstkey\r"
        );
    }

    #[test]
    fn long_paste_does_not_grow_the_tracked_line_past_its_byte_budget() {
        let mut st = State::default();
        let text = "中".repeat(30_000);
        let _ = input_bytes(&mut st, vec![egui::Event::Paste(text)]);
        assert!(
            st.line.len() <= MAX_TRACKED_LINE,
            "tracked line grew to {} bytes",
            st.line.len()
        );
    }

    #[test]
    fn unicode_typing_and_bracketed_paste_remain_distinct() {
        let mut st = State::default();
        assert_eq!(
            input_bytes(&mut st, vec![egui::Event::Text("é".into())]),
            "é".as_bytes()
        );
        assert_eq!(
            input_bytes(&mut st, vec![egui::Event::Text("中文🙂".into())]),
            "中文🙂".as_bytes()
        );
        assert_eq!(
            input_bytes(&mut st, vec![egui::Event::Paste("中文".into())]),
            "\x1b[200~中文\x1b[201~".as_bytes()
        );
    }

    fn terminal_frame(
        ctx: &Context,
        st: &mut State,
        emu: &Arc<Mutex<Emulator>>,
        backend: &Arc<Mutex<Option<Backend>>>,
        events: Vec<egui::Event>,
        other_focus: bool,
    ) -> egui::FullOutput {
        let pending: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let palette = Palette::default();
        let font = FontId::monospace(16.0);
        let style = Style {
            grid: measured_grid(&font, 1.0),
            font,
            palette: &palette,
            cursor_on: true,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
            report_input: false,
            copy_on_select: false,
            right_click_paste: false,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                events,
                ..Default::default()
            },
            |ui| {
                if other_focus {
                    ui.memory_mut(|mem| mem.request_focus(egui::Id::new("other-input")));
                }
                show(ui, emu, backend, &pending, st, &style, None);
            },
        );
        output.textures_delta.clear();
        output
    }

    #[test]
    fn shell_readiness_focuses_once_and_accepts_the_first_input() {
        let ctx = Context::default();
        let mut st = State::default();
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let backend = Arc::new(Mutex::new(None));
        let output = terminal_frame(&ctx, &mut st, &emu, &backend, vec![], true);
        assert!(!st.connected_focus);
        assert!(output.platform_output.ime.is_none());

        let (handle, mut rx) = crate::ssh::client::TerminalHandle::test_channel();
        *backend.lock().unwrap() = Some(Backend::Ssh(handle));
        let output = terminal_frame(
            &ctx,
            &mut st,
            &emu,
            &backend,
            vec![egui::Event::Text("首字".into())],
            false,
        );
        assert!(st.connected_focus);
        assert!(output.platform_output.ime.is_some());
        assert!(
            matches!(rx.try_recv(), Ok(crate::ssh::client::TermInput::Data(bytes)) if bytes == "首字".as_bytes())
        );

        terminal_frame(
            &ctx,
            &mut st,
            &emu,
            &backend,
            vec![preedit("zhongwen")],
            false,
        );
        assert!(
            rx.try_recv().is_err(),
            "preedit must never reach the SSH channel"
        );
        terminal_frame(
            &ctx,
            &mut st,
            &emu,
            &backend,
            vec![
                key(egui::Key::Enter),
                egui::Event::Ime(egui::ImeEvent::Commit("中文".into())),
            ],
            false,
        );
        assert!(
            matches!(rx.try_recv(), Ok(crate::ssh::client::TermInput::Data(bytes)) if bytes == "中文".as_bytes())
        );
        assert!(
            rx.try_recv().is_err(),
            "the accept key must not send an extra command"
        );

        let output = terminal_frame(&ctx, &mut st, &emu, &backend, vec![], true);
        assert!(
            output.platform_output.ime.is_none(),
            "a ready shell must not repeatedly steal focus"
        );
        assert_eq!(
            ctx.memory(|mem| mem.focused()),
            Some(egui::Id::new("other-input"))
        );
    }

    #[test]
    fn a_plain_keystroke_does_not_send_a_new_ime_spot() {
        // `XSetICValues` has no deadline. Moving the spot for a Latin
        // keystroke turned every character into a round trip to fcitx, and a
        // stopped fcitx froze the window one key after it stopped answering.
        let spot = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1.0, 16.0)));
        assert!(!ime_spot_needs_sending(spot, false, false));
        assert!(ime_spot_needs_sending(None, false, false));
        assert!(ime_spot_needs_sending(spot, true, false));
        assert!(ime_spot_needs_sending(spot, false, true));
    }

    #[test]
    fn ime_tracks_terminal_cursor_and_clears_on_focus_loss() {
        let ctx = Context::default();
        let mut st = State {
            want_focus: true,
            ..Default::default()
        };
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        emu.lock().unwrap().feed(b"\x1b[3;5H");
        let backend = Arc::new(Mutex::new(None));
        let output = terminal_frame(&ctx, &mut st, &emu, &backend, vec![], false);
        let ime = output.platform_output.ime.unwrap();
        let grid = measured_grid(&FontId::monospace(16.0), 1.0);
        assert!((ime.cursor_rect.left() - 4.0 * grid.cell.x).abs() < 0.1);
        assert!((ime.cursor_rect.top() - 2.0 * grid.cell.y).abs() < 0.1);
        // The integration sends `rect` to the native IME; it must be the
        // caret area rather than the entire terminal widget.
        assert_eq!(ime.rect, ime.cursor_rect);
        assert_eq!(ime.purpose, egui::IMEPurpose::Terminal);
        assert_eq!(ime.rect.width(), 1.0);
        assert_eq!(ime.rect.height(), grid.cell.y);
        let output = terminal_frame(&ctx, &mut st, &emu, &backend, vec![preedit("nihao")], false);
        assert_eq!(st.ime.text, "nihao");
        let composing_ime = output.platform_output.ime.as_ref().unwrap();
        assert_eq!(composing_ime.rect, composing_ime.cursor_rect);
        assert_eq!(composing_ime.rect.top(), ime.rect.top());
        assert!(composing_ime.rect.left() > ime.rect.left());
        assert!(output
            .shapes
            .iter()
            .any(|s| matches!(&s.shape, egui::Shape::Text(text) if text.galley.text() == "nihao")));
        assert!(!emu.lock().unwrap().screen().contents().contains("nihao"));
        let output = terminal_frame(&ctx, &mut st, &emu, &backend, vec![], true);
        assert!(output.platform_output.ime.is_none());
        assert!(st.ime.text.is_empty());
    }

    fn check_mixed_baselines(fonts: egui::FontDefinitions, text: &str) {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let ctx = Context::default();
            ctx.set_fonts(fonts.clone());
            ctx.set_pixels_per_point(scale);
            for size in [12.0, 14.0, 18.0] {
                for spacing in [0.8, 1.2] {
                    let font = FontId::monospace(size);
                    let palette = Palette::default();
                    let mut term = Emulator::new(3, 100, 0);
                    // Also exercise colour/italic sections and a Latin-only row.
                    term.feed(format!("{text}\x1b[31;3m tail\x1b[0m\r\nHxlp|_").as_bytes());
                    let mut grid = Grid::default();
                    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                        grid = Grid::measure(&ctx, &font, spacing);
                        let style = Style {
                            font: font.clone(),
                            grid,
                            palette: &palette,
                            cursor_on: false,
                            pad: 0.0,
                            radius: 0.0,
                            border: Color32::TRANSPARENT,
                            report_input: false,
                            copy_on_select: false,
                            right_click_paste: false,
                        };
                        paint(
                            ui.painter(),
                            &ctx,
                            Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 300.0)),
                            &term,
                            &style,
                            &mut Guesses::default(),
                            None,
                            3,
                            100,
                            0,
                            true,
                        );
                    });
                    output.textures_delta.clear();
                    let mut checked = 0;
                    for clipped in &output.shapes {
                        let egui::Shape::Text(painted) = &clipped.shape else {
                            continue;
                        };
                        let row_index = ((painted.pos.y - grid.inset) / grid.cell.y).round();
                        let expected = row_index * grid.cell.y + grid.baseline;
                        let original =
                            ctx.fonts_mut(|fonts| fonts.layout_job((*painted.galley.job).clone()));
                        for (row, before) in painted.galley.rows.iter().zip(&original.rows) {
                            let baseline = row.glyphs[0].pos.y;
                            assert!(
                                (painted.pos.y + baseline - expected).abs() < 0.01,
                                "mixed and Latin-only rows must use the grid baseline"
                            );
                            for (index, glyph) in row.glyphs.iter().enumerate() {
                                assert!((glyph.pos.y - baseline).abs() < 0.01,
                                    "{:?} baseline {} differs from {baseline} at {size} pt / {scale}x",
                                    glyph.chr, glyph.pos.y);
                                let old = &before.glyphs[index];
                                assert_eq!(glyph.pos.x, old.pos.x, "columns must stay fixed");
                                let start = glyph.first_vertex as usize;
                                let end = row
                                    .glyphs
                                    .get(index + 1)
                                    .map_or(row.visuals.glyph_vertex_range.end, |next| {
                                        next.first_vertex as usize
                                    });
                                for vertex in start..end {
                                    let a = row.visuals.mesh.vertices[vertex];
                                    let b = before.visuals.mesh.vertices[vertex];
                                    assert_eq!(a.pos.x, b.pos.x);
                                    assert_eq!(a.uv, b.uv);
                                    assert_eq!(a.color, b.color);
                                    assert!(
                                        (a.pos.y - b.pos.y - (baseline - old.pos.y)).abs() < 0.01,
                                        "glyph mesh must move with its baseline"
                                    );
                                }
                                checked += 1;
                            }
                            assert_eq!(row.visuals.mesh_bounds, row.visuals.mesh.calc_bounds());
                        }
                    }
                    assert!(
                        checked > text.chars().count(),
                        "no terminal text was painted"
                    );
                }
            }
        }
    }

    #[test]
    fn fallback_text_shares_the_terminal_baseline() {
        check_mixed_baselines(egui::FontDefinitions::default(), "Hxlp|_ \u{1f600} English");
    }

    #[cfg(windows)]
    #[test]
    fn chinese_and_english_share_the_terminal_baseline() {
        let mut fonts = egui::FontDefinitions::default();
        let Ok(data) = std::fs::read(r"C:\Windows\Fonts\msyh.ttc") else {
            eprintln!("skipping CJK font check: Microsoft YaHei is not installed");
            return;
        };
        fonts.font_data.insert(
            "CJK".to_string(),
            Arc::new(egui::FontData::from_owned(data)),
        );
        fonts
            .families
            .get_mut(&egui::FontFamily::Monospace)
            .unwrap()
            .push("CJK".to_string());
        check_mixed_baselines(fonts, "INFO 请求参数值: callChannel 返回值: 成功 200");
    }

    /// `Grid::measure` for `font`, taken in a context of its own: egui has no
    /// fonts until a context has begun a pass, and a test measures before it
    /// draws anything. Both contexts are the default ones at one point per
    /// point, so what one measures is what the other draws.
    fn measured_grid(font: &FontId, line_spacing: f32) -> Grid {
        let ctx = egui::Context::default();
        // The font atlas only exists once a pass has begun.
        ctx.begin_pass(egui::RawInput::default());
        Grid::measure(&ctx, font, line_spacing)
    }

    /// The grid of `font` pinned to `cell`, so a test can name a column in
    /// points without caring how tall a row the face behind it asks for.
    fn pinned_grid(font: &FontId, cell: Vec2) -> Grid {
        Grid {
            cell,
            ..measured_grid(font, 1.0)
        }
    }

    // Every cell has to land on its own column. A character the terminal face
    // cannot paint arrives from a fallback face with a different advance, and left
    // to itself that glyph drags the rest of the row sideways with it.
    #[test]
    fn a_fallback_glyph_leaves_the_grid_where_it_is() {
        let ctx = egui::Context::default();
        // The font atlas only exists once a pass has begun.
        ctx.begin_pass(egui::RawInput::default());
        let font = FontId::monospace(14.0);
        let cell = ctx.fonts_mut(|fonts| fonts.glyph_width(&font, 'M'));
        assert!(cell > 0.0, "the test needs a font to measure");

        // A grinning face is in none of the text faces, so an emoji fallback
        // paints it - at an advance nothing like the terminal's.
        let cells = [('a', 1), ('\u{1f600}', 1), ('b', 1)];
        let mut jobs = [LayoutJob::default(), LayoutJob::default()];
        let mut guesses = Guesses::default();
        append_cells(
            &mut jobs,
            false,
            &mut guesses,
            &ctx,
            &font,
            cell,
            &cells,
            TextFormat::default(),
        );
        let galley = ctx.fonts_mut(|fonts| fonts.layout_job(std::mem::take(&mut jobs[LETTERS])));
        let last = galley.rows[0]
            .glyphs
            .last()
            .expect("the run should have painted");
        assert!(
            (last.pos.x - 2.0 * cell).abs() < 0.5,
            "the third cell drifted to {} instead of {}",
            last.pos.x,
            2.0 * cell
        );
    }

    // A block cursor fills its cell, as a terminal cursor does, so the text it
    // belongs to has to hold the middle of that cell. A face keeps most of its
    // blank in the box below the baseline - egui keeps all of its line gap there
    // - so a row centred on the box it is laid out in writes its letters above
    // the block, and the pair reads as two lines rather than one.
    #[test]
    fn the_cursor_block_holds_the_text_it_sits_on() {
        let emu = Arc::new(Mutex::new(Emulator::new(4, 20, 0)));
        let backend = Arc::new(Mutex::new(None));
        let pending: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let palette = Palette::default();
        // Ascenders, descenders and the underscore: the tallest and the lowest
        // ink a row of text can carry, so the row is measured over all of it.
        emu.lock().unwrap().feed(b"Hxlp|_");
        let font = FontId::monospace(16.0);
        let grid = measured_grid(&font, 1.0);
        let ctx = egui::Context::default();
        let style = Style {
            font,
            grid,
            palette: &palette,
            cursor_on: true,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
            report_input: false,
            copy_on_select: false,
            right_click_paste: false,
        };
        let mut st = State::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                ..Default::default()
            },
            |ui| {
                let _ = show(ui, &emu, &backend, &pending, &mut st, &style, None);
            },
        );
        // There is no renderer here to apply the font texture to.
        output.textures_delta.clear();

        let (row, col) = emu.lock().unwrap().cursor();
        let block = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(boxed) => Some(boxed.rect),
                _ => None,
            })
            .find(|boxed| {
                (boxed.center().x - (col as f32 + 0.5) * grid.cell.x).abs() < 0.5
                    && (boxed.width() - (grid.cell.x - 2.0)).abs() < 0.5
            })
            .expect("the grid painted no cursor");
        let ink = output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(painted) if painted.galley.text().contains("Hxlp") => {
                    Some(painted.pos.y + painted.galley.mesh_bounds.center().y)
                }
                _ => None,
            })
            .expect("the grid painted no text");
        assert_eq!((row, col), (0, 6), "the test draws one word and a cursor");
        assert!(
            (block.center().y - ink).abs() <= 0.75,
            "the block on row {row} is centred on {} while its text is centred on {}",
            block.center().y,
            ink,
        );
    }

    /// Text the face can paint on its own stays one run: snapping a grid that
    /// already lines up would only buy layout work.
    #[test]
    fn text_that_already_lines_up_stays_one_run() {
        let ctx = egui::Context::default();
        // The font atlas only exists once a pass has begun.
        ctx.begin_pass(egui::RawInput::default());
        let font = FontId::monospace(14.0);
        let cell = ctx.fonts_mut(|fonts| fonts.glyph_width(&font, 'M'));
        let cells: Vec<(char, u16)> = "docker compose up".chars().map(|ch| (ch, 1)).collect();
        let mut jobs = [LayoutJob::default(), LayoutJob::default()];
        let mut guesses = Guesses::default();
        append_cells(
            &mut jobs,
            false,
            &mut guesses,
            &ctx,
            &font,
            cell,
            &cells,
            TextFormat::default(),
        );
        assert_eq!(
            jobs[LETTERS].sections.len(),
            1,
            "an aligned run must not split"
        );
    }

    // One glyph from a fallback face used to drag every cell after it off its
    // column, which is how a box painted by a monitoring program ends up torn
    // apart. Whatever a font does with a glyph, it has to start on a boundary.
    #[test]
    fn every_glyph_lands_on_a_cell_column() {
        let emu = Arc::new(Mutex::new(Emulator::new(3, 60, 0)));
        let backend = Arc::new(Mutex::new(None));
        let pending: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let palette = Palette::default();
        let cell = Vec2::new(8.0, 16.0);
        let font = FontId::monospace(14.0);
        // Box drawing, the shades and the eighth blocks a bar is drawn from,
        // braille, and one ideograph: egui's own faces hold none of these.
        let art = ("\u{250c}\u{2500}\u{2500} Speed \u{2500}\u{2510}\u{2591}\u{2592}\u{2593}\u{2588}\u{2581}\u{2800}\u{7528} tail\u{0d}\u{0a}").repeat(3);
        emu.lock().unwrap().feed(art.as_bytes());

        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 300.0),
            )),
            ..Default::default()
        };
        let style = Style {
            font: font.clone(),
            grid: pinned_grid(&font, cell),
            palette: &palette,
            cursor_on: false,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
            report_input: false,
            copy_on_select: false,
            right_click_paste: false,
        };
        let mut st = State::default();
        let mut output = ctx.run_ui(raw, |ui| {
            let _ = show(ui, &emu, &backend, &pending, &mut st, &style, None);
        });
        // There is no renderer here to apply the font texture to.
        output.textures_delta.clear();

        let mut columns: Vec<f32> = Vec::new();
        for clipped in &output.shapes {
            let egui::Shape::Text(painted) = &clipped.shape else {
                continue;
            };
            for row in &painted.galley.rows {
                for glyph in &row.glyphs {
                    columns.push(painted.pos.x + glyph.pos.x);
                }
            }
        }
        assert!(columns.len() > 60, "the grid painted nothing to check");
        let left = columns.iter().cloned().fold(f32::INFINITY, f32::min);
        for x in columns {
            let drift = (x - left).rem_euclid(cell.x);
            // egui lands a glyph on a whole pixel, so a column can sit a pixel off
            // its neighbour; anything wider than that has slid out of its cell.
            assert!(
                drift.min(cell.x - drift) < 1.5,
                "a glyph sits {} points off its column",
                drift.min(cell.x - drift)
            );
        }
    }
    // A click on the right-click menu lands inside the grid rect as far as raw
    // pointer input is concerned, and must not be read as a click on a cell -
    // that would collapse the selection the menu is about to copy.
    #[test]
    fn a_click_on_the_menu_leaves_the_selection_alone() {
        let emu = Arc::new(Mutex::new(Emulator::new(4, 20, 0)));
        let backend = Arc::new(Mutex::new(None));
        let pending: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let palette = Palette::default();
        let font = FontId::monospace(12.0);
        let grid = pinned_grid(&font, Vec2::new(8.0, 16.0));
        let before = Some(Selection {
            start: (0, 0),
            end: (0, 3),
        });
        let at = egui::pos2(20.0, 10.0);

        for menu_open in [true, false] {
            let mut st = State {
                selection: before,
                ..State::default()
            };
            let ctx = egui::Context::default();
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 200.0),
                )),
                ..Default::default()
            };
            let events = vec![
                egui::Event::PointerMoved(at),
                egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let style = Style {
                font: font.clone(),
                grid,
                palette: &palette,
                cursor_on: true,
                pad: 0.0,
                radius: 0.0,
                border: Color32::TRANSPARENT,
                report_input: false,
                copy_on_select: false,
                right_click_paste: false,
            };
            let mut popup_id = None;
            let mut output = ctx.run_ui(raw.clone(), |ui| {
                let (_, response) = show(ui, &emu, &backend, &pending, &mut st, &style, None);
                popup_id = Some(egui::Popup::default_response_id(&response));
            });
            output.textures_delta.clear();
            raw.events = events;
            let mut output = ctx.run_ui(raw, |ui| {
                if menu_open {
                    egui::Popup::open_id(ui.ctx(), popup_id.unwrap());
                }
                let _ = show(ui, &emu, &backend, &pending, &mut st, &style, None);
            });
            // There is no renderer here to apply the font texture to.
            output.textures_delta.clear();

            if menu_open {
                assert_eq!(st.selection, before, "the menu click moved the selection");
                assert!(!st.dragging, "the menu click started a drag");
            } else {
                assert_ne!(st.selection, before, "a click on the grid must start one");
                assert!(st.dragging);
            }
        }
    }

    /// What one laid-out frame of the widget reported.
    struct Drawn {
        /// The cost of one cell, as the widget was told to lay it out.
        cell: Vec2,
        /// The grid the screen ended up with, in cells.
        grid: Vec2,
        out: Output,
        /// A press inside the cells starts a selection drag.
        dragging: bool,
        selection: Option<Selection>,
        /// Every run of text the widget painted, with the height of its top.
        text: Vec<(String, f32)>,
        /// Every box the widget painted, filled or not.
        boxes: Vec<Rect>,
    }

    /// Draw the widget on its own, once per entry of `passes`, and report the
    /// last frame.
    ///
    /// A press only reaches a widget in the frame after the one that painted it:
    /// egui hit-tests against the rectangles the previous pass left behind, so a
    /// single frame can show a notice but never answer to its button.
    ///
    /// The widget is the only thing in the pass and the well has no padding, so
    /// the grid starts at the top-left of the window and the strip reserved
    /// beneath it sits at a height a test can name without measuring anything.
    fn frames(notice: Option<&Notice>, passes: Vec<Vec<egui::Event>>) -> Drawn {
        let emu = Arc::new(Mutex::new(Emulator::new(24, 80, 0)));
        let backend = Arc::new(Mutex::new(None));
        let pending: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let palette = Palette::default();
        let cell = Vec2::new(8.0, 16.0);
        let font = FontId::monospace(14.0);
        let style = Style {
            font: font.clone(),
            grid: pinned_grid(&font, cell),
            palette: &palette,
            cursor_on: false,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
            report_input: false,
            copy_on_select: false,
            right_click_paste: false,
        };
        let mut st = State::default();
        let ctx = egui::Context::default();
        let mut drawn = Vec::new();
        for events in passes {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 400.0))),
                events,
                ..Default::default()
            };
            let mut out = Output::default();
            let mut output = ctx.run_ui(raw, |ui| {
                out = show(ui, &emu, &backend, &pending, &mut st, &style, notice).0;
            });
            // There is no renderer here to apply the font texture to.
            output.textures_delta.clear();
            let (rows, cols) = emu.lock().unwrap().size();
            let text: Vec<(String, f32)> = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(painted) => {
                        Some((painted.galley.text().to_string(), painted.pos.y))
                    }
                    _ => None,
                })
                .collect();
            let boxes: Vec<Rect> = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Rect(boxed) => Some(boxed.rect),
                    _ => None,
                })
                .collect();
            drawn.push(Drawn {
                cell,
                grid: Vec2::new(cols as f32, rows as f32),
                out,
                dragging: st.dragging,
                selection: st.selection,
                text,
                boxes,
            });
        }
        drawn
            .pop()
            .expect("a widget that is never drawn has nothing to report")
    }

    /// One frame of [`frames`].
    fn drawn(notice: Option<&Notice>, events: Vec<egui::Event>) -> Drawn {
        frames(notice, vec![events])
    }

    #[test]
    fn selection_is_updated_and_painted_while_the_mouse_is_held() {
        for (start, end) in [((0, 2), (0, 6)), ((0, 6), (0, 2)), ((0, 2), (1, 4))] {
            let position =
                |(row, col): (u16, u16)| Pos2::new(col as f32 * 8.0 + 4.0, row as f32 * 16.0 + 8.0);
            let press = egui::Event::PointerButton {
                pos: position(start),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            };
            let passes = vec![
                vec![],
                vec![egui::Event::PointerMoved(position(start)), press],
                vec![egui::Event::PointerMoved(position(end))],
            ];
            let selected = Selection { start, end };
            let normalized = selected.normalized();
            let last_col = if start.0 == end.0 {
                normalized.end.1
            } else {
                79
            };
            let expected = Rect::from_min_max(
                Pos2::new(normalized.start.1 as f32 * 8.0, 0.0),
                Pos2::new((last_col + 1) as f32 * 8.0, 16.0),
            );
            // Check both the movement frame and an idle frame with the button
            // still held: no release or later pointer event should be needed.
            for idle in [false, true] {
                let mut events = passes.clone();
                if idle {
                    events.push(vec![]);
                }
                let drawn = frames(None, events);
                assert!(drawn.dragging);
                assert_eq!(drawn.selection, Some(selected));
                assert!(drawn.out.copy.is_none(), "dragging must not copy yet");
                assert!(
                    drawn.boxes.contains(&expected),
                    "missing selection {expected:?}: {:?}",
                    drawn.boxes
                );
            }
            let mut events = passes;
            events.push(vec![egui::Event::PointerButton {
                pos: position(end),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }]);
            let drawn = frames(None, events);
            assert!(!drawn.dragging);
            assert_eq!(drawn.selection, Some(selected));
        }
    }

    /// The notice a session that went away is announced with.
    fn hung_up() -> Notice {
        Notice {
            text: "the peer hung up".to_string(),
            action: Some("Reconnect".to_string()),
            tone: Color32::YELLOW,
        }
    }

    /// A double click selects the word under it, and a triple click the row.
    ///
    /// egui reports both on the release and decides which one it is from its
    /// own click history, which raw events cannot set up in a test. So the
    /// widening is checked directly against [`widen`] - the one place a click
    /// becomes a selection - plus the emulator bounds it asks for.
    #[test]
    fn a_double_click_takes_a_word_and_a_triple_click_a_row() {
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        emu.lock()
            .unwrap()
            .feed(b"[root@host ~]# cd /var/log/syslog\r\n");
        // The press put the click cell in place; the release widens it.
        let click = Selection {
            start: (0, 20),
            end: (0, 20),
        };
        // No click history: the bounds the drag produced survive untouched.
        assert_eq!(
            widen(&emu, click, &egui::PointerState::default()),
            click,
            "a plain click keeps the cell it started on"
        );

        // What a double click selects: the word under the pointer, which is the
        // whole path - not the single cell a plain click used to leave behind.
        let (start, end) = emu.lock().unwrap().word_bounds(0, 20);
        let word = emu.lock().unwrap().text_between(start, end);
        assert_eq!(word, "/var/log/syslog");

        // A triple click takes the row.
        let (start, end) = emu.lock().unwrap().line_bounds(0, 20);
        let row = emu.lock().unwrap().text_between(start, end);
        assert_eq!(row, "[root@host ~]# cd /var/log/syslog");
    }

    /// A grid that has merely stopped moving looks exactly like a grid that is
    /// still thinking, so the reason it stopped has to be on the screen: in the
    /// well, and below every row the grid still paints.
    #[test]
    fn a_dead_session_says_so_inside_the_well() {
        let alive = drawn(None, Vec::new());
        let dead = drawn(Some(&hung_up()), Vec::new());
        assert!(
            dead.grid.y < alive.grid.y,
            "the notice was laid over the grid instead of taking a strip off it: {} -> {}",
            alive.grid.y,
            dead.grid.y,
        );
        let strip = dead.grid.y * dead.cell.y;
        let said = dead
            .text
            .iter()
            .find(|(line, _)| line.contains("the peer hung up"))
            .expect("nothing said why the session ended");
        assert!(
            said.1 >= strip && said.1 < strip + STRIP,
            "the reason sits at {} rather than in the strip from {strip} to {}",
            said.1,
            strip + STRIP,
        );
        assert!(
            alive
                .text
                .iter()
                .all(|(line, _)| !line.contains("the peer hung up")),
            "a session that is still running has nothing to report",
        );
    }

    /// The notice is not there to be read and left: it has to start the whole
    /// thing over again.
    ///
    /// There is no button any more. A press anywhere on the strip, or Enter,
    /// brings the session back - the button sat in a corner and was easy to
    /// miss, and the strip is the only live part of a dead terminal anyway.
    #[test]
    fn the_notice_strip_starts_the_session_again() {
        assert!(
            !drawn(None, Vec::new()).out.restart,
            "a session with nothing to say asked for nothing",
        );

        // A click anywhere on the strip.
        let dead = drawn(Some(&hung_up()), Vec::new());
        let strip_top = dead.grid.y * dead.cell.y;
        let at = egui::pos2(dead.cell.x * 2.0, strip_top + STRIP / 2.0);
        let pressed = egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        };
        let released = egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };
        let down = frames(
            Some(&hung_up()),
            vec![vec![], vec![egui::Event::PointerMoved(at), pressed.clone()]],
        );
        assert!(!down.out.restart, "a press on its own starts nothing");
        let click = frames(
            Some(&hung_up()),
            vec![
                vec![],
                vec![egui::Event::PointerMoved(at), pressed, released],
            ],
        );
        assert!(
            click.out.restart,
            "a click on the strip at {at:?} did not ask for the session again",
        );

        // Enter counts only while this terminal holds the keyboard: clicking
        // it first, then pressing Enter.
        let enter_event = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let focused_enter = frames(
            Some(&hung_up()),
            vec![
                vec![],
                vec![
                    egui::Event::PointerMoved(egui::pos2(4.0, 4.0)),
                    egui::Event::PointerButton {
                        pos: egui::pos2(4.0, 4.0),
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: egui::pos2(4.0, 4.0),
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                vec![enter_event.clone()],
            ],
        );
        assert!(
            focused_enter.out.restart,
            "Enter on a focused terminal has to bring the session back",
        );

        // And it must NOT count for a terminal that does not have the
        // keyboard: `ui.input` is the frame's whole event list, so reading it
        // unguarded reconnected a restored tab from inside any dialog.
        let unfocused_enter = frames(Some(&hung_up()), vec![vec![], vec![enter_event]]);
        assert!(
            !unfocused_enter.out.restart,
            "an Enter meant for another widget must not reconnect this session",
        );
    }

    /// The strip belongs to the notice rather than to the grid: reaching the button
    /// must not copy whatever text the pointer passed over.
    #[test]
    fn a_click_on_the_strip_does_not_select_cells() {
        let dead = drawn(Some(&hung_up()), Vec::new());
        let in_the_grid = egui::pos2(4.0, 2.0 * dead.cell.y);
        let on_the_strip = egui::pos2(4.0, dead.grid.y * dead.cell.y + STRIP - 8.0);
        for (at, want) in [(in_the_grid, true), (on_the_strip, false)] {
            let drawn = drawn(
                Some(&hung_up()),
                vec![
                    egui::Event::PointerMoved(at),
                    egui::Event::PointerButton {
                        pos: at,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            assert_eq!(
                drawn.dragging, want,
                "a press at {at:?} dragged: {}",
                drawn.dragging
            );
        }
    }

    // A bar is painted from glyphs that fill their whole cell, and a cell is not
    // always as tall as the face that draws it: Consolas inks the shade behind a
    // progress bar a sixth of a row past the top of the line it stands in, and an
    // eighth block stands well below the baseline. Left on the baseline and
    // unclipped, a monitoring program paints the background of every bar across
    // the words above it, which is what a squeezed row does to a dashboard. So
    // the glyphs that fill a cell stay inside their own row, measured against the
    // cell rather than against the line they sit on.
    #[test]
    fn a_bar_is_painted_inside_the_row_it_is_on() {
        let emu = Arc::new(Mutex::new(Emulator::new(4, 20, 0)));
        let backend = Arc::new(Mutex::new(None));
        let pending: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let palette = Palette::default();
        let shade = '\u{2591}';
        let eighth = '\u{2581}';
        emu.lock().unwrap().feed(
            format!(
                "Hxlp|_\r\n{}\r\n{}\r\ngjpq",
                shade.to_string().repeat(20),
                eighth.to_string().repeat(20)
            )
            .as_bytes(),
        );
        let font = FontId::monospace(14.0);
        // A row with a point more than the face needs to set a line of this
        // size: the bar has room to stand on the floor of its row and still be
        // under the ceiling, whatever face happens to be installed.
        let grid = pinned_grid(&font, Vec2::new(8.0, 17.0));
        let style = Style {
            font: font.clone(),
            grid,
            palette: &palette,
            cursor_on: false,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
            report_input: false,
            copy_on_select: false,
            right_click_paste: false,
        };
        let mut st = State::default();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                ..Default::default()
            },
            |ui| {
                let _ = show(ui, &emu, &backend, &pending, &mut st, &style, None);
            },
        );
        // There is no renderer here to apply the font texture to.
        output.textures_delta.clear();

        let mut bars = 0;
        let mut words = 0;
        for clipped in &output.shapes {
            let egui::Shape::Text(painted) = &clipped.shape else {
                continue;
            };
            let text = painted.galley.text();
            if !text.chars().any(|ch| ch == shade || ch == eighth) {
                // A row of letters is measured to sit in the middle of its band
                // and is meant to be allowed past it: a terminal does not shave
                // the tops off capitals or the tails off descenders to make a
                // squeezed line fit, so only the glyphs that fill a cell are cut.
                if text.contains("gjpq") {
                    words += 1;
                    assert!(
                        clipped.clip_rect.height() > grid.cell.y,
                        "a row of letters was cut to its own band"
                    );
                }
                continue;
            }
            bars += 1;
            let ink = painted.galley.mesh_bounds;
            let row = clipped.clip_rect;
            let top = painted.pos.y + ink.min.y;
            let bottom = painted.pos.y + ink.max.y;
            assert!(
                top >= row.min.y - 0.01,
                "a bar inks {} points into the row above it",
                row.min.y - top
            );
            assert!(
                bottom <= row.max.y + 0.01,
                "a bar inks {} points into the row below it",
                bottom - row.max.y
            );
            // A bar that stops short of the floor leaves a slit of background
            // under it, which is as wrong as spilling over it.
            assert!(
                bottom >= row.max.y - 0.01,
                "a bar stands {} points above the floor of its row",
                row.max.y - bottom
            );
        }
        assert_eq!(bars, 2, "the two rows of blocks were not both painted");
        assert_eq!(words, 1, "the row of letters was not painted");
    }

    #[test]
    fn a_clipboard_read_is_polled_not_awaited() {
        let mut state = State::default();
        let (tx, rx) = std::sync::mpsc::channel();
        state.clipboard_rx = Some(rx);
        state.clipboard_deadline =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
        assert_eq!(state.poll_clipboard(), None);
        tx.send(Some("pasted".to_string())).unwrap();
        assert_eq!(state.poll_clipboard().as_deref(), Some("pasted"));
        assert!(state.clipboard_rx.is_none());
    }

    #[test]
    fn only_browsable_osc8_schemes_are_clickable() {
        assert!(allowed_link("https://example.com"));
        assert!(allowed_link("HTTP://example.com"));
        assert!(allowed_link("ftp://example.com/file"));
        assert!(!allowed_link("file:///etc/passwd"));
        assert!(!allowed_link("javascript:alert(1)"));
        assert!(!allowed_link("https://example.com/a b"));
        assert!(!allowed_link(""));
    }

    #[test]
    fn csi_16_uses_physical_pixels_not_points() {
        let cell = egui::vec2(8.0, 16.0);
        assert_eq!(cell_pixels(cell, 1.0), (8, 16));
        assert_eq!(cell_pixels(cell, 1.25), (10, 20));
        assert_eq!(cell_pixels(cell, 2.0), (16, 32));
        assert_eq!(cell_pixels(cell, 0.0), (8, 16));
    }

    /// A touchpad sends many small point deltas; they must not each become a
    /// whole font-size step.
    #[test]
    fn wheel_points_accumulate_into_whole_notches() {
        let mut accumulator = 0.0;
        let mut total = 0;
        for _ in 0..4 {
            total += wheel_notches(&mut accumulator, 10.0);
        }
        assert_eq!(total, 0, "four tenths of a notch must not zoom at all");
        total += wheel_notches(&mut accumulator, 10.0);
        assert_eq!(total, 1, "exactly one notch after fifty points");
        assert_eq!(wheel_notches(&mut accumulator, 120.0), 2);
        assert!((accumulator - 20.0).abs() < 0.01, "the remainder was lost");
    }

    #[test]
    fn copy_without_selection_marks_input_sent() {
        let ctx = Context::default();
        let mut st = State::default();
        st.want_focus = true;
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let backend = Arc::new(Mutex::new(None));
        let pending: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let palette = Palette::default();
        let font = FontId::monospace(16.0);
        let style = Style {
            grid: measured_grid(&font, 1.0),
            font,
            palette: &palette,
            cursor_on: true,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
            report_input: false,
            copy_on_select: false,
            right_click_paste: false,
        };
        let mut out = Output::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                events: vec![egui::Event::Copy],
                ..Default::default()
            },
            |ui| {
                out = show(ui, &emu, &backend, &pending, &mut st, &style, None).0;
            },
        );
        output.textures_delta.clear();
        assert!(
            out.input_sent,
            "Ctrl+C without a selection sends 0x03 and must arm echo priority"
        );
        assert_eq!(pending.lock().unwrap().as_slice(), &[0x03]);
    }

    #[test]
    fn mouse_reports_mark_input_sent_for_drag_and_release() {
        let ctx = Context::default();
        let mut st = State::default();
        let emu = Arc::new(Mutex::new(Emulator::new(24, 80, 0)));
        emu.lock().unwrap().feed(b"\x1b[?1002h");
        let backend = Arc::new(Mutex::new(None));
        let pending: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let palette = Palette::default();
        let font = FontId::monospace(14.0);
        let style = Style {
            grid: pinned_grid(&font, Vec2::new(8.0, 16.0)),
            font,
            palette: &palette,
            cursor_on: false,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
            report_input: false,
            copy_on_select: false,
            right_click_paste: false,
        };
        let mut frame = |events: Vec<egui::Event>| -> Output {
            let mut out = Output::default();
            let mut full = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    out = show(ui, &emu, &backend, &pending, &mut st, &style, None).0;
                },
            );
            full.textures_delta.clear();
            out
        };
        assert!(!frame(vec![]).input_sent);
        let start = Pos2::new(4.0, 8.0);
        let end = Pos2::new(12.0, 8.0);
        let press = egui::Event::PointerButton {
            pos: start,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(
            frame(vec![egui::Event::PointerMoved(start), press]).input_sent,
            "a mouse press report goes to the shell"
        );
        pending.lock().unwrap().clear();
        assert!(
            frame(vec![egui::Event::PointerMoved(end)]).input_sent,
            "dragging with mouse reporting on sends a drag report"
        );
        assert!(!pending.lock().unwrap().is_empty());
        pending.lock().unwrap().clear();
        let release = egui::Event::PointerButton {
            pos: end,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(
            frame(vec![release]).input_sent,
            "releasing a reported mouse button sends a release report"
        );
        assert!(!pending.lock().unwrap().is_empty());
    }

    #[test]
    fn an_empty_clipboard_paste_does_not_mark_input_sent() {
        let ctx = Context::default();
        let mut st = State::default();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Some(String::new())).unwrap();
        st.clipboard_rx = Some(rx);
        st.clipboard_deadline =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let backend = Arc::new(Mutex::new(None));
        let pending: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let palette = Palette::default();
        let font = FontId::monospace(16.0);
        let style = Style {
            grid: measured_grid(&font, 1.0),
            font,
            palette: &palette,
            cursor_on: true,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
            report_input: false,
            copy_on_select: false,
            right_click_paste: false,
        };
        let mut out = Output::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                ..Default::default()
            },
            |ui| {
                out = show(ui, &emu, &backend, &pending, &mut st, &style, None).0;
            },
        );
        output.textures_delta.clear();
        assert!(st.pasted, "an empty paste still marks the line as pasted");
        assert!(!out.input_sent, "an empty paste sends no bytes to the shell");
        assert!(pending.lock().unwrap().is_empty());
    }
}
