//! Line drawing: the DEC special graphics character set.
//!
//! A server that has no UTF-8 locale falls back to the VT220 special graphics
//! set, where ncurses draws a box with `lqqk` for the top edge and `x` for the
//! sides. `vt100` knows nothing about character sets - it stores the byte it was
//! handed - so the letters are translated into the Unicode box-drawing
//! characters they stand for before the parser ever sees them. A cell therefore
//! holds a real `─`, which the font can paint and a copy can hand on.

use std::borrow::Cow;

/// `SO` - shift the right hand set into the grid.
const SHIFT_OUT: u8 = 0x0e;
/// `SI` - shift the left hand set back in.
const SHIFT_IN: u8 = 0x0f;
/// `ESC` - the lead byte of every character set sequence there is.
const ESCAPE: u8 = 0x1b;
/// `BEL`, which is how most servers end an OSC string.
const BELL: u8 = 0x07;
/// `ST` as a single C1 byte: the one byte form of an escape terminated string.
const TERMINATOR: u8 = 0x9c;

/// The set a server designates for the printable bytes it sends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Charset {
    /// Plain ASCII: every printable byte means itself.
    #[default]
    Ascii,
    /// `ESC ( 0` - the VT220 special graphics set.
    Special,
}

impl Charset {
    /// The set chosen by the designator byte that closes `ESC ( 0` and friends.
    ///
    /// The United Kingdom set and the alternate ROM sets are treated as ASCII:
    /// they differ in a handful of punctuation glyphs nobody draws boxes with.
    fn designated(byte: u8) -> Self {
        if byte == b'0' {
            Self::Special
        } else {
            Self::Ascii
        }
    }

    /// The character `byte` stands for, or `None` when it means itself.
    fn glyph(self, byte: u8) -> Option<char> {
        if self != Self::Special {
            return None;
        }
        Some(match byte {
            b'_' => '▒',
            b'`' => '◆',
            b'a' => '░',
            b'b' => '␉',
            b'c' => '␌',
            b'd' => '␍',
            b'e' => '␊',
            b'f' => '°',
            b'g' => '±',
            b'h' => '␤',
            b'i' => '␋',
            b'j' => '┘',
            b'k' => '┐',
            b'l' => '┌',
            b'm' => '└',
            b'n' => '┼',
            b'o' => '⎺',
            b'p' => '⎻',
            b'q' => '─',
            b'r' => '⎼',
            b's' => '⎽',
            b't' => '├',
            b'u' => '┤',
            b'v' => '┴',
            b'w' => '┬',
            b'x' => '│',
            b'y' => '≤',
            b'z' => '≥',
            b'{' => 'π',
            b'|' => '≠',
            b'}' => '£',
            b'~' => '·',
            _ => return None,
        })
    }
}

/// How far into an escape sequence the filter has got.
#[derive(Debug, Default, PartialEq, Eq)]
enum State {
    /// Between sequences, where the printable bytes live.
    #[default]
    Ground,
    /// A two byte escape, or one that may yet designate a set.
    Esc,
    /// `ESC (`, `ESC )`, `ESC *` or `ESC +`: the designator comes next.
    Designate,
    /// `ESC` plus an intermediate: one more byte and it is over.
    Intermediate,
    /// Inside a CSI, up to its final byte.
    Csi,
    /// Inside an OSC, DCS, APC or PM string.
    StringSeq,
    /// An `ESC` inside a string, where `\` closes it.
    StringEsc,
}

/// Translates the special graphics bytes in server output.
///
/// The state is kept between chunks, because a designation sequence - and, more
/// often, its UTF-8 replacement - can straddle a packet boundary as easily as a
/// word does.
/// The string a `ESC ]`, `ESC P`, `ESC X`, `ESC ^` or `ESC _` opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StringKind {
    Osc,
    Dcs,
    SosPmApc,
}

/// The longest string payload kept for vte before a synthetic ST is emitted.
/// This is far above a title or a cwd, and still bounds a malicious stream.
const MAX_STRING_BYTES: usize = 64 * 1024;

