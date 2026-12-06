//! Small helpers shared by the engine, the UI and the command line tools.

use std::path::Path;

/// `1.5 KiB`-style byte counts, as shown in the file browsers.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 100.0 {
        format!("{:.0} {}", value, UNITS[unit])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

/// `12.3 MiB/s`.
pub fn human_rate(bytes_per_sec: f64) -> String {
    format!("{}/s", human_size(bytes_per_sec.max(0.0) as u64))
}

/// Seconds -> `1h 02m 03s`, used by the transfer queue.
pub fn human_duration(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "--:--".into();
    }
    let secs = secs.round() as u64;
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Seconds -> `150d 04h`, the shape the status bar uses.
pub fn human_uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, (secs % 86400) / 3600, (secs % 3600) / 60);
    if d > 0 {
        format!("{d}d {h:02}h")
    } else if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m")
    }
}

/// Epoch seconds -> `2026-10-10 13:24`.
pub fn human_time(unix: i64) -> String {
    if unix <= 0 {
        return String::new();
    }
    let ts = chrono::DateTime::from_timestamp(unix, 0);
    match ts {
        Some(ts) => ts
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
        None => String::new(),
    }
}

/// A moment as `10:03:35` on this machine's clock.
///
/// The clock gutter and the stamped export both use this, so a line shows the
/// same time whether it is read on screen or in the file. `chrono::Local` is
/// the one source of truth: it knows the DST rules and the half-hour offsets,
/// and it works the same on Windows and on Kylin. Reading the offset from
/// `date +%z` - which the two previous copies of this did, one of them dropping
/// the minutes and both returning UTC off unix - made the gutter and the
/// exported file disagree on any machine outside a whole-hour zone.
pub fn clock_time(at: std::time::SystemTime) -> String {
    let secs = at
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    match chrono::DateTime::from_timestamp(secs, 0) {
        Some(ts) => ts.with_timezone(&chrono::Local).format("%H:%M:%S").to_string(),
        None => String::new(),
    }
}

/// POSIX path join that tolerates trailing slashes and `~`.
pub fn remote_join(dir: &str, name: &str) -> String {
    if dir == "/" || dir.is_empty() {
        return format!("/{name}").replace("//", "/");
    }
    let dir = dir.trim_end_matches('/');
    format!("{dir}/{name}")
}

/// Parent of a POSIX path (`/var/log` -> `/var`, `/` -> `/`).
pub fn remote_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".into();
    }
    match trimmed.rfind('/') {
        Some(0) => "/".into(),
        Some(idx) => trimmed[..idx].to_string(),
        None => ".".into(),
    }
}

/// Last component of a POSIX path.
pub fn remote_file_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(idx) => trimmed[idx + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

/// Normalise `a/./b/../c` (POSIX, no symlink resolution).
pub fn remote_clean(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// True when the character belongs to a "word" for double-click selection.
pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\')
}

/// Windows-safe file name (used when saving a remote file locally).
pub fn sanitize_file_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        out.push(match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            other => other,
        });
    }
    let out = out.trim_matches(|c| c == ' ' || c == '.').to_string();
    if out.is_empty() {
        "download".into()
    } else {
        out
    }
}

