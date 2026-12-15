//! Terminal emulation: a thin, UI-agnostic layer on top of the `vt100` parser.
//!
//! Responsibilities:
//!
//! * feed remote bytes into the VT100 state machine and expose the cell grid;
//! * answer the queries `vt100` deliberately does not implement (DSR, DA, OSC 10/11);
//! * turn the DEC special graphics bytes a server prints into box-drawing
//!   characters (see [`line_drawing`]);
//! * remember the colours a server asks for through OSC 4/10/11/12;
//! * turn key / mouse events into the escape sequences a server expects;
//! * keep the window title, bell counter and scrollback offset.

use base64::Engine as _;
use vt100::{MouseProtocolEncoding, MouseProtocolMode, Screen};

use crate::config::Palette;
use crate::line_drawing::CharsetFilter;

// ---------------------------------------------------------------------------
// Callbacks
// ---------------------------------------------------------------------------

/// Captures the escape sequences that change terminal state rather than cells.
#[derive(Debug, Default, Clone)]
pub struct TermCallbacks {
    title: Option<String>,
    bell: bool,
    resize: Option<(u16, u16)>,
    clipboard: Option<String>,
    colors: Vec<ColorChange>,
    cwd: Option<String>,
}

impl vt100::Callbacks for TermCallbacks {
    fn audible_bell(&mut self, _: &mut Screen) {
        self.bell = true;
    }

    fn visual_bell(&mut self, _: &mut Screen) {
        self.bell = true;
    }

    fn resize(&mut self, _: &mut Screen, request: (u16, u16)) {
        self.resize = Some(request);
    }

    fn set_window_title(&mut self, _: &mut Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }

    fn set_window_icon_name(&mut self, _: &mut Screen, name: &[u8]) {
        self.title = Some(String::from_utf8_lossy(name).into_owned());
    }

    fn copy_to_clipboard(&mut self, _: &mut Screen, _ty: &[u8], data: &[u8]) {
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
            self.clipboard = Some(String::from_utf8_lossy(&bytes).into_owned());
        }
    }

    fn unhandled_osc(&mut self, _: &mut Screen, params: &[&[u8]]) {
        self.colors.extend(parse_color_osc(params));
        if let Some(path) = parse_cwd_osc(params) {
            self.cwd = Some(path);
        }
    }
}

// ---------------------------------------------------------------------------
// Server colours
// ---------------------------------------------------------------------------

/// A colour the server asked the terminal to start or stop using.
///
/// `None` means "back to the palette", which is what `OSC 104` and friends ask
/// for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorChange {
    /// `OSC 4 ; index ; spec` - one entry of the 16 colour ANSI palette.
    Ansi(u8, Option<[u8; 3]>),
    /// `OSC 10 ; spec` - the default foreground.
    Foreground(Option<[u8; 3]>),
    /// `OSC 11 ; spec` - the default background.
    Background(Option<[u8; 3]>),
    /// `OSC 12 ; spec` - the cursor.
    Cursor(Option<[u8; 3]>),
}

/// Colours the server has painted over the configured palette.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerColors {
    foreground: Option<[u8; 3]>,
    background: Option<[u8; 3]>,
    cursor: Option<[u8; 3]>,
    ansi: [Option<[u8; 3]>; 16],
}

impl ServerColors {
    fn apply(&mut self, changes: impl IntoIterator<Item = ColorChange>) {
        for change in changes {
            match change {
                ColorChange::Ansi(index, rgb) => {
                    if let Some(slot) = self.ansi.get_mut(index as usize) {
                        *slot = rgb;
                    }
                }
                ColorChange::Foreground(rgb) => self.foreground = rgb,
                ColorChange::Background(rgb) => self.background = rgb,
                ColorChange::Cursor(rgb) => self.cursor = rgb,
            }
        }
    }

    /// The palette to paint with: `base` with every override laid on top.
    fn resolve(&self, base: &Palette) -> Palette {
        let mut palette = base.clone();
        for (index, rgb) in self.ansi.iter().enumerate() {
            if let Some(rgb) = rgb {
                palette.ansi[index] = *rgb;
            }
        }
        if let Some(rgb) = self.foreground {
            palette.foreground = rgb;
        }
        if let Some(rgb) = self.background {
            palette.background = rgb;
        }
        if let Some(rgb) = self.cursor {
            palette.cursor = rgb;
        }
        palette
    }
}

/// The working directory a shell reported, as a plain filesystem path.
///
/// `OSC 7 ; file://[host]/path` is the form bash integrations send (iTerm2,
/// Konsole, WindTerm); `OSC 9 ; 9 ; path` is the ConEmu form. The host part is
/// dropped: the file browser always browses the server the tab is on.
fn parse_cwd_osc(params: &[&[u8]]) -> Option<String> {
    match params {
        [b"7", url] => {
            let url = String::from_utf8_lossy(url);
            let rest = url.strip_prefix("file://")?;
            // The path begins at the first `/` after the authority, which keeps
            // `file:///path` (empty host) working as well.
            let path = rest.split_once('/').map(|(_, path)| format!("/{path}"))?;
            Some(percent_decode(&path)?)
        }
        [b"9", b"9", path] => percent_decode(&String::from_utf8_lossy(path)),
        _ => None,
    }
}

/// Percent-decode a path, keeping it a valid UTF-8 string.
fn percent_decode(path: &str) -> Option<String> {
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    if decoded.contains('\0') || !decoded.starts_with('/') {
        return None;
    }
    Some(decoded.into_owned())
}

/// Turn an OSC sequence into the colour changes it asks for.
///
/// A `?` asks us what a colour currently is; the query scanner answers those,
/// so here it means "no change".
fn parse_color_osc(params: &[&[u8]]) -> Vec<ColorChange> {
    let Some(code) = params.first().copied().and_then(decimal) else {
        return Vec::new();
    };
    let values = &params[1..];
    let one = |set: fn(Option<[u8; 3]>) -> ColorChange| match values {
        [] => vec![set(None)],
        [spec] if *spec == b"?" => Vec::new(),
        [spec] => parse_color(spec)
            .map(|rgb| vec![set(Some(rgb))])
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let reset_all = || {
        (0..16)
            .map(|index| ColorChange::Ansi(index, None))
            .collect()
    };
    match code {
        4 if values.is_empty() => reset_all(),
        4 => values
            .chunks(2)
            .filter_map(|pair| {
                let (index, spec) = (pair.first().copied()?, pair.get(1).copied()?);
                if spec == b"?" {
                    return None;
                }
                Some(ColorChange::Ansi(byte(index)?, Some(parse_color(spec)?)))
            })
            .collect(),
        10 => one(ColorChange::Foreground),
        11 => one(ColorChange::Background),
        12 => one(ColorChange::Cursor),
        104 if values.is_empty() => reset_all(),
        104 => values
            .iter()
            .copied()
            .filter_map(|index| Some(ColorChange::Ansi(byte(index)?, None)))
            .collect(),
        110 => vec![ColorChange::Foreground(None)],
        111 => vec![ColorChange::Background(None)],
        112 => vec![ColorChange::Cursor(None)],
        _ => Vec::new(),
    }
}

/// An unsigned decimal OSC parameter.
fn decimal(param: &[u8]) -> Option<u32> {
    if param.is_empty() || !param.iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(param).ok()?.parse().ok()
}

/// A palette index, which has to fit in a byte to be worth applying.
fn byte(param: &[u8]) -> Option<u8> {
    u8::try_from(decimal(param)?).ok()
}

/// Read an X11 colour from an OSC parameter: `#rgb`, `#rrggbb`,
/// `#rrrrggggbbbb`, `rgb:rr/gg/bb` or `rgba:rr/gg/bb/aa`.
fn parse_color(spec: &[u8]) -> Option<[u8; 3]> {
    if let Some(hex) = spec.strip_prefix(b"#") {
        let width = match hex.len() {
            3 => 1,
            6 => 2,
            12 => 4,
            _ => return None,
        };
        let part = |i: usize| component(&hex[i * width..(i + 1) * width]);
        return Some([part(0)?, part(1)?, part(2)?]);
    }
    let body = spec
        .strip_prefix(b"rgb:")
        .or_else(|| spec.strip_prefix(b"rgba:"))?;
    let parts: Vec<&[u8]> = body.split(|c| *c == b'/').collect();
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }
    Some([
        component(parts[0])?,
        component(parts[1])?,
        component(parts[2])?,
    ])
}

/// One 8-bit colour component written with 1, 2 or 4 hex digits.
fn component(digits: &[u8]) -> Option<u8> {
    if digits.is_empty() || digits.len() == 3 || digits.len() > 4 {
        return None;
    }
    if !digits.iter().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
    Some(match digits.len() {
        1 => (value * 0x11) as u8,
        2 => value as u8,
        _ => (value >> 8) as u8,
    })
}

// ---------------------------------------------------------------------------
// Query responses
// ---------------------------------------------------------------------------

/// A device query found in the outgoing byte stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Query {
    /// `CSI 6 n` - cursor position report.
    CursorPosition,
    /// `CSI 5 n` - is the terminal ready?
    Status,
    /// `CSI c` / `CSI ? c` - primary device attributes.
    PrimaryDa,
    /// `CSI > c` - secondary device attributes.
    SecondaryDa,
    /// `CSI 16 t` - pixel size of a character cell.
    CellSize,
    /// `CSI 18 t` - text area extent.
    ScreenSize,
    /// `OSC 10 ; ?` - foreground colour.
    Foreground,
    /// `OSC 11 ; ?` - background colour.
    Background,
}

/// Incremental scanner that spots the query sequences `vt100` ignores.
#[derive(Debug, Default)]
pub struct QueryScanner {
    state: ScanState,
    buf: Vec<u8>,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum ScanState {
    #[default]
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

impl QueryScanner {
    /// Scan a chunk of server output, returning the queries it contains.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Query> {
        let mut out = Vec::new();
        for &b in bytes {
            match self.state {
                ScanState::Normal => {
                    if b == 0x1b {
                        self.state = ScanState::Esc;
                        self.buf.clear();
                    }
                }
                ScanState::Esc => match b {
                    b'[' => {
                        self.state = ScanState::Csi;
                        self.buf.clear();
                    }
                    b']' => {
                        self.state = ScanState::Osc;
                        self.buf.clear();
                    }
                    _ => self.state = ScanState::Normal,
                },
                ScanState::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        if let Some(q) = parse_csi(&self.buf, b) {
                            out.push(q);
                        }
                        self.state = ScanState::Normal;
                        self.buf.clear();
                    } else if self.buf.len() < 64 {
                        self.buf.push(b);
                    } else {
                        self.state = ScanState::Normal;
                        self.buf.clear();
                    }
                }
                ScanState::Osc => {
                    if b == 0x07 {
                        if let Some(q) = parse_osc(&self.buf) {
                            out.push(q);
                        }
                        self.state = ScanState::Normal;
                        self.buf.clear();
                    } else if b == 0x1b {
                        self.state = ScanState::OscEsc;
                    } else if self.buf.len() < 256 {
                        self.buf.push(b);
                    }
                }
                ScanState::OscEsc => {
                    if b == b'\\' {
                        if let Some(q) = parse_osc(&self.buf) {
                            out.push(q);
                        }
                        self.state = ScanState::Normal;
                        self.buf.clear();
                    } else {
                        self.state = ScanState::Osc;
                    }
                }
            }
        }
        out
    }

    pub fn reset(&mut self) {
        self.state = ScanState::Normal;
        self.buf.clear();
    }
}

fn parse_csi(params: &[u8], final_byte: u8) -> Option<Query> {
    let trimmed = trim_markers(params);
    match final_byte {
        b'n' if trimmed == b"6" => Some(Query::CursorPosition),
        b'n' if trimmed == b"5" => Some(Query::Status),
        b'c' if params.starts_with(b">") => Some(Query::SecondaryDa),
        b'c' => Some(Query::PrimaryDa),
        b't' if trimmed == b"16" => Some(Query::CellSize),
        b't' if trimmed == b"18" => Some(Query::ScreenSize),
        _ => None,
    }
}

fn parse_osc(body: &[u8]) -> Option<Query> {
    if let Some(rest) = body.strip_prefix(b"10;") {
        return rest.starts_with(b"?").then_some(Query::Foreground);
    }
    if let Some(rest) = body.strip_prefix(b"11;") {
        return rest.starts_with(b"?").then_some(Query::Background);
    }
    None
}

fn trim_markers(params: &[u8]) -> &[u8] {
    let markers = b"?<>=";
    let mut start = 0;
    while start < params.len() && markers.contains(&params[start]) {
        start += 1;
    }
    let mut end = params.len();
    while end > start && markers.contains(&params[end - 1]) {
        end -= 1;
    }
    &params[start..end]
}

/// Build the reply a server expects for `query`.
pub fn respond(
    query: Query,
    screen: &Screen,
    cell_px: (u16, u16),
    palette: &PaletteRgb,
) -> Vec<u8> {
    match query {
        Query::CursorPosition => {
            let (row, col) = screen.cursor_position();
            let (_, cols) = screen.size();
            let col = col.min(cols.saturating_sub(1));
            format!("\x1b[{};{}R", u32::from(row) + 1, u32::from(col) + 1).into_bytes()
        }
        Query::Status => b"\x1b[0n".to_vec(),
        // VT220 with sixel, underline, stretchy and rectangular selection.
        Query::PrimaryDa => b"\x1b[?62;1;2;6;9;15;22c".to_vec(),
        Query::SecondaryDa => b"\x1b[>1;10904000;0c".to_vec(),
        Query::CellSize => {
            let (w, h) = cell_px;
            format!("\x1b[6;{h};{w}t").into_bytes()
        }
        Query::ScreenSize => {
            let (rows, cols) = screen.size();
            format!("\x1b[8;{rows};{cols}t").into_bytes()
        }
        Query::Foreground => osc_color(10, palette.foreground),
        Query::Background => osc_color(11, palette.background),
    }
}