#[derive(Debug, Default)]
pub struct CharsetFilter {
    state: State,
    /// What `ESC ( 0` and `ESC ) 0` pointed the two halves at.
    g0: Charset,
    g1: Charset,
    /// Whether `SO` has swapped the right hand set into the grid.
    shifted: bool,
    /// The `(`, `)`, `*` or `+` whose designator is still to come.
    designator: u8,
    /// Which string we are inside, and how much payload it has carried.
    string_kind: Option<StringKind>,
    string_len: usize,
    /// Continuation bytes still expected for a UTF-8 character inside a
    /// string. A continuation byte can be 0x9C, which must not be mistaken
    /// for an 8-bit ST.
    string_utf8: u8,
    /// Valid range for the next continuation byte (E0/ED/F0/F4 differ).
    string_utf8_min: u8,
    string_utf8_max: u8,
}

impl CharsetFilter {
    /// Rewrite one chunk of server output.
    ///
    /// Chunks without anything to translate come back as they were, which is
    /// every chunk an ordinary prompt sends.
    #[must_use]
    pub fn translate<'a>(&mut self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        // Fast path: nothing in this chunk can start a sequence.
        if self.state == State::Ground
            && self.active() == Charset::Ascii
            && !bytes
                .iter()
                .any(|b| matches!(*b, ESCAPE | SHIFT_OUT | SHIFT_IN))
        {
            return Cow::Borrowed(bytes);
        }