/// Quote one word for a POSIX shell, so a file name stays a file name.
pub fn shell_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// Unique sibling path for downloads (`file.txt` -> `file (1).txt`).
pub fn unique_local_path(path: &Path) -> std::path::PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    for i in 1..1000 {
        let candidate = parent.join(format!("{stem} ({i}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    // A thousand siblings is pathological, but returning the original name
    // here would silently overwrite it. A random suffix is still unique; the
    // download itself also commits with no-clobber.
    parent.join(format!(
        "{stem}-{}{ext}",
        uuid::Uuid::new_v4().simple()
    ))
}

/// Truncate a string on a character boundary with an ellipsis.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// Truncate to a pixel width using a real measurement.
///
/// `measure` reports how wide a string would be drawn, so this needs no
/// assumption about the font at all - which is the only way to get it right
/// for a proportional face mixing Chinese and Latin. The result keeps the
/// longest prefix that fits plus an ellipsis.
pub fn truncate_to_width(s: &str, width: f32, measure: &dyn Fn(&str) -> f32) -> String {
    if s.is_empty() || width <= 0.0 {
        // Nothing fits, but an ellipsis still says "there is more".
        return if s.is_empty() { String::new() } else { "\u{2026}".to_string() };
    }
    if measure(s) <= width {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    // Binary search the longest prefix that fits with the ellipsis appended.
    let mut low = 0usize;
    let mut high = chars.len();
    while low < high {
        let mid = (low + high + 1) / 2;
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('\u{2026}');
        if measure(&candidate) <= width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    if low == 0 {
        return "\u{2026}".to_string();
    }
    let mut out: String = chars[..low].iter().collect();
    out.push('\u{2026}');
    out
}

/// Truncate to an approximate pixel width, counting a wide (CJK, fullwidth)
/// character as two of an ASCII one.
///
/// Prefer [`truncate_to_width`] when a real measurement is available: this one
/// assumes a fixed advance, which a proportional font does not have.
pub fn truncate_width(s: &str, width: f32, per_ascii: f32) -> String {
    if s.is_empty() {
        return String::new();
    }
    let mut used = 0.0f32;
    let mut out = String::new();
    for ch in s.chars() {
        let cells = if is_wide(ch) { 2.0 } else { 1.0 };
        if used + cells * per_ascii > width {
            // Nothing fits, but an ellipsis alone still says "there is more".
            if out.is_empty() {
                return "\u{2026}".to_string();
            }
            out.push('\u{2026}');
            return out;
        }
        used += cells * per_ascii;
        out.push(ch);
    }
    out
}

/// Roughly half the characters that occupy two terminal cells.
///
/// Only used for measuring text, so the exact Unicode East Asian Width tables
/// are overkill: this covers the CJK, Hangul and fullwidth ranges a desktop
/// session actually shows.
pub fn is_wide(ch: char) -> bool {
    matches!(ch as u32,
        0x1100..=0x115F        // Hangul Jamo
        | 0x2E80..=0x303E      // CJK radicals, punctuation
        | 0x3041..=0x33FF      // Hiragana, Katakana, CJK compatibility
        | 0x3400..=0x4DBF      // CJK extension A
        | 0x4E00..=0x9FFF      // CJK unified
        | 0xA000..=0xA4CF      // Yi
        | 0xAC00..=0xD7A3      // Hangul syllables
        | 0xF900..=0xFAFF      // CJK compatibility ideographs
        | 0xFE30..=0xFE6F      // CJK compatibility forms
        | 0xFF00..=0xFF60      // Fullwidth forms
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F    // emoji
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x2FFFD
        | 0x30000..=0x3FFFD)
}

/// Case-insensitive substring match used by the session search box.
pub fn fuzzy_match(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name is cut to the room it has, and a Chinese name is cut sooner than
    /// an English one of the same character count: the sidebar draws both, and
    /// measuring them the same way ran the note on top of the name.
    #[test]
    fn a_name_is_cut_to_fit_the_room_it_has() {
        // Wide characters count double, so this fits in half the room.
        let room = 60.0;
        let ascii = truncate_width("abcdefghij", room, 6.5);
        let wide = truncate_width("中文中文中文", room, 6.5);
        assert!(ascii.chars().count() > wide.chars().count());
        assert!(wide.ends_with('\u{2026}'), "a cut name says so");
        // Something that fits is returned untouched.
        assert_eq!(truncate_width("ls", room, 6.5), "ls");
        assert_eq!(truncate_width("", room, 6.5), "");
        // No room at all still says there is more rather than vanishing.
        assert_eq!(truncate_width("anything", 0.0, 6.5), "\u{2026}");
    }

    /// The real measurement version: a fake font of 10 px per character, with
    /// CJK at 20, has to produce the same answer the painter would.
    #[test]
    fn a_measured_cut_never_exceeds_the_width_it_was_given() {
        let measure = |s: &str| -> f32 {
            s.chars()
                .map(|ch| if is_wide(ch) { 20.0 } else { 10.0 })
                .sum()
        };
        for width in [0.0f32, 10.0, 25.0, 55.0, 100.0, 250.0] {
            for text in ["myterm", "生产环境服务器", "prod-01.example.com:2222", ""] {
                let out = truncate_to_width(text, width, &measure);
                if text.is_empty() {
                    assert!(out.is_empty());
                    continue;
                }
                // The result always fits, except the single-ellipsis fallback
                // when even that has no room.
                if out != "\u{2026}" || width >= 10.0 {
                    assert!(
                        measure(&out) <= width.max(10.0),
                        "{text:?} at {width}: {out:?} is too wide"
                    );
                }
                // And it is a prefix of the original, so nothing is invented.
                assert!(
                    text.starts_with(out.trim_end_matches('\u{2026}')),
                    "{text:?} at {width}: {out:?} is not a prefix"
                );
            }
        }
        // A string that already fits comes back whole.
        assert_eq!(truncate_to_width("abc", 100.0, &measure), "abc");
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2.0 KiB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MiB");
    }

    #[test]
    fn remote_paths() {
        assert_eq!(remote_join("/var", "log"), "/var/log");
        assert_eq!(remote_join("/var/", "log"), "/var/log");
        assert_eq!(remote_join("/", "etc"), "/etc");
        assert_eq!(remote_parent("/var/log"), "/var");
        assert_eq!(remote_parent("/"), "/");
        assert_eq!(remote_file_name("/var/log/a.txt"), "a.txt");
        assert_eq!(remote_clean("/a/./b/../c"), "/a/c");
        assert_eq!(remote_clean("/../etc"), "/etc");
    }

    #[test]
    fn a_download_name_never_overwrites_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("report.txt");
        std::fs::write(&first, b"one").unwrap();
        let second = unique_local_path(&first);
        assert_eq!(second.file_name().and_then(|n| n.to_str()), Some("report (1).txt"));
    }

    #[test]
    fn shell_words_are_quoted() {
        assert_eq!(shell_quote("a.txt"), "'a.txt'");
        assert_eq!(shell_quote("two words"), "'two words'");
        // An embedded quote closes, is escaped, then reopens: 'it'\''s'
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(rm -rf /)"), r"'$(rm -rf /)'");
    }
}