/// RGB triple advertised through OSC 10/11 replies.
#[derive(Debug, Clone, Copy)]
pub struct PaletteRgb {
    pub foreground: [u8; 3],
    pub background: [u8; 3],
}

/// The reply xterm gives a colour query: the code that was asked about and
/// each component repeated into 16 bits.
fn osc_color(code: u8, rgb: [u8; 3]) -> Vec<u8> {
    let [r, g, b] = rgb;
    format!("\x1b]{code};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x07").into_bytes()
}

// ---------------------------------------------------------------------------
// Emulator
// ---------------------------------------------------------------------------

/// A byte ceiling for one view's scrollback.
///
/// vt100 stores every cell (32 bytes) in every row, so a line count alone says
/// nothing about memory: 20k rows at 80 columns is ~51 MB, the same count at
/// 1000 columns would be ~640 MB. The byte budget is the real limit; the
/// configured line count is an upper bound that is reduced for wide windows.
pub const SCROLLBACK_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// The single minimum-size rule for the Emulator's grid.
///
/// Two columns are the smallest width that can hold one wide character. Two
/// rows are the UI's minimum usable height: `fit` and the session defaults
/// already use it, and a one-row pane cannot show a prompt plus a wrapped
/// line. The same rule is used when a grid is created, reset and resized so
/// those paths cannot disagree about what a legal size is.
fn minimum_size(rows: u16, cols: u16) -> (u16, u16) {
    (rows.max(2), cols.max(2))
}

/// Clamp a requested scrollback line count to [`SCROLLBACK_BUDGET_BYTES`].
pub fn effective_scrollback(requested: usize, cols: u16) -> usize {
    let cols = usize::from(cols.max(1));
    let per_row = cols.saturating_mul(std::mem::size_of::<vt100::Cell>());
    if per_row == 0 {
        return requested;
    }
    requested.min(SCROLLBACK_BUDGET_BYTES / per_row)
}

/// One terminal session's screen state.
pub struct Emulator {
    parser: vt100::Parser<TermCallbacks>,
    /// The configured line count before the byte budget is applied. Kept so a
    /// resize can recalculate the effective count for the new width.
    scrollback_requested: usize,
    scanner: QueryScanner,
    charsets: CharsetFilter,
    /// Bumped on every visible change so the UI can skip idle repaints.
    pub version: u64,
    /// Bumped only when server output is fed, never by a resize or a scroll.
    ///
    /// Used by follow-the-directory and export cursors. It counts bytes, not
    /// visible changes, so it is not what decides an unread tab.
    pub output_tick: u64,
    /// Bumped only when server output changes the visible text.
    ///
    /// The tab strip compares this with the value it last showed to tell a
    /// background tab with something new to read from one that merely received
    /// a title, cursor or other control sequence. The old check used
    /// `output_tick`, so a shell that updated its title or a prompt that
    /// redrew identical text marked the tab unread even though nothing on
    /// screen had changed.
    pub visible_tick: u64,
    /// Incremented on `^G`; the UI flashes the tab when it changes.
    pub bell: u64,
    pub title: String,
    /// Rows scrolled up from the bottom (0 = live view).
    pub scroll_offset: usize,
    /// Set when the server asked us to resize (xterm `CSI 8 ; r ; c t`).
    pub pending_resize: Option<(u16, u16)>,
    /// Actual rendered cell pixels, for `CSI 16 t`.
    cell_px: (u16, u16),
    /// Text the remote app copied via OSC 52.
    pub clipboard_request: Option<String>,
    /// The shell's working directory, last reported via `OSC 7` / `OSC 9 ; 9`.
    pub cwd: Option<String>,
    /// Bumped whenever `cwd` changes, so the UI can tell "no report yet" from
    /// "the directory has not changed" without holding a copy of the string.
    pub cwd_tick: u64,
    /// Whether this shell has sent a directory report at all.
    ///
    /// Separate from `cwd_tick`, which `reset_screen` also advances: a reconnected
    /// shell starts blank, and the old screen's report must not make the UI
    /// believe the new shell reports its directory. Reading `cwd_tick > 0` for
    /// this was what turned the `/proc` fallback off for good after a reconnect,
    /// so follow-the-terminal appeared to stop working.
    pub cwd_reported: bool,
    base: PaletteRgb,
    colors: ServerColors,
    /// When each row of the buffer was written, oldest first.
    ///
    /// A row's stamp is the time its first character arrived, so a line the
    /// shell drew in one go carries one time - which is what a reader of the
    /// log wants. Rows taller than the screen are numbered from the top of the
    /// scrollback, matching what [`Emulator::stamped_rows`] walks.
    stamps: std::collections::VecDeque<std::time::SystemTime>,
}

/// Progress through [`Emulator::export_chunk`].
///
/// The export cannot hold the emulator lock for the whole walk: the UI needs
/// the same lock to draw and to receive SSH output. A cursor lets a worker
/// take a few hundred rows at a time and give the lock back between chunks, so
/// a 200k-line export no longer freezes the window.
#[derive(Debug, Default)]
pub struct ExportCursor {
    rows: u16,
    cols: u16,
    offset: usize,
    index: usize,
    oldest_stamp_row: usize,
    live_row: u16,
    done: bool,
    initialized: bool,
    /// Output changes after this make the walk inconsistent.
    start_tick: u64,
}

impl Emulator {
    pub fn new(rows: u16, cols: u16, scrollback: usize) -> Self {
        let (rows, cols) = minimum_size(rows, cols);
        Self {
            parser: vt100::Parser::new_with_callbacks(
                rows,
                cols,
                effective_scrollback(scrollback, cols),
                TermCallbacks::default(),
            ),
            scrollback_requested: scrollback,
            scanner: QueryScanner::default(),
            charsets: CharsetFilter::default(),
            version: 0,
            output_tick: 0,
            visible_tick: 0,
            bell: 0,
            title: String::new(),
            scroll_offset: 0,
            pending_resize: None,
            cell_px: (8, 16),
            clipboard_request: None,
            cwd: None,
            cwd_tick: 0,
            cwd_reported: false,
            base: PaletteRgb {
                foreground: [0xd5, 0xd8, 0xdc],
                background: [0x14, 0x17, 0x1a],
            },
            colors: ServerColors::default(),
            stamps: std::collections::VecDeque::new(),
        }
    }

    pub fn screen(&self) -> &Screen {
        self.parser.screen()
    }

    pub fn size(&self) -> (u16, u16) {
        self.parser.screen().size()
    }

    /// How many times the alternate screen was entered or left.
    pub fn alternate_generation(&self) -> u64 {
        self.parser.screen().alternate_generation()
    }