        let mut out = Vec::with_capacity(bytes.len() + 16);
        for &byte in bytes {
            match self.state {
                State::Ground => match byte {
                    ESCAPE => {
                        self.state = State::Esc;
                        out.push(byte);
                    }
                    SHIFT_OUT => {
                        self.shifted = true;
                        out.push(byte);
                    }
                    SHIFT_IN => {
                        self.shifted = false;
                        out.push(byte);
                    }
                    _ => {
                        if let Some(glyph) = self.active().glyph(byte) {
                            let mut encoded = [0u8; 4];
                            out.extend_from_slice(glyph.encode_utf8(&mut encoded).as_bytes());
                        } else {
                            out.push(byte);
                        }
                    }
                },
                State::Esc => {
                    match byte {
                        b'(' | b')' | b'*' | b'+' => {
                            self.designator = byte;
                            self.state = State::Designate;
                        }
                        b'[' => self.state = State::Csi,
                        // OSC, DCS, SOS, APC and PM strings: their text is not
                        // the grid's.
                        b']' => {
                            self.string_kind = Some(StringKind::Osc);
                            self.string_len = 0;
                            self.string_utf8 = 0;
                            self.state = State::StringSeq;
                        }
                        b'P' => {
                            self.string_kind = Some(StringKind::Dcs);
                            self.string_len = 0;
                            self.string_utf8 = 0;
                            self.state = State::StringSeq;
                        }
                        b'X' | b'^' | b'_' => {
                            self.string_kind = Some(StringKind::SosPmApc);
                            self.string_len = 0;
                            self.string_utf8 = 0;
                            self.state = State::StringSeq;
                        }
                        // DECKPAM, DECALN and friends end after one more byte.
                        b' ' | b'#' | b'%' => self.state = State::Intermediate,
                        // RIS starts the terminal over, character sets included.
                        b'c' => {
                            *self = Self::default();
                        }
                        _ => self.state = State::Ground,
                    }
                    out.push(byte);
                }
                State::Designate => {
                    self.designate(byte);
                    self.state = State::Ground;
                    out.push(byte);
                }
                State::Intermediate => {
                    self.state = State::Ground;
                    out.push(byte);
                }
                State::Csi => {
                    if (0x40..=0x7e).contains(&byte) {
                        self.state = State::Ground;
                    }
                    out.push(byte);
                }
                State::StringSeq => {
                    let kind = self.string_kind.unwrap_or(StringKind::Osc);
                    // A 7-bit ST's ESC is a terminator, not payload. Handle it
                    // before the budget so a string exactly at the limit ends
                    // cleanly instead of emitting a synthetic ST and then
                    // making the terminating backslash visible.
                    if byte == ESCAPE {
                        self.string_utf8 = 0;
                        out.push(byte);
                        self.state = State::StringEsc;
                        continue;
                    }

                    // A UTF-8 continuation byte may be 0x9C. Consume the
                    // whole character before looking for an 8-bit ST, or a
                    // Chinese path is cut in half.
                    if self.string_utf8 > 0 {
                        if (self.string_utf8_min..=self.string_utf8_max).contains(&byte) {
                            self.string_utf8 -= 1;
                            self.string_utf8_min = 0x80;
                            self.string_utf8_max = 0xbf;
                            self.string_len = self.string_len.saturating_add(1);
                            if self.string_len > MAX_STRING_BYTES {
                                out.extend_from_slice(b"\x1b\\");
                                self.end_string();
                                continue;
                            }
                            out.push(byte);
                            continue;
                        }
                        // The preceding character was truncated. Reclassify
                        // this byte as a potential new lead instead of
                        // swallowing it; otherwise the next 0x9C continuation
                        // of that new character is taken for ST.
                        self.string_utf8 = 0;
                    }
                    if (0xc2..=0xf4).contains(&byte) {
                        let (remaining, min, max) = match byte {
                            0xc2..=0xdf => (1, 0x80, 0xbf),
                            0xe0 => (2, 0xa0, 0xbf),
                            0xed => (2, 0x80, 0x9f),
                            0xf0 => (3, 0x90, 0xbf),
                            0xf4 => (3, 0x80, 0x8f),
                            0xe1..=0xef => (2, 0x80, 0xbf),
                            _ => (3, 0x80, 0xbf),
                        };
                        self.string_utf8 = remaining;
                        self.string_utf8_min = min;
                        self.string_utf8_max = max;
                    }

                    // 8-bit ST: vte's OSC path treats 0x9C as payload and keeps
                    // growing `osc_raw`, so normalize it to the 7-bit form.
                    if byte == TERMINATOR {
                        out.extend_from_slice(b"\x1b\\");
                        self.end_string();
                        continue;
                    }
                    // BEL ends only an OSC. In DCS it is payload, and in
                    // SOS/PM/APC it is ignored.
                    if byte == BELL && kind == StringKind::Osc {
                        out.push(byte);
                        self.end_string();
                        continue;
                    }
                    if matches!(byte, 0x18 | 0x1A) {
                        out.push(byte);
                        self.end_string();
                        continue;
                    }

                    self.string_len = self.string_len.saturating_add(1);
                    if self.string_len > MAX_STRING_BYTES {
                        out.extend_from_slice(b"\x1b\\");
                        self.end_string();
                        continue;
                    }
                    out.push(byte);
                }
                State::StringEsc => {
                    out.push(byte);
                    if byte == b'\\' {
                        self.end_string();
                    } else {
                        self.state = State::Esc;
                    }
                }
            }
        }
        Cow::Owned(out)
    }

    fn end_string(&mut self) {
        self.state = State::Ground;
        self.string_kind = None;
        self.string_len = 0;
        self.string_utf8 = 0;
        self.string_utf8_min = 0x80;
        self.string_utf8_max = 0xbf;
    }

    /// The set currently shifted into the grid.
    fn active(&self) -> Charset {
        if self.shifted {
            self.g1
        } else {
            self.g0
        }
    }

    /// Point the set being designated at the charset `byte` chooses.
    fn designate(&mut self, byte: u8) {
        let charset = Charset::designated(byte);
        match self.designator {
            b'(' => self.g0 = charset,
            b')' => self.g1 = charset,
            // Reaching G2 and G3 needs a single shift, which no line drawing
            // program of note sends; leaving them alone keeps ASCII honest.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Translate one server write, in one go.
    fn drawn(bytes: &[u8]) -> String {
        String::from_utf8(CharsetFilter::default().translate(bytes).into_owned()).unwrap()
    }

    #[test]
    fn a_box_comes_out_as_lines() {
        assert_eq!(drawn(b"\x1b(0lqqqqk\x1b(B"), "\u{1b}(0┌────┐\u{1b}(B");
    }

    /// Translate byte by byte, the way a network chunk can split anywhere.
    fn drawn_in_chunks(bytes: &[u8]) -> String {
        let mut filter = CharsetFilter::default();
        let mut out = Vec::new();
        for byte in bytes {
            out.extend_from_slice(&filter.translate(std::slice::from_ref(byte)));
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_graphic_set_survives_a_chunk_boundary() {
        let bytes = b"\x1b(0lqqk\x1b(B";
        assert_eq!(drawn_in_chunks(bytes), drawn(bytes));
        let mut filter = CharsetFilter::default();
        let _ = filter.translate(b"\x1b(0");
        assert_eq!(
            filter.translate(b"q").as_ref(),
            "─".as_bytes(),
            "the plain-text fast path skipped an active graphics set"
        );
    }

    #[test]
    fn a_chinese_osc_is_not_cut_at_0x9c() {
        let bytes = "\x1b]7;file://host/亜\x07".as_bytes();
        assert_eq!(drawn_in_chunks(bytes), String::from_utf8_lossy(bytes));
    }

    #[test]
    fn a_truncated_utf8_sequence_does_not_eat_the_next_chinese_character() {
        let mut input = b"\x1b]7;file://host/".to_vec();
        input.push(0xe4); // truncated character
        input.extend_from_slice("亜".as_bytes()); // E4 BA 9C
        input.push(0x07);
        let filtered = CharsetFilter::default().translate(&input).into_owned();
        assert_eq!(filtered, input, "the valid character after a truncation was cut");
    }

    #[test]
    fn nothing_is_touched_until_a_set_is_designated() {
        assert_eq!(drawn(b"quiet q and x"), "quiet q and x");
        assert_eq!(drawn(b"\x1b(0qqq\x1b(Bqqq"), "\u{1b}(0───\u{1b}(Bqqq");
    }

    #[test]
    fn a_designation_may_straddle_chunks() {
        let mut filter = CharsetFilter::default();
        assert_eq!(filter.translate(b"\x1b(").as_ref(), b"\x1b(");
        assert_eq!(
            String::from_utf8(filter.translate(b"0lqk").into_owned()).unwrap(),
            "0┌─┐"
        );
    }

    #[test]
    fn escape_sequences_keep_their_own_letters() {
        // Colours, cursor shapes and window titles all spell parameters and text
        // with the very letters the line drawing set would steal.
        assert_eq!(
            drawn(b"\x1b(0\x1b[38;5;10mq\x1b]2;aqqb\x07q"),
            "\u{1b}(0\u{1b}[38;5;10m─\u{1b}]2;aqqb\u{07}─"
        );
    }

    #[test]
    fn shift_out_brings_in_the_right_hand_set() {
        assert_eq!(drawn(b"\x1b)0\x0eqq\x0fqq"), "\u{1b})0\u{0e}──\u{0f}qq");
    }

    #[test]
    fn a_reset_forgets_the_set() {
        assert_eq!(drawn(b"\x1b(0q\x1bcq"), "\u{1b}(0─\u{1b}cq");
    }

    #[test]
    fn utf8_passes_untouched() {
        let text = "中文 ✓";
        assert_eq!(drawn(b"\x1b(0"), "\u{1b}(0");
        assert_eq!(drawn(text.as_bytes()), text);
    }

    #[test]
    fn a_terminator_at_the_payload_limit_is_not_counted_as_payload() {
        let mut input = b"\x1b]".to_vec();
        input.extend(std::iter::repeat(b'a').take(MAX_STRING_BYTES));
        input.extend_from_slice(b"\x1b\\Z");
        let out = CharsetFilter::default().translate(&input).into_owned();
        assert_eq!(out, input, "the 7-bit ST at the limit was miscounted");
    }

    #[test]
    fn an_unclosed_osc_is_terminated_at_the_limit() {
        let mut filter = CharsetFilter::default();
        let mut input = b"\x1b]0;".to_vec();
        input.extend(std::iter::repeat(b'a').take(MAX_STRING_BYTES + 4096));
        let out = filter.translate(&input).into_owned();
        let st = out
            .windows(2)
            .position(|w| w == b"\x1b\\")
            .expect("no synthetic ST was emitted");
        assert!(
            st <= MAX_STRING_BYTES + 16,
            "the synthetic ST arrived too late: {st}"
        );
        // The next chunk is ordinary output, not still inside the OSC.
        assert_eq!(filter.translate(b"after\r\n").as_ref(), b"after\r\n");
    }

    #[test]
    fn eight_bit_st_ends_an_osc_without_entering_vte_buffering() {
        let mut filter = CharsetFilter::default();
        let out = filter.translate(b"\x1b]0;title\x9cafter").into_owned();
        assert!(out.windows(2).any(|w| w == b"\x1b\\"));
        assert!(!out.contains(&TERMINATOR), "raw 0x9C was passed to vte");
        assert_eq!(filter.translate(b"ok").as_ref(), b"ok");
    }

    #[test]
    fn sos_strings_cannot_swallow_the_screen_forever() {
        let mut filter = CharsetFilter::default();
        let mut input = b"\x1bX".to_vec();
        input.extend(std::iter::repeat(b'x').take(MAX_STRING_BYTES + 1));
        let out = filter.translate(&input).into_owned();
        assert!(out.windows(2).any(|w| w == b"\x1b\\"));
        assert_eq!(filter.translate(b"visible").as_ref(), b"visible");
    }
}