    /// Feed server output. `responses` must be written back to the channel.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.feed_tracked(bytes, true)
    }

    /// Feed output without the per-chunk visible comparison.
    ///
    /// Callers that feed several chunks in one frame can take one
    /// [`Self::visible_text`] snapshot before the batch and pass it to
    /// [`Self::note_visible_if_changed`] afterwards. That is both cheaper and
    /// correct across control sequences split between network chunks.
    pub fn feed_untracked(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.feed_tracked(bytes, false)
    }

    /// Bump [`Self::visible_tick`] if the visible text differs from `before`.
    pub fn note_visible_if_changed(&mut self, before: &str) {
        if self.visible_text() != before {
            self.visible_tick = self.visible_tick.wrapping_add(1);
        }
    }

    fn feed_tracked(&mut self, bytes: &[u8], track_visible: bool) -> Vec<u8> {
        if bytes.is_empty() {
            return Vec::new();
        }
        // A server without a UTF-8 locale draws its boxes with ASCII letters;
        // turn them into box-drawing characters before the parser stores them.
        let bytes = self.charsets.translate(bytes);
        // Compare the screen even for a plain-looking chunk: a control
        // sequence can be split across network chunks, and the second chunk
        // may contain no control byte at all.
        let before = track_visible.then(|| self.parser.screen().contents());

        let queries = self.scanner.feed(&bytes);
        self.parser.process(&bytes);
        self.stamp_rows(&bytes);
        self.take_callbacks();
        // Server output arrived, so a tab sitting in the background has
        // something new to look at. Only this path bumps the count: a resize,
        // a scroll or a reset is not news from the shell.
        self.output_tick = self.output_tick.wrapping_add(1);
        if let Some(before) = before {
            if self.parser.screen().contents() != before {
                self.visible_tick = self.visible_tick.wrapping_add(1);
            }
        }
        if queries.is_empty() {
            self.version += 1;
            return Vec::new();
        }
        let cell = self.cell_px;
        let palette = self.effective_rgb();
        let mut out = Vec::new();
        for q in queries {
            out.extend_from_slice(&respond(q, self.screen(), cell, &palette));
        }
        self.version += 1;
        out
    }

    /// Give every row the buffer has moved onto a time.
    ///
    /// Called after each batch of output. The row the cursor is on and every
    /// row between the old position and the new one gets the current time, so
    /// a screenful printed at once reads as one moment and a prompt drawn a
    /// second later reads as another. The list is trimmed to the buffer's own
    /// depth, so it cannot outgrow the scrollback it describes.
    fn stamp_rows(&mut self, bytes: &[u8]) {
        let now = std::time::SystemTime::now();
        let (rows, _) = self.parser.screen().size();
        // Count the line feeds in this batch rather than watching the cursor.
        // Once the screen is full the cursor stays on the bottom row for every
        // new line, so a cursor-based test stops firing after the first
        // screenful and every later line would carry no time at all.
        let mut advances = bytes.iter().filter(|byte| **byte == b'\n').count();
        // A batch that wrote something without a newline still touched the
        // current row: a prompt, a progress bar, a title.
        if advances == 0 && !bytes.is_empty() {
            advances = 1;
        }
        if self.stamps.is_empty() && advances == 0 {
            return;
        }
        // The first row of the session has no time yet.
        if self.stamps.is_empty() {
            self.stamps.push_back(now);
            advances = advances.saturating_sub(1);
        }
        for _ in 0..advances {
            self.stamps.push_back(now);
        }
        // The stamps follow the buffer: keep no more than it holds.
        let depth = rows as usize + self.history_len();
        while self.stamps.len() > depth {
            self.stamps.pop_front();
        }
    }

    /// The time each row was written, oldest first.
    pub fn stamps(&self) -> &std::collections::VecDeque<std::time::SystemTime> {
        &self.stamps
    }

    /// Drop the stamps: a reset screen has no history to timestamp.
    fn clear_stamps(&mut self) {
        self.stamps.clear();
    }
    fn take_callbacks(&mut self) {
        let cb = self.parser.callbacks_mut();
        if let Some(title) = cb.title.take() {
            self.title = title;
        }
        if cb.bell {
            cb.bell = false;
            self.bell += 1;
        }
        if let Some(size) = cb.resize.take() {
            self.pending_resize = Some(size);
        }
        if let Some(text) = cb.clipboard.take() {
            self.clipboard_request = Some(text);
        }
        if let Some(path) = cb.cwd.take() {
            if self.cwd.as_deref() != Some(path.as_str()) {
                self.cwd = Some(path);
                self.cwd_tick += 1;
                self.cwd_reported = true;
            }
        }
        let colors = std::mem::take(&mut cb.colors);
        self.colors.apply(colors);
    }

    /// Rebuild the screen from the output a session daemon kept while no view
    /// was attached.
    ///
    /// The daemon replays raw bytes, so the screen, scrollback and terminal
    /// modes come back together. Replies to queries in the replay are dropped:
    /// the original shell already received its answer, and sending it again
    /// would inject input the user never typed.
    pub fn replay(&mut self, bytes: &[u8], truncated: bool) {
        let bell = self.bell;
        let clipboard = self.clipboard_request.take();
        let resize = self.pending_resize.take();
        let (rows, cols) = self.size();
        self.reset_screen(rows, cols, self.scrollback_requested);
        if truncated {
            // The oldest output is gone. A reset at least keeps the surviving
            // tail from being read as a continuation of a lost escape sequence.
            self.parser.process(b"\x1bc");
        }
        let _ = self.feed_untracked(bytes);
        self.bell = bell;
        self.clipboard_request = clipboard;
        self.pending_resize = resize;
    }

    /// Feed replayed output without repeating side effects: an old `OSC 52`
    /// must not overwrite today's clipboard, and an old bell must not flash.
    pub fn feed_replay(&mut self, bytes: &[u8]) {
        let bell = self.bell;
        let clipboard = self.clipboard_request.take();
        let resize = self.pending_resize.take();
        let _ = self.feed_untracked(bytes);
        self.bell = bell;
        self.clipboard_request = clipboard;
        self.pending_resize = resize;
    }

    /// Replace the screen with a blank one of the configured size.
    ///
    /// Reconnecting a tab keeps the view the user is looking at but starts the
    /// shell over, and a new shell's screen has to be empty: the old prompt and
    /// whatever ran before it belong to the session that just ended.
    pub fn reset_screen(&mut self, rows: u16, cols: u16, scrollback: usize) {
        let (rows, cols) = minimum_size(rows, cols);
        self.parser = vt100::Parser::new_with_callbacks(
            rows,
            cols,
            effective_scrollback(scrollback, cols),
            TermCallbacks::default(),
        );
        self.scrollback_requested = scrollback;
        self.scanner = QueryScanner::default();
        self.charsets = CharsetFilter::default();
        self.scroll_offset = 0;
        self.pending_resize = None;
        self.clipboard_request = None;
        self.cwd = None;
        self.cwd_tick += 1;
        // The new shell has not said anything yet: the `/proc` fallback has to
        // run again, or follow-the-terminal stays dead after a reconnect.
        self.cwd_reported = false;
        self.title.clear();
        self.bell = 0;
        self.colors = ServerColors::default();
        self.clear_stamps();
        self.version += 1;
    }

    /// Tell the emulator the size of a cell on screen, for `CSI 16 t`.
    pub fn set_cell_pixels(&mut self, width: u16, height: u16) {
        self.cell_px = (width.max(1), height.max(1));
    }

    /// The palette the app is configured with. Server overrides start over.
    pub fn set_palette_colors(&mut self, foreground: [u8; 3], background: [u8; 3]) {
        self.base = PaletteRgb {
            foreground,
            background,
        };
        self.colors = ServerColors::default();
    }

    /// The palette to paint with: the configured one, plus whatever the server
    /// asked for through OSC 4/10/11/12.
    pub fn effective_palette(&self, base: &Palette) -> Palette {
        self.colors.resolve(base)
    }

    /// The colours an OSC 10/11 query would be answered with, overrides
    /// included.
    fn effective_rgb(&self) -> PaletteRgb {
        PaletteRgb {
            foreground: self.colors.foreground.unwrap_or(self.base.foreground),
            background: self.colors.background.unwrap_or(self.base.background),
        }
    }
    /// Resize the grid; returns the new size actually applied.
    pub fn resize(&mut self, rows: u16, cols: u16) -> (u16, u16) {
        let (cur_rows, cur_cols) = self.parser.screen().size();
        let (rows, cols) = minimum_size(rows, cols);
        if (cur_rows, cur_cols) != (rows, cols) {
            self.parser.screen_mut().set_size(rows, cols);
            // The budget is fixed, but a new column count changes how many
            // rows fit inside it. Drop the excess before new, wider rows are
            // pushed into the scrollback.
            self.parser
                .screen_mut()
                .set_scrollback_len(effective_scrollback(self.scrollback_requested, cols));
            self.version += 1;
        }
        (rows, cols)
    }

    /// Scroll by `rows` (positive = into history). Returns the applied offset.
    pub fn scroll(&mut self, rows: isize) -> usize {
        let target = if rows >= 0 {
            self.scroll_offset.saturating_add(rows as usize)
        } else {
            self.scroll_offset
                .saturating_sub(rows.unsigned_abs() as usize)
        };
        self.parser.screen_mut().set_scrollback(target);
        let applied = self.parser.screen().scrollback();
        if applied != self.scroll_offset {
            self.scroll_offset = applied;
            self.version += 1;
        }
        self.scroll_offset
    }

    /// Jump back to the live prompt (call before sending input).
    pub fn scroll_to_bottom(&mut self) {
        if self.scroll_offset != 0 {
            self.parser.screen_mut().set_scrollback(0);
            self.scroll_offset = self.parser.screen().scrollback();
            self.version += 1;
        }
    }

    /// Find `needle` in the visible screen and scrollback, case-insensitively.
    ///
    /// Returns up to [`MAX_SEARCH_HITS`] matches as `(scrollback offset,
    /// (row, col), length)` where the offset is how far back the screen has to
    /// be scrolled for that row to be on it. Results are ordered newest first,
    /// which is how a search walks upwards from the prompt; when a common
    /// needle has more matches, the cap therefore keeps the ones nearest the
    /// prompt rather than the oldest history.
    pub fn search(&mut self, needle: &str) -> Vec<SearchHit> {
        if needle.is_empty() {
            return Vec::new();
        }
        let needle = needle.to_lowercase();
        let (rows, cols) = self.parser.screen().size();
        // `scrollback()` reports where the screen is scrolled to, not how much
        // history exists; setting it past the end clamps to the top, so the
        // depth is found by asking for more than could ever be there.
        let saved = self.scroll_offset;
        self.parser.screen_mut().set_scrollback(usize::MAX);
        let depth = self.parser.screen().scrollback();
        let mut hits = Vec::new();
        // Each scroll offset only brings *one* new line into view - the one at
        // the top - so walking the history by its top row reads the whole
        // buffer in `depth + rows` passes instead of `depth * rows`. That is
        // the difference between a search over a 50 000 line scrollback costing
        // 50 000 reads and costing 50 000 x 40 of them, and it is also why no
        // row can be counted twice: every physical line is visited once.
        let scan =
            |line: String, offset: usize, row: u16, absolute: usize, hits: &mut Vec<SearchHit>| {
                if line.is_empty() || hits.len() >= MAX_SEARCH_HITS {
                    return;
                }
                let lowered = line.to_lowercase();
                // Newest first inside a row too: the rightmost match is the
                // one nearest the caret. A row is at most `cols` cells, so
                // collecting its matches before pushing them is bounded.
                let mut found: Vec<usize> = lowered
                    .match_indices(&needle)
                    .map(|(col, _)| col)
                    .collect();
                for col in found.drain(..).rev() {
                    if hits.len() >= MAX_SEARCH_HITS {
                        break;
                    }
                    hits.push(SearchHit {
                        scrollback: offset,
                        absolute,
                        row,
                        col: col.min(cols.saturating_sub(1) as usize) as u16,
                        len: needle.chars().count().min(cols as usize) as u16,
                    });
                }
            };
        // Bounded: this runs on the UI thread whenever the find box's needle
        // changes, and a keystroke that walks 50 000 rows (the default
        // scrollback) costs visible time - the window looks frozen while a
        // search it will never show the end of runs. A screenful of hits is
        // already more than a person walks through; the newest ones are the
        // ones being looked for.
        let max = depth.min(SEARCH_DEPTH);
        // Newest first: the live screen from its bottom row upwards, then
        // scrollback from the nearest row backwards. Stopping at the cap then
        // keeps the matches nearest the prompt, not the oldest history.
        self.parser.screen_mut().set_scrollback(0);
        for row in (0..rows).rev() {
            if hits.len() >= MAX_SEARCH_HITS {
                break;
            }
            let line = self.row_text(row, cols);
            scan(line, 0, row, depth + usize::from(row), &mut hits);
        }
        for offset in 1..=max {
            if hits.len() >= MAX_SEARCH_HITS {
                break;
            }
            self.parser.screen_mut().set_scrollback(offset);
            let line = self.row_text(0, cols);
            scan(line, offset, 0, depth.saturating_sub(offset), &mut hits);
        }
        // Leave the screen where the user had it.
        self.parser.screen_mut().set_scrollback(saved);
        hits
    }

    /// The text of one row of the screen as currently scrolled.
    fn row_text(&self, row: u16, cols: u16) -> String {
        let mut line = String::new();
        for col in 0..cols {
            if let Some(cell) = self.parser.screen().cell(row, col) {
                line.push_str(cell.contents());
            }
        }
        line.trim_end().to_string()
    }

    /// How far up the buffer the screen can be scrolled, in rows. Zero on a
    /// screen that has not filled its scrollback yet.
    pub fn history_len(&mut self) -> usize {
        // `scrollback()` reports the current offset, so the depth is found by
        // asking to be scrolled further than any buffer could hold and reading
        // back where it clamped.
        let saved = self.scroll_offset;
        self.parser.screen_mut().set_scrollback(usize::MAX);
        let depth = self.parser.screen().scrollback();
        self.parser.screen_mut().set_scrollback(saved);
        depth
    }

    /// Scroll so the given search hit is on screen, and report the applied
    /// offset.
    pub fn scroll_to(&mut self, offset: usize) -> usize {
        self.parser.screen_mut().set_scrollback(offset);
        let applied = self.parser.screen().scrollback();
        if applied != self.scroll_offset {
            self.scroll_offset = applied;
            self.version += 1;
        }
        applied
    }

    /// Everything the buffer holds, scrollback included, oldest first.
    ///
    /// The screen only ever shows one page, so the rest is read by walking the
    /// scrollback from the far end back to the live screen. That is how the
    /// export command sees a whole session rather than the last forty lines.
    ///
    /// The walk is bounded by `history_len`, which asks the emulator where it
    /// clamps; an enormous buffer therefore costs time proportional to its
    /// size, once, when the user asks for it.
    pub fn all_text(&mut self) -> String {
        let depth = self.history_len();
        let (_, cols) = self.parser.screen().size();
        let saved = self.scroll_offset;
        let mut out = String::new();
        // `set_scrollback(n)` moves the *view* n rows up, so walking the offset
        // down from the deepest and taking the top row each time yields every
        // line exactly once. Reading a whole screen per offset would repeat the
        // rows that overlap.
        for offset in (1..=depth).rev() {
            self.parser.screen_mut().set_scrollback(offset);
            out.push_str(&self.row_text(0, cols));
            out.push('\n');
        }
        // The screen itself comes from offset 0: reading it at `saved` would
        // repeat the page the user was looking at and lose the newest lines.
        self.parser.screen_mut().set_scrollback(0);
        out.push_str(&self.visible_text());
        self.parser.screen_mut().set_scrollback(saved);
        out
    }

    /// Read the next slice of [`Emulator::all_text_stamped`].
    ///
    /// Returns `(text, done)`. The text must be appended in call order. The
    /// caller should drop the emulator lock between calls; `max_rows` around
    /// 256 keeps each lock hold to a few milliseconds.
    pub fn export_chunk(
        &mut self,
        cursor: &mut Option<ExportCursor>,
        max_rows: usize,
    ) -> (String, bool) {
        let cursor = cursor.get_or_insert_with(|| {
            let depth = self.history_len();
            let (rows, cols) = self.parser.screen().size();
            let oldest_stamp_row = self.stamps.len().saturating_sub(rows as usize + depth);
            ExportCursor {
                rows,
                cols,
                offset: depth,
                oldest_stamp_row,
                initialized: true,
                start_tick: self.output_tick,
                ..Default::default()
            }
        });
        debug_assert!(cursor.initialized);

        let saved = self.scroll_offset;
        let mut out = String::new();
        let mut produced = 0usize;
        while produced < max_rows {
            if cursor.offset > 0 {
                self.parser.screen_mut().set_scrollback(cursor.offset);
                let line = self.row_text(0, cursor.cols);
                out.push_str(&stamped_line(
                    &line,
                    self.stamps
                        .get(cursor.oldest_stamp_row + cursor.index)
                        .copied(),
                ));
                out.push('\n');
                cursor.offset -= 1;
                cursor.index += 1;
                produced += 1;
            } else if cursor.live_row < cursor.rows {
                self.parser.screen_mut().set_scrollback(0);
                let line = self.row_text(cursor.live_row, cursor.cols);
                out.push_str(&stamped_line(
                    &line,
                    self.stamps
                        .get(cursor.oldest_stamp_row + cursor.index)
                        .copied(),
                ));
                cursor.index += 1;
                cursor.live_row += 1;
                if cursor.live_row < cursor.rows {
                    out.push('\n');
                }
                produced += 1;
            } else {
                cursor.done = true;
                break;
            }
        }
        self.parser.screen_mut().set_scrollback(saved);
        (out, cursor.done)
    }

    /// Whether output or a resize changed the buffer since the cursor started.
    ///
    /// The worker releases the lock between chunks so the UI can draw; output
    /// arriving in that gap shifts scrollback offsets and stamp indices. The
    /// worker discards the partial file rather than writing a corrupt log.
    pub fn export_stale(&self, cursor: &ExportCursor) -> bool {
        self.output_tick != cursor.start_tick
            || self.parser.screen().size() != (cursor.rows, cursor.cols)
    }

    /// The same text, with the time each row was written in front of it.
    ///
    /// `[10:03:35] ` before every line, the shape a WindTerm log has. Rows with
    /// no recorded time are written without a stamp rather than given a guess.
    pub fn all_text_stamped(&mut self) -> String {
        let mut cursor = None;
        let mut out = String::new();
        loop {
            let (chunk, done) = self.export_chunk(&mut cursor, 4096);
            out.push_str(&chunk);
            if done {
                return out;
            }
        }
    }

    /// Plain text of the visible screen, used by "copy all to clipboard".
    pub fn visible_text(&self) -> String {
        let (rows, cols) = self.parser.screen().size();
        let mut out = String::new();
        for row in 0..rows {
            let mut line = String::new();
            for col in 0..cols {
                if let Some(cell) = self.parser.screen().cell(row, col) {
                    line.push_str(cell.contents());
                }
            }
            out.push_str(line.trim_end());
            if row + 1 < rows {
                out.push('\n');
            }
        }
        out
    }

    /// Text between two grid positions, for selection.
    pub fn text_between(&self, start: (u16, u16), end: (u16, u16)) -> String {
        let (srow, scol) = start;
        let (erow, ecol) = end;
        let (start_row, start_col) = if (srow, scol) <= (erow, ecol) {
            (srow, scol)
        } else {
            (erow, ecol)
        };
        let (end_row, end_col) = if (srow, scol) <= (erow, ecol) {
            (erow, ecol)
        } else {
            (srow, scol)
        };
        let cols = self.parser.screen().size().1;
        let mut out = String::new();
        for row in start_row..=end_row {
            let from = if row == start_row { start_col } else { 0 };
            let to = if row == end_row {
                end_col.saturating_add(1).min(cols)
            } else {
                cols
            };
            let mut line = String::new();
            for col in from..to {
                if let Some(cell) = self.parser.screen().cell(row, col) {
                    line.push_str(cell.contents());
                }
            }
            if row == end_row {
                out.push_str(line.trim_end());
            } else {
                out.push_str(line.trim_end());
                out.push('\n');
            }
        }
        out
    }

    /// The whole row `row` spans, for a triple click.
    ///
    /// The end is the last column that still has text on it, so copying a line
    /// does not drag a screenful of trailing blanks into the clipboard. A row
    /// that is entirely blank still selects the column that was clicked, which
    /// is what the pointer said it wanted.
    pub fn line_bounds(&self, row: u16, col: u16) -> ((u16, u16), (u16, u16)) {
        let cols = self.parser.screen().size().1;
        let mut end = col.min(cols.saturating_sub(1));
        for column in 0..cols {
            if self
                .parser
                .screen()
                .cell(row, column)
                .is_some_and(|cell| !cell.contents().trim().is_empty())
            {
                end = end.max(column);
            }
        }
        ((row, 0), (row, end))
    }

    /// The word the given cell sits in, for a double click.
    ///
    /// A "word" is what a shell would treat as one: everything that is not a
    /// blank or one of the characters that separates arguments. That keeps
    /// `cd /var/log` selectable as `/var/log` in one gesture, which is the
    /// common case in a terminal.
    pub fn word_bounds(&self, row: u16, col: u16) -> ((u16, u16), (u16, u16)) {
        let cols = self.parser.screen().size().1;
        let at = |column: u16| -> Option<char> {
            let screen = self.parser.screen();
            let cell = screen.cell(row, column)?;
            if cell.is_wide_continuation() {
                // The second half of a CJK glyph has no contents; use the base
                // cell so double-click selects the whole character.
                screen
                    .cell(row, column.saturating_sub(1))
                    .and_then(|base| base.contents().chars().next())
            } else {
                cell.contents().chars().next()
            }
        };
        let col = col.min(cols.saturating_sub(1));
        // A click on a blank selects the run of blanks, the way every editor
        // does, instead of jumping to a neighbour the user did not aim at.
        let class = at(col).map_or(1, word_class);
        let mut start = col;
        while start > 0 && at(start - 1).is_some_and(|ch| word_class(ch) == class) {
            start -= 1;
        }
        let mut end = col;
        while end + 1 < cols && at(end + 1).is_some_and(|ch| word_class(ch) == class) {
            end += 1;
        }
        ((row, start), (row, end))
    }

    /// The text the shell has echoed between `origin` and the caret.
    ///
    /// This is how the typed-line model is corrected when Enter is pressed: a
    /// Tab completion rewrites the line on the far side of the wire, so the
    /// widget's own buffer still says `kvi` while the shell has `kvirsh` on
    /// screen. `origin` is the cursor position captured when the line was
    /// empty, which is the end of the prompt.
    ///
    /// Returns `None` when the answer cannot be trusted: the origin is below
    /// the caret (the screen scrolled or was redrawn), or the rows it spans are
    /// not the same logical line.
    pub fn typed_since(&self, origin: (u16, u16)) -> Option<String> {
        let (row, col) = self.cursor();
        let (_, cols) = self.parser.screen().size();
        if origin.0 > row || origin.0 >= self.parser.screen().size().0 {
            return None;
        }
        let mut out = String::new();
        for current in origin.0..=row {
            let from = if current == origin.0 {
                origin.1.min(cols)
            } else {
                0
            };
            let to = if current == row { col.min(cols) } else { cols };
            for column in from..to {
                if let Some(cell) = self.parser.screen().cell(current, column) {
                    out.push_str(cell.contents());
                }
            }
        }
        Some(out.trim_end().to_string())
    }

    /// The text of the input line, prompt included, when the caret sits at the
    /// end of it and there is nothing under or to the right of the caret.
    ///
    /// This is what tells a shell prompt from a full-screen program that draws
    /// its own input box in the normal screen: qoder, claude code and friends
    /// never switch to the alternate screen, so the check in `suggestions` did
    /// not keep the history list out of their UI. A shell leaves the caret at
    /// the end of the typed line with the rest of the row blank; a TUI paints a
    /// box, a border or a status line on the rows below.
    pub fn prompt_line(&self) -> Option<String> {
        let screen = self.parser.screen();
        let (row, col) = self.cursor();
        let (rows, cols) = screen.size();
        if row >= rows || col > cols {
            return None;
        }
        // The caret has to be at the end of what it is on: nothing to its
        // right. A TUI puts its border, a hint or a closing glyph there.
        // Counted in cells, not bytes - a prompt with Chinese in it is several
        // bytes per column.
        for right in col..cols {
            let Some(cell) = screen.cell(row, right) else {
                continue;
            };
            if !cell.contents().trim().is_empty() {
                return None;
            }
        }
        let line = self.row_text(row, cols);
        // And it has to *look* like a shell prompt. The caret test alone passed
        // for a program whose own caret sat at the end of its border row, which
        // is the case this exists for. Every shell in common use puts one of
        // these characters on the prompt line; a TUI border, a ruler or a
        // status bar does not. Checked anywhere in the line rather than at its
        // end: by the time a suggestion matters the user has typed past the
        // prompt, so the line reads `$ ls`.
        // Near the start, not anywhere: `#` and `>` are common in output
        // (Markdown headings, quotations, shell comments) and a line of prose
        // must not be mistaken for a prompt. A real prompt is short - a user
        // name, a host, a path - so it fits in the leading part of the row.
        let head: String = line.chars().take(PROMPT_HEAD).collect();
        let looks_like_prompt = head
            .chars()
            .any(|ch| matches!(ch, '$' | '#' | '%' | '>' | '\u{276f}' | '\u{279c}'));
        if !looks_like_prompt {
            return None;
        }
        // Anything painted below the caret means this is not the last line of
        // a shell: a box around the input, a footer, a status line.
        for below in (row + 1)..rows {
            if !self.row_text(below, cols).trim().is_empty() {
                return None;
            }
        }
        Some(line)
    }

    pub fn cursor(&self) -> (u16, u16) {
        self.parser.screen().cursor_position()
    }

    pub fn state(&self) -> TermState {
        let s = self.parser.screen();
        TermState {
            application_cursor: s.application_cursor(),
            application_keypad: s.application_keypad(),
            bracketed_paste: s.bracketed_paste(),
            hide_cursor: s.hide_cursor(),
            mouse_mode: s.mouse_protocol_mode(),
            mouse_encoding: s.mouse_protocol_encoding(),
            alternate_screen: s.alternate_screen(),
        }
    }
}

/// One place the search found the needle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchHit {
    /// How far into the scrollback the row is; 0 is the live screen.
    pub scrollback: usize,
    /// Distance from the top of the retained buffer. It stays stable when new
    /// output scrolls old lines upward, unlike `scrollback`.
    pub absolute: usize,
    /// Where the match sits once the screen is scrolled to `scrollback`.
    ///
    /// A hit in the history is found by reading the top row at that offset, so
    /// it always lands on row 0; a hit on the live screen carries its real row.
    pub row: u16,
    pub col: u16,
    /// Width of the match in cells.
    pub len: u16,
}

/// How much of the caret's row may hold the prompt before it stops looking
/// like a prompt. A user@host:path prompt fits; a paragraph of output does not.
const PROMPT_HEAD: usize = 64;

/// The input-affecting modes of the remote application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermState {
    pub application_cursor: bool,
    pub application_keypad: bool,
    pub bracketed_paste: bool,
    pub hide_cursor: bool,
    pub mouse_mode: MouseProtocolMode,
    pub mouse_encoding: MouseProtocolEncoding,
    pub alternate_screen: bool,
}

/// How far back a find-box search looks, in rows.
///
/// `scrollback` can be set to 200 000; walking that on the UI thread for every
/// keystroke in the find box froze the window for seconds. The newest matches
/// are the ones a user is walking to, and a hit list longer than this is not
/// something anyone reads.
const SEARCH_DEPTH: usize = 2_000;

/// How many matches a search reports.
///
/// `SEARCH_DEPTH` bounds the rows walked, not the matches found: a row is one
/// line of text, and `match_indices` yields a hit for every occurrence in it,
/// so a screen full of `0` searched for `0` produced `rows x cols` hits - tens
/// of thousands of `SearchHit`s allocated on the UI thread per keystroke. The
/// rows are still walked newest-first, so capping the total keeps the end a
/// reader is actually looking at.
pub const MAX_SEARCH_HITS: usize = 2_000;

/// One line of an export, with a clock time in front of it when there is one.
fn stamped_line(line: &str, at: Option<std::time::SystemTime>) -> String {
    match at {
        Some(at) if !line.trim().is_empty() => {
            format!("[{}] {}", crate::util::clock_time(at), line)
        }
        // A blank row keeps its blank: a stamp on an empty line is noise.
        _ => line.to_string(),
    }
}

/// What kind of thing a character is, for double-click selection.
///
/// Whitespace and the characters a shell splits arguments on each form a run
/// of their own; everything else - slashes, dots, dashes, quotes - is one
/// "word", so `/var/log/syslog` and `--dry-run` select whole. A double click
/// selects the run of whichever class it landed on.
fn word_class(ch: char) -> u8 {
    if ch.is_whitespace() {
        1
    } else if matches!(
        ch,
        '|' | '&' | ';' | '(' | ')' | '<' | '>' | '"' | '\'' | '`'
    ) {
        2
    } else {
        0
    }
}

impl Default for TermState {
    fn default() -> Self {
        Self {
            application_cursor: false,
            application_keypad: false,
            bracketed_paste: false,
            hide_cursor: false,
            mouse_mode: MouseProtocolMode::None,
            mouse_encoding: MouseProtocolEncoding::Sgr,
            alternate_screen: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Input encoding
// ---------------------------------------------------------------------------

/// UI independent key code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCode {
    Char(char),
    Enter,
    Tab,
    BackTab,
    Backspace,
    Escape,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    F(u8),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// Turns a key press into the bytes a PTY expects.
#[derive(Debug, Clone, Copy, Default)]
pub struct InputEncoder(pub TermState);

impl InputEncoder {
    pub fn encode(&self, code: KeyCode, mods: Mods) -> Option<Vec<u8>> {
        let app = self.0.application_cursor;
        let modifier = modifier_number(mods);
        let modified = modifier > 1;

        let csi = |final_byte: u8| format!("\x1b[1;{modifier}{}", final_byte as char).into_bytes();
        let tilde = |code: u8| format!("\x1b[{code};{modifier}~").into_bytes();

        match code {
            KeyCode::Char(c) => {
                let mut out = Vec::with_capacity(6);
                if mods.ctrl {
                    if let Some(ctrl) = ctrl_byte(c) {
                        out.push(ctrl);
                    } else {
                        return None;
                    }
                } else {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                if mods.alt {
                    out.insert(0, 0x1b);
                }
                Some(out)
            }
            KeyCode::Enter => {
                let mut out = b"\r".to_vec();
                if mods.alt {
                    out.insert(0, 0x1b);
                }
                Some(out)
            }
            KeyCode::Tab => {
                let mut out = b"\t".to_vec();
                if mods.alt {
                    out.insert(0, 0x1b);
                }
                Some(out)
            }
            KeyCode::BackTab => Some(if modified {
                format!("\x1b[1;{modifier}Z").into_bytes()
            } else {
                b"\x1b[Z".to_vec()
            }),
            KeyCode::Backspace => {
                let mut out = if mods.ctrl { vec![0x08] } else { vec![0x7f] };
                if mods.alt {
                    out.insert(0, 0x1b);
                }
                Some(out)
            }
            KeyCode::Escape => Some(vec![0x1b]),
            KeyCode::Insert => Some(if modified {
                tilde(2)
            } else {
                b"\x1b[2~".to_vec()
            }),
            KeyCode::Delete => Some(if modified {
                tilde(3)
            } else {
                b"\x1b[3~".to_vec()
            }),
            KeyCode::Home => Some(if modified {
                csi(b'H')
            } else if app {
                b"\x1bOH".to_vec()
            } else {
                b"\x1b[H".to_vec()
            }),
            KeyCode::End => Some(if modified {
                csi(b'F')
            } else if app {
                b"\x1bOF".to_vec()
            } else {
                b"\x1b[F".to_vec()
            }),
            KeyCode::PageUp => Some(if modified {
                tilde(5)
            } else {
                b"\x1b[5~".to_vec()
            }),
            KeyCode::PageDown => Some(if modified {
                tilde(6)
            } else {
                b"\x1b[6~".to_vec()
            }),
            KeyCode::Up => Some(if modified {
                csi(b'A')
            } else if app {
                b"\x1bOA".to_vec()
            } else {
                b"\x1b[A".to_vec()
            }),
            KeyCode::Down => Some(if modified {
                csi(b'B')
            } else if app {
                b"\x1bOB".to_vec()
            } else {
                b"\x1b[B".to_vec()
            }),
            KeyCode::Right => Some(if modified {
                csi(b'C')
            } else if app {
                b"\x1bOC".to_vec()
            } else {
                b"\x1b[C".to_vec()
            }),
            KeyCode::Left => Some(if modified {
                csi(b'D')
            } else if app {
                b"\x1bOD".to_vec()
            } else {
                b"\x1b[D".to_vec()
            }),
            KeyCode::F(n) => {
                if modified {
                    modified_function_key(n, modifier)
                } else {
                    let seq = function_key(n);
                    (!seq.is_empty()).then(|| seq.to_vec())
                }
            }
        }
    }

    /// Wrap pasted text in bracketed-paste markers when the app asked for them.
    pub fn paste(&self, text: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len() + 16);
        if self.0.bracketed_paste {
            out.extend_from_slice(b"\x1b[200~");
        }
        // Terminals receive CR, not LF, for pasted newlines. A trailing newline
        // is dropped so pasting a command does not run it immediately.
        let body = text.trim_end_matches(['\r', '\n']);
        for (i, line) in body.split('\n').enumerate() {
            if i > 0 {
                out.push(b'\r');
            }
            // A control byte in a paste is a keystroke, not data. With bracketed
            // paste on, an `ESC[201~` in the clipboard ends the paste early and
            // everything after it is read as typed input, so text copied from a
            // web page or an SSH banner could run a command. `^C` interrupts the
            // foreground program just as readily. Tab is the one control byte a
            // paste legitimately carries.
            out.extend(
                line.bytes()
                    .filter(|b| *b == b'\t' || (*b >= 0x20 && *b != 0x7f)),
            );
        }
        if self.0.bracketed_paste {
            out.extend_from_slice(b"\x1b[201~");
        }
        out
    }
}

fn modifier_number(mods: Mods) -> u8 {
    1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.ctrl)
}

fn modified_function_key(n: u8, modifier: u8) -> Option<Vec<u8>> {
    let base = function_key(n);
    if base.is_empty() {
        return None;
    }
    if n <= 4 {
        // F1-F4 use SS3 without modifiers and CSI 1;mod<final> with them.
        let final_byte = *base.last()?;
        return Some(format!("\x1b[1;{modifier}{}", final_byte as char).into_bytes());
    }
    // F5-F12 (and the extended keys) use CSI code;mod~.
    let text = String::from_utf8_lossy(base);
    let code = text.strip_prefix("\x1b[")?.strip_suffix('~')?;
    Some(format!("\x1b[{code};{modifier}~").into_bytes())
}

fn function_key(n: u8) -> &'static [u8] {
    match n {
        1 => b"\x1bOP",
        2 => b"\x1bOQ",
        3 => b"\x1bOR",
        4 => b"\x1bOS",
        5 => b"\x1b[15~",
        6 => b"\x1b[17~",
        7 => b"\x1b[18~",
        8 => b"\x1b[19~",
        9 => b"\x1b[20~",
        10 => b"\x1b[21~",
        11 => b"\x1b[23~",
        12 => b"\x1b[24~",
        13 => b"\x1b[25~",
        14 => b"\x1b[26~",
        15 => b"\x1b[28~",
        16 => b"\x1b[29~",
        17 => b"\x1b[31~",
        18 => b"\x1b[32~",
        19 => b"\x1b[33~",
        20 => b"\x1b[34~",
        _ => b"",
    }
}

/// `^A` .. `^Z` and the control characters produced by punctuation.
fn ctrl_byte(c: char) -> Option<u8> {
    let upper = c.to_ascii_uppercase();
    if ('A'..='Z').contains(&upper) {
        Some(upper as u8 - b'@')
    } else {
        match c {
            ' ' | '@' => Some(0),
            '[' | '\\' => Some(0x1b),
            ']' => Some(0x1d),
            '^' | '_' => Some(0x1e),
            '?' | '/' => Some(0x7f),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Mouse encoding
// ---------------------------------------------------------------------------

/// Mouse button numbers as used by the X10/SGR protocol.
pub const MOUSE_LEFT: u16 = 0;
pub const MOUSE_MIDDLE: u16 = 1;
pub const MOUSE_RIGHT: u16 = 2;
pub const MOUSE_RELEASE: u16 = 3;
pub const MOUSE_WHEEL_UP: u16 = 64;
pub const MOUSE_WHEEL_DOWN: u16 = 65;

/// Which kind of mouse report to emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseReport {
    Press { button: u16 },
    Release,
    Drag { button: u16 },
    Motion,
}

/// Encode a mouse event, or `None` when the app is not listening.
pub fn encode_mouse(
    state: TermState,
    report: MouseReport,
    row: u16,
    col: u16,
    mods: Mods,
) -> Option<Vec<u8>> {
    use MouseProtocolMode as M;
    let (button_base, is_motion) = match report {
        MouseReport::Press { button } => (button, false),
        MouseReport::Release => (MOUSE_RELEASE, false),
        MouseReport::Drag { button } => (button, true),
        MouseReport::Motion => (3, true),
    };

    let enabled = match state.mouse_mode {
        M::None => return None,
        M::Press => matches!(report, MouseReport::Press { .. }),
        M::PressRelease => !is_motion,
        M::ButtonMotion | M::AnyMotion => true,
    };
    if !enabled {
        return None;
    }

    let mut button = button_base;
    if is_motion {
        button |= 32;
    }
    if mods.shift {
        button |= 4;
    }
    if mods.alt {
        button |= 8;
    }
    if mods.ctrl {
        button |= 16;
    }

    let (rows, cols) = (row.saturating_add(1), col.saturating_add(1));
    let legacy_button = button
        .checked_add(32)
        .and_then(|value| u8::try_from(value).ok());
    let mut out = Vec::with_capacity(24);
    match state.mouse_encoding {
        MouseProtocolEncoding::Sgr => {
            let suffix = match report {
                MouseReport::Release => 'm',
                _ => 'M',
            };
            out.extend_from_slice(format!("\x1b[<{button};{cols};{rows}{suffix}").as_bytes());
        }
        MouseProtocolEncoding::Utf8 => {
            let Some(button) = legacy_button else {
                return None;
            };
            out.extend_from_slice(b"\x1b[M");
            out.push(button);
            push_utf8_coord(&mut out, cols);
            push_utf8_coord(&mut out, rows);
        }
        MouseProtocolEncoding::Default => {
            // The legacy byte encoding cannot express coordinates or button
            // fields above 223.
            if cols > 223 || rows > 223 {
                return None;
            }
            let Some(button) = legacy_button else {
                return None;
            };
            out.extend_from_slice(b"\x1b[M");
            out.push(button);
            out.push(32 + cols as u8);
            out.push(32 + rows as u8);
        }
    }
    Some(out)
}

fn push_utf8_coord(out: &mut Vec<u8>, value: u16) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(
        char::from_u32(32 + u32::from(value))
            .unwrap_or(' ')
            .encode_utf8(&mut buf)
            .as_bytes(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A search over a huge scrollback stops at the cap.
    ///
    /// `search` runs on the UI thread whenever the find box's needle changes.
    /// Before the cap it walked the whole scrollback - 50 000 rows by default,
    /// 200 000 at the maximum - which is a multi-second freeze per keystroke on
    /// the machine this ships to.
    #[test]
    fn a_search_does_not_walk_the_whole_scrollback() {
        let mut emu = Emulator::new(4, 20, 5_000);
        // Fill far past the search cap.
        let mut lines = String::new();
        for index in 0..5_000 {
            lines.push_str(&format!("needle {index}\r\n"));
        }
        emu.feed(lines.as_bytes());
        let hits = emu.search("needle");
        assert!(
            hits.len() <= SEARCH_DEPTH + 4,
            "the search returned {} hits from a cap of {SEARCH_DEPTH}",
            hits.len()
        );
        // The newest matches still come first, which is what a search is for.
        assert!(!hits.is_empty(), "the newest matches must still be found");
    }

    /// A row can hold many matches, and the row cap does not bound them.
    ///
    /// `SEARCH_DEPTH` limits how many rows are walked; `match_indices` yields a
    /// hit for every occurrence inside each one. A screen of `0`s searched for
    /// `0` therefore returned `rows x cols` hits - tens of thousands of
    /// `SearchHit`s allocated on the UI thread for a single keystroke.
    #[test]
    fn a_row_full_of_matches_does_not_multiply_the_hit_list() {
        // 40 rows x 100 columns of the searched character, far past the cap.
        let mut emu = Emulator::new(40, 100, 5_000);
        let line = "0".repeat(100);
        for _ in 0..200 {
            emu.feed(format!("{line}\r\n").as_bytes());
        }
        let hits = emu.search("0");
        assert!(
            hits.len() <= MAX_SEARCH_HITS,
            "the search returned {} hits from a cap of {MAX_SEARCH_HITS}",
            hits.len()
        );
        assert!(!hits.is_empty(), "the newest matches must still be found");
        assert_eq!(
            hits[0].scrollback, 0,
            "the cap kept old scrollback instead of the current screen"
        );
    }

    /// The cap must not cost the newest matches, which is what a search is for.
    #[test]
    fn a_capped_search_still_reports_the_newest_match() {
        let mut emu = Emulator::new(4, 20, 5_000);
        let mut lines = String::new();
        for index in 0..5_000 {
            lines.push_str(&format!("needle {index}\r\n"));
        }
        lines.push_str("needle NEWEST\r\n");
        emu.feed(lines.as_bytes());
        let hits = emu.search("needle");
        assert!(hits.len() <= MAX_SEARCH_HITS, "the cap was not applied");
        // The first hit must be on the live screen, not in the old history the
        // cap walked first before this was fixed.
        assert_eq!(
            hits[0].scrollback, 0,
            "the capped search returned old history instead of the newest screen"
        );
        assert_eq!(
            hits[0].absolute,
            hits.iter().map(|h| h.absolute).max().unwrap()
        );
    }

    /// The export walks the scrollback and then the screen, so a session that
    /// has scrolled still exports from its very first line.
    #[test]
    fn the_whole_buffer_includes_what_has_scrolled_away() {
        let mut emu = Emulator::new(4, 20, 100);
        for index in 0..12 {
            emu.feed(format!("line{index}\r\n").as_bytes());
        }
        let text = emu.all_text();
        assert!(text.contains("line0"), "the first line was lost: {text:?}");
        assert!(text.contains("line11"), "the last line is missing");
        // And the view is left where it was.
        assert_eq!(emu.scroll_offset, 0);
    }

    /// Exporting while the view is scrolled back must still write the whole
    /// buffer, in order, once. Reading the screen at the scrolled-to offset
    /// repeated the page the user was looking at and dropped the newest rows.
    #[test]
    fn exporting_from_a_scrolled_back_view_keeps_every_line_once() {
        let mut emu = Emulator::new(4, 20, 100);
        for index in 0..12 {
            emu.feed(format!("line{index}\r\n").as_bytes());
        }
        emu.scroll_to(6);
        assert_eq!(emu.scroll_offset, 6, "the view is scrolled back");

        for text in [emu.all_text(), emu.all_text_stamped()] {
            // Whole lines, not substrings: `line1` also occurs inside
            // `line10` and `line11`.
            let lines: Vec<String> = text
                .lines()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect();
            let written: Vec<String> = (0..12).map(|index| format!("line{index}")).collect();
            let stamps = lines
                .iter()
                .map(|line| {
                    line.rsplit_once("] ")
                        .map_or(line.as_str(), |(_, rest)| rest)
                })
                .collect::<Vec<_>>();
            assert_eq!(
                stamps,
                written.iter().map(String::as_str).collect::<Vec<_>>(),
                "the export is missing, repeated or out of order:\n{text}"
            );
        }
        assert_eq!(emu.scroll_offset, 6, "the export moved the view");
        assert_eq!(
            emu.parser.screen().scrollback(),
            6,
            "the export left the parser somewhere else"
        );
    }

    /// The stamped export puts a clock in front of every line that has text,
    /// and leaves blank rows alone.
    #[test]
    fn a_stamped_export_carries_a_time_on_every_line_of_text() {
        let mut emu = Emulator::new(4, 20, 100);
        emu.feed(b"alpha\r\nbeta\r\n\r\ngamma\r\n");
        let text = emu.all_text_stamped();
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        assert!(lines.len() >= 3, "expected the three lines: {text:?}");
        for line in &lines {
            assert!(
                line.starts_with('[') && line.contains("] "),
                "a line came out without a stamp: {line:?}"
            );
            // `[HH:MM:SS] text`
            assert_eq!(line.chars().nth(9), Some(']'), "{line:?}");
            assert_eq!(line.chars().nth(10), Some(' '), "{line:?}");
        }
        assert!(text.contains("alpha") && text.contains("gamma"));
        // The clock is not written into the plain export.
        assert!(!emu.all_text().contains('['));
    }

    /// The chunked export (used by the worker) must produce exactly the same
    /// text as the one-shot method, even when a chunk boundary falls between
    /// the scrollback and the live screen.
    #[test]
    fn a_chunked_export_matches_the_single_pass_export() {
        let mut emu = Emulator::new(4, 20, 100);
        for index in 0..12 {
            emu.feed(format!("line{index}\r\n").as_bytes());
        }
        let expected = emu.all_text_stamped();
        let mut cursor = None;
        let mut actual = String::new();
        loop {
            let (chunk, done) = emu.export_chunk(&mut cursor, 3);
            actual.push_str(&chunk);
            if done {
                break;
            }
        }
        assert_eq!(actual, expected, "the chunked export changed the text");
    }

    /// Output arriving between chunks invalidates the walk; the worker must
    /// discard the partial log instead of writing shifted rows.
    #[test]
    fn output_during_a_chunked_export_is_detected() {
        let mut emu = Emulator::new(4, 20, 100);
        for index in 0..12 {
            emu.feed(format!("line{index}\r\n").as_bytes());
        }
        let mut cursor = None;
        let _ = emu.export_chunk(&mut cursor, 3);
        emu.feed(b"new output\r\n");
        assert!(emu.export_stale(cursor.as_ref().unwrap()));
    }

    /// Search has to find text on the live screen and in the history behind
    /// it, and leave the screen where the user left it.
    #[test]
    fn search_finds_matches_on_screen_and_in_the_scrollback() {
        let mut emu = Emulator::new(4, 20, 100);
        emu.feed(b"first target\r\nsecond line\r\nthird target\r\n");
        let hits = emu.search("target");
        assert_eq!(hits.len(), 2, "two matches: {hits:?}");
        // Newest first: the third line is nearer the prompt.
        assert!(hits[0].scrollback <= hits[1].scrollback);
        // Case does not matter.
        assert_eq!(emu.search("TARGET").len(), 2);
        // The screen is where it was: search must not scroll the terminal.
        assert_eq!(emu.scroll_offset, 0);
        assert_eq!(
            emu.parser.screen().scrollback(),
            0,
            "search left the screen scrolled"
        );
        // An empty needle matches nothing rather than everything.
        assert!(emu.search("").is_empty());

        // Text that has scrolled out of the 4-row screen is still found, and
        // the hit knows how far back it sits.
        for line in 0..12 {
            emu.feed(format!("filler {line}\r\n").as_bytes());
        }
        emu.feed(b"deep target\r\n");
        for line in 0..12 {
            emu.feed(format!("after {line}\r\n").as_bytes());
        }
        let hits = emu.search("deep target");
        assert_eq!(hits.len(), 1, "the old line must still be found: {hits:?}");
        assert!(hits[0].scrollback > 0, "it is history, not the screen");
        // And scrolling to it puts it back on screen.
        emu.scroll_to(hits[0].scrollback);
        assert!(
            emu.visible_text().contains("deep target"),
            "scrolling to a hit did not bring it on screen"
        );
    }

    /// The history list must stay out of a full-screen program's input box.
    ///
    /// qoder, claude code and similar tools never switch to the alternate
    /// screen, so `alternate_screen` cannot keep the list away from them. What
    /// they do have is a box drawn around the caret: something below the caret
    /// row, or to its right, which a shell prompt never leaves behind.
    #[test]
    fn only_a_plain_shell_prompt_counts_as_a_prompt_line() {
        // A shell: prompt on the last used row, caret at the end, rest blank.
        let mut emu = Emulator::new(6, 40, 1_000);
        emu.feed(b"\x1b[2J\x1b[H$ ls");
        assert!(
            emu.prompt_line().is_some(),
            "a plain prompt was not recognised: the list never shows for a shell"
        );

        // A TUI in the normal screen: a border drawn below the caret row.
        let mut tui = Emulator::new(6, 40, 1_000);
        tui.feed(b"\x1b[2J\x1b[H\x1b[2;1H> \x1b[4;1H+----------------------+");
        {
            let screen = tui.parser.screen();
            let (r, c) = screen.cursor_position();
            eprintln!("cursor={r},{c} size={:?}", screen.size());
            for row in 0..6 {
                let mut line = String::new();
                for col in 0..40 {
                    if let Some(cell) = screen.cell(row, col) {
                        line.push_str(cell.contents());
                    }
                }
                eprintln!("row{row}={:?}", line.trim_end());
            }
        }
        assert!(
            tui.prompt_line().is_none(),
            "a box below the caret still counted as a prompt"
        );

        // And a box to the right of the caret: a hint or a closing border.
        let mut right = Emulator::new(6, 40, 1_000);
        right.feed(b"\x1b[2J\x1b[H\x1b[2;1H> |");
        right.feed(b"\x1b[2;3H");
        assert!(
            right.prompt_line().is_none(),
            "text right of the caret still counted as a prompt"
        );
    }

    #[test]
    fn feeds_and_reports_cursor_position() {
        let mut emu = Emulator::new(24, 80, 0);
        let reply = emu.feed(b"hello\x1b[6n");
        assert!(reply.starts_with(b"\x1b["), "got {reply:?}");
        assert!(reply.ends_with(b"R"));
        assert!(emu.visible_text().contains("hello"));
    }

    #[test]
    fn answers_da_and_status() {
        let mut emu = Emulator::new(24, 80, 0);
        let reply = emu.feed(b"\x1b[c\x1b[5n\x1b[>c");
        assert!(reply.contains(&b'c'));
        assert!(reply.windows(4).any(|w| w == b"\x1b[0n"));
    }

    #[test]
    fn alternate_screen_generation_counts_enter_and_leave_in_one_feed() {
        let mut emu = Emulator::new(24, 80, 0);
        let before = emu.alternate_generation();
        emu.feed(b"\x1b[?1049h\x1b[?1049l");
        assert!(!emu.screen().alternate_screen());
        assert_eq!(
            emu.alternate_generation(),
            before + 2,
            "a quick enter/leave was invisible to the UI"
        );
    }

    #[test]
    fn osc8_rejects_a_target_at_the_parameter_limit() {
        let mut emu = Emulator::new(24, 80, 0);
        // 12 semicolon fields beyond `8;params` are still inside vte's
        // 16-slot array and must survive byte-for-byte.
        let valid = format!("https://example.com/{}", vec!["a"; 12].join(";"));
        emu.feed(format!("\x1b]8;;{valid}\x1b\\x").as_bytes());
        assert_eq!(emu.screen().hyperlink_at(0, 0), Some(valid.as_str()));

        let mut emu = Emulator::new(24, 80, 0);
        let overflow = format!("https://example.com/{}", vec!["a"; 14].join(";"));
        emu.feed(format!("\x1b]8;;{overflow}\x1b\\x").as_bytes());
        assert_eq!(
            emu.screen().hyperlink_at(0, 0),
            None,
            "a target truncated by vte's parameter array was clickable"
        );
    }

    #[test]
    fn osc8_wide_characters_link_both_halves_and_a_repaint_clears_the_second() {
        let mut emu = Emulator::new(24, 80, 0);
        emu.feed(b"\x1b]8;;https://example.com\x1b\\\xe4\xb8\xad\x1b]8;;\x1b\\");
        assert_eq!(emu.screen().hyperlink_at(0, 0), Some("https://example.com"));
        assert_eq!(
            emu.screen().hyperlink_at(0, 1),
            Some("https://example.com"),
            "the continuation cell was not linked"
        );

        let mut emu = Emulator::new(24, 80, 0);
        emu.feed(b"\x1b]8;;https://example.com\x1b\\\xe4\xb8\xad\x1b]8;;\x1b\\");
        emu.feed(b"\r\x1b]8;;https://example.com/x\x1b\\x\x1b]8;;\x1b\\");
        assert_eq!(
            emu.screen().hyperlink_at(0, 0),
            Some("https://example.com/x")
        );
        assert_eq!(
            emu.screen().hyperlink_at(0, 1),
            None,
            "the leftover half of the wide character kept a link"
        );
    }

    #[test]
    fn osc8_target_table_has_a_total_byte_budget() {
        let mut emu = Emulator::new(24, 80, 0);
        let long = "a".repeat(4000);
        for index in 0..67 {
            let uri = format!("https://example.com/{index}/{long}");
            emu.feed(format!("\x1b]8;;{uri}\x1b\\x").as_bytes());
        }
        emu.feed(b"\x1b]8;;\x1b\\");
        assert!(
            emu.screen().hyperlink_at(0, 63).is_some(),
            "the table filled too early"
        );
        assert_eq!(
            emu.screen().hyperlink_at(0, 65),
            None,
            "an over-budget target was still clickable"
        );
    }

    #[test]
    fn osc8_hyperlinks_follow_the_text_and_end_with_an_empty_uri() {
        let mut emu = Emulator::new(24, 80, 0);
        emu.feed(b"\x1b]8;;https://example.com/a;b\x1b\\link\x1b]8;;\x1b\\after");
        assert_eq!(
            emu.screen().hyperlink_at(0, 0),
            Some("https://example.com/a;b")
        );
        assert_eq!(
            emu.screen().hyperlink_at(0, 3),
            Some("https://example.com/a;b")
        );
        assert_eq!(
            emu.screen().hyperlink_at(0, 4),
            None,
            "the empty OSC 8 URI did not end the link"
        );
    }

    /// An unread tab is about text the user can read, not every escape
    /// sequence. Active tabs also skip the comparison because their mark is
    /// cleared every frame.
    #[test]
    fn visible_ticks_ignore_control_only_output_and_active_tabs() {
        let mut emu = Emulator::new(10, 40, 100);
        let start = emu.visible_tick;
        emu.feed(b"\x1b]0;title\x07\x1b[2;3H");
        assert_eq!(emu.visible_tick, start, "control-only output is not news");

        emu.feed_untracked(b"active output");
        assert_eq!(
            emu.visible_tick, start,
            "untracked output does not bump the visible mark"
        );

        emu.feed(b"background output");
        assert_eq!(emu.visible_tick, start + 1);
    }

    /// A control sequence can be split between network chunks. The second
    /// chunk can contain no control byte at all, so only a batch-level screen
    /// comparison knows that it did not change the text.
    #[test]
    fn a_split_control_sequence_is_not_visible_news() {
        let mut emu = Emulator::new(10, 40, 0);
        let start = emu.visible_tick;
        let before = emu.visible_text();
        emu.feed_untracked(b"\x1b[");
        emu.feed_untracked(b"38;5;1m");
        emu.note_visible_if_changed(&before);
        assert_eq!(emu.visible_tick, start);
    }

    #[test]
    fn replay_restores_the_screen_without_repeating_side_effects() {
        let mut emu = Emulator::new(4, 20, 10);
        emu.bell = 3;
        emu.clipboard_request = None;
        emu.replay(b"\x07\x1b]52;c;aGVsbG8=\x07hello\x1b[8;10;40t", false);
        assert_eq!(emu.bell, 3, "an old bell must not flash again");
        assert!(
            emu.clipboard_request.is_none(),
            "an old OSC 52 must not overwrite the clipboard"
        );
        assert!(
            emu.pending_resize.is_none(),
            "an old resize request must not move the live window"
        );
        assert!(emu.visible_text().contains("hello"));
    }

    #[test]
    fn csi_16_reports_the_actual_cell_pixels() {
        let mut emu = Emulator::new(24, 80, 0);
        emu.set_cell_pixels(7, 13);
        assert_eq!(emu.feed(b"\x1b[16t"), b"\x1b[6;13;7t");
    }

    #[test]
    fn query_split_across_chunks() {
        let mut scanner = QueryScanner::default();
        assert!(scanner.feed(b"abc\x1b[").is_empty());
        assert!(scanner.feed(b"6").is_empty());
        assert_eq!(scanner.feed(b"n"), vec![Query::CursorPosition]);
    }

    #[test]
    fn title_and_bell_callbacks() {
        let mut emu = Emulator::new(24, 80, 0);
        emu.feed(b"\x1b]0;myhost:~\x07\x07");
        assert_eq!(emu.title, "myhost:~");
        assert_eq!(emu.bell, 1);
    }

    #[test]
    fn resize_and_scrollback() {
        let mut emu = Emulator::new(10, 40, 100);
        for i in 0..40 {
            emu.feed(format!("line {i}\r\n").as_bytes());
        }
        assert!(emu.scroll(5) > 0, "scrollback should be reachable");
        emu.scroll_to_bottom();
        assert_eq!(emu.scroll_offset, 0);
        emu.resize(20, 80);
        assert_eq!(emu.size(), (20, 80));
    }

    #[test]
    fn bracketed_paste_cannot_inject_terminal_controls() {
        let encoder = InputEncoder(TermState {
            bracketed_paste: true,
            ..Default::default()
        });
        // ESC[201~ would end the paste early, and ^C would interrupt the
        // foreground program. Both are removed, while tab and newlines are
        // legitimate pasted content.
        let pasted = encoder.paste("safe\x1b[201~\x03tail\nnext\tline\n");
        assert_eq!(pasted, b"\x1b[200~safe[201~tail\rnext\tline\x1b[201~");
    }

    #[test]
    fn key_encoding_respects_application_cursor() {
        let normal = InputEncoder(TermState::default());
        assert_eq!(
            normal.encode(KeyCode::Up, Mods::default()).unwrap(),
            b"\x1b[A"
        );
        let app = InputEncoder(TermState {
            application_cursor: true,
            ..Default::default()
        });
        assert_eq!(app.encode(KeyCode::Up, Mods::default()).unwrap(), b"\x1bOA");
        assert_eq!(
            normal
                .encode(
                    KeyCode::Char('c'),
                    Mods {
                        ctrl: true,
                        ..Default::default()
                    }
                )
                .unwrap(),
            vec![3]
        );
        assert_eq!(
            normal
                .encode(
                    KeyCode::Char('x'),
                    Mods {
                        alt: true,
                        ..Default::default()
                    }
                )
                .unwrap(),
            vec![0x1b, b'x']
        );
    }

    #[test]
    fn modified_function_keys_follow_xterm() {
        let encoder = InputEncoder(TermState::default());
        let ctrl = Mods {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(encoder.encode(KeyCode::Left, ctrl).unwrap(), b"\x1b[1;5D");
        assert_eq!(encoder.encode(KeyCode::Delete, ctrl).unwrap(), b"\x1b[3;5~");
        assert_eq!(encoder.encode(KeyCode::F(5), ctrl).unwrap(), b"\x1b[15;5~");
        assert_eq!(
            encoder
                .encode(
                    KeyCode::Backspace,
                    Mods {
                        ctrl: true,
                        ..Default::default()
                    }
                )
                .unwrap(),
            vec![0x08]
        );
        assert_eq!(
            encoder
                .encode(
                    KeyCode::Up,
                    Mods {
                        shift: true,
                        ..Default::default()
                    }
                )
                .unwrap(),
            b"\x1b[1;2A"
        );
    }

    #[test]
    fn mouse_drag_sets_the_motion_bit() {
        let state = TermState {
            mouse_mode: MouseProtocolMode::ButtonMotion,
            mouse_encoding: MouseProtocolEncoding::Sgr,
            ..Default::default()
        };
        let mods = Mods {
            shift: true,
            ..Default::default()
        };
        let drag = MouseReport::Drag {
            button: MOUSE_RIGHT,
        };
        assert_eq!(
            encode_mouse(state, drag, 2, 5, mods).unwrap(),
            b"\x1b[<38;6;3M"
        );
    }

    #[test]
    fn mouse_sgr_encoding() {
        let state = TermState {
            mouse_mode: MouseProtocolMode::PressRelease,
            mouse_encoding: MouseProtocolEncoding::Sgr,
            ..Default::default()
        };
        let press = encode_mouse(
            state,
            MouseReport::Press { button: MOUSE_LEFT },
            2,
            5,
            Mods::default(),
        )
        .unwrap();
        assert_eq!(press, b"\x1b[<0;6;3M");
        let release = encode_mouse(state, MouseReport::Release, 2, 5, Mods::default()).unwrap();
        assert_eq!(release, b"\x1b[<3;6;3m");
        let off = TermState::default();
        assert!(
            encode_mouse(off, MouseReport::Press { button: 0 }, 0, 0, Mods::default()).is_none()
        );
    }
}

#[cfg(test)]
mod colors {
    use super::*;

    fn feed_osc(emu: &mut Emulator, body: &[u8]) {
        let mut bytes = vec![0x1b, b']'];
        bytes.extend_from_slice(body);
        bytes.push(0x07);
        emu.feed(&bytes);
    }

    #[test]
    fn osc_colour_requests_override_the_palette() {
        let base = Palette::default();
        let mut emu = Emulator::new(4, 20, 0);
        emu.set_palette_colors(base.foreground, base.background);
        feed_osc(&mut emu, b"11;#2b2b2b");
        feed_osc(&mut emu, b"10;rgb:ff/00/00");
        feed_osc(&mut emu, b"12;#00ff00");
        feed_osc(&mut emu, b"4;1;#0000ff");
        let painted = emu.effective_palette(&base);
        assert_eq!(painted.background, [0x2b, 0x2b, 0x2b]);
        assert_eq!(painted.foreground, [0xff, 0x00, 0x00]);
        assert_eq!(painted.cursor, [0x00, 0xff, 0x00]);
        assert_eq!(painted.ansi[1], [0x00, 0x00, 0xff]);
        assert_eq!(painted.ansi[2], base.ansi[2]);
    }

    #[test]
    fn resets_return_to_the_configured_palette() {
        let base = Palette::default();
        let mut emu = Emulator::new(4, 20, 0);
        emu.set_palette_colors(base.foreground, base.background);
        feed_osc(&mut emu, b"10;#ff0000");
        feed_osc(&mut emu, b"4;1;#00ff00;2;#0000ff");
        feed_osc(&mut emu, b"110");
        feed_osc(&mut emu, b"104;1");
        let painted = emu.effective_palette(&base);
        assert_eq!(painted.foreground, base.foreground);
        assert_eq!(painted.ansi[1], base.ansi[1]);
        assert_eq!(painted.ansi[2], [0x00, 0x00, 0xff]);
    }

    #[test]
    fn colour_formats_and_junk_are_understood() {
        assert_eq!(parse_color(b"#f0a14"), None);
        assert_eq!(parse_color(b"#abc"), Some([0xaa, 0xbb, 0xcc]));
        assert_eq!(parse_color(b"#10c850"), Some([0x10, 0xc8, 0x50]));
        assert_eq!(parse_color(b"#123456789abc"), Some([0x12, 0x56, 0x9a]));
        assert_eq!(parse_color(b"rgb:10/c8/50"), Some([0x10, 0xc8, 0x50]));
        assert_eq!(parse_color(b"rgb:1/c8/50"), Some([0x11, 0xc8, 0x50]));
        assert_eq!(parse_color(b"rgba:10/c8/50/ff"), Some([0x10, 0xc8, 0x50]));
        assert_eq!(parse_color(b"rgb:10/c8"), None);
        assert_eq!(parse_color(b"system"), None);
    }

    #[test]
    fn queries_answer_the_server_colours() {
        let mut emu = Emulator::new(4, 20, 0);
        emu.set_palette_colors([0xd5, 0xd8, 0xdc], [0x14, 0x17, 0x1a]);
        feed_osc(&mut emu, b"11;#2b2b2b");
        let reply = String::from_utf8(emu.feed(b"\x1b]11;?\x07")).unwrap();
        assert_eq!(reply, "\x1b]11;rgb:2b2b/2b2b/2b2b\x07");
        let reply = String::from_utf8(emu.feed(b"\x1b]10;?\x07")).unwrap();
        assert_eq!(reply, "\x1b]10;rgb:d5d5/d8d8/dcdc\x07");
    }

    #[test]
    fn unrelated_osc_sequences_change_nothing() {
        let base = Palette::default();
        let mut emu = Emulator::new(4, 20, 0);
        emu.set_palette_colors(base.foreground, base.background);
        feed_osc(&mut emu, b"1337;RemoteHost=user@host");
        feed_osc(&mut emu, b"10;nosuchcolour");
        assert_eq!(emu.effective_palette(&base), base);
    }

    /// A double click takes the whole word, and a triple click the whole row.
    ///
    /// Before this a click could only ever select the one cell under the
    /// pointer, so copying `/var/log/syslog` out of a shell meant dragging
    /// across it exactly.
    #[test]
    fn a_word_and_a_row_select_their_own_bounds() {
        let mut emu = Emulator::new(4, 40, 0);
        emu.feed(b"[root@host ~]# cd /var/log/syslog\r\n");
        // "cd" starts at column 15 of the first row.
        let (start, end) = emu.word_bounds(0, 16);
        assert_eq!(start, (0, 15), "the word starts at the 'c'");
        assert_eq!(end, (0, 16), "and ends at the 'd'");
        assert_eq!(emu.text_between(start, end), "cd");

        // The path is one word: the separators inside it do not split it.
        let (start, end) = emu.word_bounds(0, 20);
        assert_eq!(emu.text_between(start, end), "/var/log/syslog");

        // A click on a blank selects the run of blanks, not the word beside it.
        let (start, end) = emu.word_bounds(0, 17);
        assert_eq!(start, (0, 17));
        assert_eq!(end, (0, 17), "one blank, one cell");

        // The whole row ends at its last character, not at the screen edge.
        let (start, end) = emu.line_bounds(0, 5);
        assert_eq!(start, (0, 0));
        assert_eq!(end, (0, 32), "the last column with text on it");
        assert_eq!(
            emu.text_between(start, end),
            "[root@host ~]# cd /var/log/syslog"
        );

        // The second row is blank: the row is the cell that was clicked.
        let (start, end) = emu.line_bounds(1, 7);
        assert_eq!((start, end), ((1, 0), (1, 7)));
    }

    #[test]
    fn osc7_reports_the_working_directory() {
        let mut emu = Emulator::new(4, 20, 0);
        assert_eq!(emu.cwd, None);
        assert_eq!(emu.cwd_tick, 0);
        feed_osc(&mut emu, b"7;file://myhost/home/user");
        assert_eq!(emu.cwd.as_deref(), Some("/home/user"));
        assert_eq!(emu.cwd_tick, 1);
        // The same directory reported again does not advance the tick.
        feed_osc(&mut emu, b"7;file://myhost/home/user");
        assert_eq!(emu.cwd_tick, 1);
        // A real change does.
        feed_osc(&mut emu, b"7;file://myhost/var/log");
        assert_eq!(emu.cwd.as_deref(), Some("/var/log"));
        assert_eq!(emu.cwd_tick, 2);
    }

    #[test]
    fn osc7_with_an_empty_host_and_percent_encoding_decodes() {
        let mut emu = Emulator::new(4, 20, 0);
        feed_osc(&mut emu, b"7;file:///home/u%20sr/%E4%B8%AD%E6%96%87");
        assert_eq!(emu.cwd.as_deref(), Some("/home/u sr/中文"));
    }

    #[test]
    fn osc7_survives_a_chunk_split() {
        // vt100 reassembles sequences split across feed() calls; the callback
        // must see the whole URL whatever the network did to it.
        let mut emu = Emulator::new(4, 20, 0);
        let sequence = b"\x1b]7;file://myhost/var/log\x07";
        let (first, second) = sequence.split_at(sequence.len() / 2);
        emu.feed(first);
        emu.feed(second);
        assert_eq!(emu.cwd.as_deref(), Some("/var/log"));
    }

    #[test]
    fn a_chinese_osc7_path_is_not_cut_at_a_0x9c_continuation_byte() {
        let mut emu = Emulator::new(4, 20, 0);
        let sequence = "\x1b]7;file://myhost/亜\x07".as_bytes();
        for byte in sequence {
            emu.feed(std::slice::from_ref(byte));
        }
        assert_eq!(emu.cwd.as_deref(), Some("/亜"));
        assert_eq!(emu.cwd_tick, 1);
    }

    #[test]
    fn an_eight_bit_st_ends_a_chinese_osc7_path() {
        let mut emu = Emulator::new(4, 20, 0);
        let mut sequence = b"\x1b]7;file://myhost/".to_vec();
        sequence.extend_from_slice("目录".as_bytes());
        sequence.push(0x9c);
        emu.feed(&sequence);
        assert_eq!(emu.cwd.as_deref(), Some("/目录"));
    }

    #[test]
    fn osc9_9_reports_a_plain_path() {
        let mut emu = Emulator::new(4, 20, 0);
        feed_osc(&mut emu, b"9;9;/opt/data");
        assert_eq!(emu.cwd.as_deref(), Some("/opt/data"));
    }

    #[test]
    fn junk_cwd_reports_are_ignored() {
        let mut emu = Emulator::new(4, 20, 0);
        // Relative paths and remote-scheme URLs are not directories to browse.
        feed_osc(&mut emu, b"7;file://myhost");
        feed_osc(&mut emu, b"7;sftp://host/home/user");
        feed_osc(&mut emu, b"7;file://myhost/%00bad");
        assert_eq!(emu.cwd, None);
        assert_eq!(emu.cwd_tick, 0);
    }

    #[test]
    fn scrollback_is_capped_by_the_byte_budget() {
        let per_row = |cols: u16| usize::from(cols) * std::mem::size_of::<vt100::Cell>();
        assert!(effective_scrollback(20_000, 80) * per_row(80) <= SCROLLBACK_BUDGET_BYTES);
        assert_eq!(
            effective_scrollback(200_000, 1000),
            SCROLLBACK_BUDGET_BYTES / per_row(1000)
        );
        assert_eq!(effective_scrollback(20_000, 80), 20_000);
        assert_eq!(effective_scrollback(0, 80), 0);
    }

    #[test]
    fn an_unclosed_osc_does_not_freeze_the_screen() {
        let mut emu = Emulator::new(24, 80, 0);
        emu.feed(b"\x1b]0;unterminated");
        for _ in 0..100 {
            emu.feed(&vec![b'x'; 1024]);
        }
        emu.feed(b"\r\nvisible-after-osc");
        assert!(
            emu.screen().contents().contains("visible-after-osc"),
            "output after a broken OSC never reached the screen"
        );
    }

    #[test]
    fn terminal_minimum_size_is_consistent() {
        let emu = Emulator::new(1, 1, 0);
        assert_eq!(emu.size(), (2, 2));
        let mut emu = Emulator::new(4, 10, 0);
        emu.reset_screen(1, 1, 0);
        assert_eq!(emu.size(), (2, 2));
        assert_eq!(emu.resize(1, 1), (2, 2));
        assert_eq!(emu.resize(1500, 1500), (1500, 1500));
    }

    #[test]
    fn shrinking_across_a_wide_character_does_not_leave_an_orphan() {
        let mut emu = Emulator::new(4, 10, 0);
        // Put a wide character in columns 8-9 (0-based 8 and 9).
        emu.feed("\x1b[1;9H中".as_bytes());
        // Shrinking to 9 columns cuts off its continuation.
        emu.resize(4, 9);
        let cleared = emu.screen().cell(0, 8).expect("last cell exists");
        assert!(!cleared.is_wide(), "the orphan wide base survived resize");
        assert!(!cleared.has_contents(), "the orphan base still had text");
        // Writing at the final column used to unwrap the missing continuation.
        emu.feed("\x1b[1;9Hx".as_bytes());
        assert_eq!(
            emu.screen().cell(0, 8).map(vt100::Cell::contents),
            Some("x")
        );
    }

    #[test]
    fn shrinking_keeps_a_wide_character_that_still_fits() {
        let mut emu = Emulator::new(4, 10, 0);
        // Columns 7-8 (0-based) survive a shrink to 9 columns.
        emu.feed("\x1b[1;8H中".as_bytes());
        emu.resize(4, 9);
        let base = emu.screen().cell(0, 7).expect("wide base survived");
        let continuation = emu.screen().cell(0, 8).expect("continuation survived");
        assert!(base.is_wide());
        assert!(continuation.is_wide_continuation());
    }

    #[test]
    fn the_alternate_screen_is_also_cleaned_at_a_wide_boundary() {
        let mut emu = Emulator::new(4, 10, 0);
        emu.feed(b"\x1b[?1049h\x1b[1;9H");
        emu.feed("中".as_bytes());
        emu.resize(4, 9);
        let cleared = emu.screen().cell(0, 8).expect("last cell exists");
        assert!(
            !cleared.is_wide(),
            "the alternate grid kept the orphan base"
        );
        emu.feed(b"\x1b[1;9Hx");
        assert_eq!(
            emu.screen().cell(0, 8).map(vt100::Cell::contents),
            Some("x")
        );
    }

    fn assert_wide_boundaries(emu: &Emulator) {
        let (rows, cols) = emu.size();
        assert!(rows >= 2 && cols >= 2);
        for row in 0..rows {
            let mut missing = false;
            for col in 0..cols {
                let Some(cell) = emu.screen().cell(row, col) else {
                    // Scrollback rows may be narrower than a widened screen;
                    // a shorter row must be a contiguous suffix, not a hole.
                    missing = true;
                    continue;
                };
                assert!(!missing, "cell {row},{col} appears after a hole");
                if cell.is_wide() {
                    assert!(col + 1 < cols, "wide base at the right edge ({row},{col})");
                    let next = emu
                        .screen()
                        .cell(row, col + 1)
                        .expect("wide continuation exists");
                    assert!(
                        next.is_wide_continuation(),
                        "wide base without continuation ({row},{col})"
                    );
                }
                if cell.is_wide_continuation() {
                    assert!(col > 0, "continuation in column zero ({row},{col})");
                    let prev = emu.screen().cell(row, col - 1).expect("wide base exists");
                    assert!(
                        prev.is_wide(),
                        "continuation without wide base ({row},{col})"
                    );
                }
            }
        }
    }

    /// Random terminal traffic interleaved with resizes must never leave a
    /// half wide character behind. This is the invariant behind the crash in
    /// `screen.rs:948`; the exact regression is above, this catches siblings.
    #[test]
    fn random_writes_and_resizes_keep_wide_pairs_intact() {
        let tokens = [
            "中",
            "文",
            "🙂",
            "a",
            " ",
            "\x1b[1;1H",
            "\x1b[1;2H",
            "\x1b[1;5H",
            "\x1b[2;10H",
            "\x1b[1;20H",
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\r",
            "\n",
            "\x1b[1K",
            "\x1b[2J",
            "\x1b[1P",
            "\x1b[1@",
            "\x1b[2L",
            "\x1b[2M",
            "e\u{301}",
            "\u{200b}",
        ];
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut random = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize
        };
        let mut emu = Emulator::new(6, 10, 100);
        for step in 0..1_500 {
            if step % 7 == 0 {
                let rows = 2 + (random() % 8) as u16;
                let cols = 2 + (random() % 15) as u16;
                emu.resize(rows, cols);
            } else if step % 11 == 0 {
                let (rows, cols) = emu.size();
                let row = 1 + (random() % usize::from(rows));
                let sequence = format!("\x1b[{row};{cols}H中");
                emu.feed(sequence.as_bytes());
            } else if step % 17 == 0 {
                emu.scroll(if step % 2 == 0 { 1 } else { -1 });
            } else {
                let token = tokens[random() % tokens.len()];
                emu.feed(token.as_bytes());
            }
            assert_wide_boundaries(&emu);
            if step % 13 == 0 {
                let _ = emu.screen().contents();
                let _ = emu.screen().state_formatted();
                let _ = emu.screen().contents_formatted();
                let (_, cols) = emu.size();
                let _ = emu.screen().rows_formatted(0, cols).count();
            }
        }
    }

    #[test]
    fn a_combining_mark_after_truncating_a_wide_cell_does_not_panic() {
        let mut emu = Emulator::new(4, 10, 0);
        emu.feed("\x1b[1;9H中".as_bytes());
        emu.resize(4, 9);
        emu.feed("\x1b[1;9He\u{301}".as_bytes());
        assert_eq!(
            emu.screen().cell(0, 8).map(vt100::Cell::contents),
            Some("e\u{301}")
        );
        assert_wide_boundaries(&emu);
    }

    #[test]
    fn a_narrowed_screen_clips_old_wide_cells_in_scrollback() {
        let mut emu = Emulator::new(4, 10, 100);
        for _ in 0..8 {
            emu.feed("        中\r\n".as_bytes());
        }
        assert!(emu.history_len() > 0, "the test did not produce scrollback");
        emu.resize(4, 9);
        emu.scroll(100);
        assert_wide_boundaries(&emu);
        for row in 0..emu.size().0 {
            if let Some(cell) = emu.screen().cell(row, 8) {
                assert!(
                    !cell.is_wide(),
                    "scrollback kept an orphan wide base on row {row}"
                );
            }
        }
        let _ = emu.screen().contents_formatted();
    }

    #[test]
    fn narrowing_keeps_a_wide_pair_inside_the_new_width_in_scrollback() {
        let mut emu = Emulator::new(4, 10, 100);
        let line = format!("{}中\r\n", " ".repeat(7));
        for _ in 0..8 {
            emu.feed(line.as_bytes());
        }
        assert!(emu.history_len() > 0, "the test did not produce scrollback");
        emu.resize(4, 9);
        emu.scroll(100);
        assert_wide_boundaries(&emu);
        let kept = (0..emu.size().0).any(|row| {
            emu.screen().cell(row, 7).is_some_and(vt100::Cell::is_wide)
                && emu
                    .screen()
                    .cell(row, 8)
                    .is_some_and(vt100::Cell::is_wide_continuation)
        });
        assert!(kept, "a wide pair that still fits was lost from scrollback");
    }

    #[test]
    fn a_one_row_screen_wraps_without_overflow() {
        let mut parser = vt100::Parser::new(1, 4, 5);
        parser.process(b"abcdefg");
        assert_eq!(parser.screen().cursor_position(), (0, 3));
        parser.screen_mut().set_scrollback(1);
        assert!(
            parser.screen().row_wrapped(0),
            "the row pushed into scrollback lost its wrap flag"
        );
    }

    #[test]
    fn a_tab_near_the_maximum_column_does_not_overflow() {
        let mut parser = vt100::Parser::new(2, 65530, 0);
        parser.process(b"\x1b[1;65529H\t");
        assert_eq!(parser.screen().cursor_position(), (0, 65529));
    }

    #[test]
    fn a_height_only_resize_keeps_wrap_metadata() {
        let mut parser = vt100::Parser::new(4, 10, 0);
        parser.process(b"abcdefghijklmno");
        assert_eq!(parser.screen().contents(), "abcdefghijklmno");
        parser.screen_mut().set_size(5, 10);
        assert_eq!(
            parser.screen().contents(),
            "abcdefghijklmno",
            "changing only rows broke the wrapped logical line"
        );
        assert!(parser.screen().row_wrapped(0));
    }

    #[test]
    fn shrinking_rows_clears_a_wrap_into_a_removed_row() {
        let mut parser = vt100::Parser::new(2, 4, 0);
        parser.process(b"abcdef");
        assert!(parser.screen().row_wrapped(0));
        parser.screen_mut().set_size(1, 4);
        assert!(
            !parser.screen().row_wrapped(0),
            "the new bottom row still wrapped into a removed row"
        );
        parser.screen_mut().set_size(2, 4);
        parser.process(b"\x1b[2;1Hxy");
        assert_eq!(parser.screen().contents(), "abcd\nxy");
    }

    #[test]
    fn changing_columns_clears_scrollback_wrap_flags() {
        let mut parser = vt100::Parser::new(1, 4, 5);
        parser.process(b"abcdefg");
        parser.screen_mut().set_scrollback(1);
        assert!(parser.screen().row_wrapped(0));
        parser.screen_mut().set_size(1, 5);
        assert!(
            !parser.screen().row_wrapped(0),
            "a width change left a stale scrollback wrap flag"
        );
    }

    #[test]
    fn a_one_row_screen_without_scrollback_wraps() {
        let mut parser = vt100::Parser::new(1, 4, 0);
        parser.process(b"abcde");
        assert_eq!(parser.screen().cursor_position(), (0, 1));
        assert_eq!(parser.screen().contents(), "e");
    }

    #[test]
    fn a_cursor_query_clamps_pending_wrap_and_max_width() {
        let palette = PaletteRgb {
            foreground: [0xd5, 0xd8, 0xdc],
            background: [0x14, 0x17, 0x1a],
        };
        let mut parser = vt100::Parser::new(2, 10, 0);
        parser.process(b"\x1b[1;10Hx");
        assert_eq!(
            respond(Query::CursorPosition, parser.screen(), (8, 16), &palette),
            b"\x1b[1;10R"
        );
        let mut wide = vt100::Parser::new(2, 65535, 0);
        wide.process(b"\x1b[1;65535Hx");
        assert_eq!(
            respond(Query::CursorPosition, wide.screen(), (8, 16), &palette),
            b"\x1b[1;65535R"
        );
    }

    #[test]
    fn encode_mouse_rejects_button_fields_that_do_not_fit_legacy_bytes() {
        let state = TermState {
            mouse_mode: MouseProtocolMode::Press,
            mouse_encoding: MouseProtocolEncoding::Utf8,
            ..TermState::default()
        };
        assert!(encode_mouse(
            state,
            MouseReport::Press { button: 224 },
            1,
            1,
            Mods::default()
        )
        .is_none());
        let default = TermState {
            mouse_encoding: MouseProtocolEncoding::Default,
            ..state
        };
        assert!(encode_mouse(
            default,
            MouseReport::Press { button: 224 },
            1,
            1,
            Mods::default()
        )
        .is_none());
    }

    #[test]
    fn rows_diff_emits_text_where_the_previous_screen_had_no_cells() {
        let mut parser = vt100::Parser::new(2, 4, 0);
        parser.process(b"abcd");
        let prev = parser.screen().clone();
        parser.screen_mut().set_size(2, 10);
        parser.process(b"\x1b[1;7HXY");
        let diff: Vec<Vec<u8>> = parser.screen().rows_diff(&prev, 6, 2).collect();
        assert!(
            diff.iter()
                .any(|row| row.windows(2).any(|window| window == b"XY")),
            "rows_diff dropped the new text: {diff:?}"
        );
    }

    #[test]
    fn rows_diff_covers_rows_added_by_growing_the_screen() {
        let mut parser = vt100::Parser::new(2, 4, 0);
        parser.process(b"ab");
        let prev = parser.screen().clone();
        parser.screen_mut().set_size(4, 4);
        parser.process(b"\x1b[3;1Hcd");
        let diff: Vec<Vec<u8>> = parser.screen().rows_diff(&prev, 0, 4).collect();
        assert_eq!(diff.len(), 4, "rows_diff skipped the added rows");
        assert!(
            diff.iter()
                .any(|row| row.windows(2).any(|window| window == b"cd")),
            "rows_diff dropped the added rows: {diff:?}"
        );
    }

    #[test]
    fn contents_diff_clears_cells_that_a_narrowed_screen_no_longer_has() {
        let mut parser = vt100::Parser::new(2, 10, 0);
        parser.process(b"abcdefghij");
        let prev = parser.screen().clone();
        parser.screen_mut().set_size(2, 4);
        let diff = parser.screen().contents_diff(&prev);
        assert!(!diff.is_empty(), "narrowing produced an empty diff");
        let mut target = vt100::Parser::new(2, 10, 0);
        target.process(&prev.contents_formatted());
        target.process(&diff);
        assert_eq!(target.screen().contents(), "abcd");
    }

    #[test]
    fn rows_diff_reports_cells_that_a_narrowed_screen_no_longer_has() {
        let mut parser = vt100::Parser::new(2, 10, 0);
        parser.process(b"abcdefghij");
        let prev = parser.screen().clone();
        parser.screen_mut().set_size(2, 4);
        let diff: Vec<Vec<u8>> = parser.screen().rows_diff(&prev, 0, 10).collect();
        assert_eq!(diff.len(), 2);
        assert!(
            diff[0].windows(2).any(|window| window == b"ij")
                || diff[0].windows(3).any(|window| window == b"\x1b[K")
                || diff[0].windows(3).any(|window| window == b"0K")
                || diff[0].windows(3).any(|window| window == b"1K")
                || diff[0].windows(3).any(|window| window == b"2K"),
            "rows_diff did not clear the removed columns: {diff:?}"
        );
    }

    #[test]
    fn the_alternate_screen_has_no_scrollback() {
        let mut parser = vt100::Parser::new(3, 4, 100);
        parser.screen_mut().set_scrollback_len(100);
        parser.process(b"\x1b[?1049h");
        parser.process(b"old1\r\nold2\r\nold3\r\nold4\r\nold5\r\n");
        parser.screen_mut().set_scrollback(100);
        assert_eq!(
            parser.screen().scrollback(),
            0,
            "alternate-screen output became scrollback"
        );
    }

    #[test]
    fn contents_diff_covers_rows_added_by_growing_the_screen() {
        let mut parser = vt100::Parser::new(2, 4, 0);
        parser.process(b"ab");
        let prev = parser.screen().clone();
        parser.screen_mut().set_size(4, 4);
        parser.process(b"\x1b[3;1Hcd");
        let diff = parser.screen().contents_diff(&prev);
        assert!(
            diff.windows(2).any(|window| window == b"cd"),
            "new rows were omitted from contents_diff: {diff:?}"
        );
    }

    #[test]
    fn contents_diff_clears_rows_removed_by_shrinking() {
        let mut parser = vt100::Parser::new(4, 4, 0);
        parser.process(b"a\r\nb\r\nc\r\nd");
        let prev = parser.screen().clone();
        parser.screen_mut().set_size(2, 4);
        let diff = parser.screen().contents_diff(&prev);
        let mut target = vt100::Parser::new(4, 4, 0);
        target.process(&prev.contents_formatted());
        target.process(&diff);
        assert_eq!(target.screen().contents(), "a\nb");
    }

    #[test]
    fn rows_diff_covers_rows_removed_by_shrinking() {
        let mut parser = vt100::Parser::new(4, 4, 0);
        parser.process(b"a\r\nb\r\nc\r\nd");
        let prev = parser.screen().clone();
        parser.screen_mut().set_size(2, 4);
        let diff: Vec<Vec<u8>> = parser.screen().rows_diff(&prev, 0, 4).collect();
        assert_eq!(diff.len(), 4, "rows_diff skipped the removed rows");
        assert!(
            diff[2..].iter().any(|row| !row.is_empty()),
            "removed rows were not cleared: {diff:?}"
        );
    }

    #[test]
    fn a_narrowed_screen_does_not_expose_cells_beyond_its_width() {
        let mut emu = Emulator::new(4, 10, 100);
        for _ in 0..10 {
            emu.feed("abcdefghij\r\n".as_bytes());
        }
        emu.resize(4, 9);
        emu.scroll(100);
        for row in 0..emu.size().0 {
            assert!(
                emu.screen().cell(row, 9).is_none(),
                "a cell past the current width leaked into row {row}"
            );
        }
    }

    #[test]
    fn widening_the_window_trims_the_scrollback() {
        let mut emu = Emulator::new(24, 80, 20_000);
        for _ in 0..3_000 {
            emu.feed(b"line\r\n");
        }
        assert!(emu.history_len() > 2_000);
        emu.resize(24, 1000);
        assert!(
            emu.history_len() <= effective_scrollback(20_000, 1000),
            "resize kept {} rows, budget allows {}",
            emu.history_len(),
            effective_scrollback(20_000, 1000)
        );
    }
}
