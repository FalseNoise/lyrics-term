//! Text helpers: cleaning untrusted text, measuring it in terminal cells,
//! truncating and wrapping.

use unicode_width::UnicodeWidthChar;

pub const MAX_LINE_CHARS: usize = 400;
pub const MAX_META_CHARS: usize = 300;

/// Format characters (general category Cf): bidi controls, zero-width marks,
/// soft hyphen, tag characters, ... None of them may reach the screen.
fn is_format(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2
        | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F
        | 0xFEFF | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F
        | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

/// Skips one escape sequence starting at chars[i] (an ESC or an 8-bit C1
/// introducer) and returns the index after it: CSI, OSC and the DCS/SOS/PM/APC
/// strings with their terminators, or a two-character ESC x.
fn skip_escape(chars: &[char], i: usize) -> usize {
    let n = chars.len();
    let c = chars[i];
    let (kind, mut j) = if c == '\x1b' {
        match chars.get(i + 1) {
            Some('[') => ('[', i + 2),
            Some(']') | Some('P') | Some('X') | Some('^') | Some('_') => (']', i + 2),
            Some(&d) if (' '..='~').contains(&d) => return i + 2,
            _ => return i + 1,
        }
    } else if c == '\u{9b}' {
        ('[', i + 1)
    } else {
        (']', i + 1) // 0x90 0x98 0x9d 0x9e 0x9f
    };
    if kind == '[' {
        // parameters 0x30-0x3F, intermediates 0x20-0x2F, one final 0x40-0x7E
        while j < n && ('0'..='?').contains(&chars[j]) {
            j += 1;
        }
        while j < n && (' '..='/').contains(&chars[j]) {
            j += 1;
        }
        if j < n && ('@'..='~').contains(&chars[j]) {
            j += 1;
        }
        return j;
    }
    // string: up to BEL, ST (ESC \ or 0x9c), or 4096 characters
    let end = (j + 4096).min(n);
    while j < end {
        match chars[j] {
            '\x07' | '\u{9c}' => return j + 1,
            '\x1b' => return if chars.get(j + 1) == Some(&'\\') { j + 2 } else { j },
            _ => j += 1,
        }
    }
    j
}

/// Text that is safe to print: whole escape sequences are removed, then any
/// other control or format character (C0/C1, DEL, bidi overrides, zero-width
/// marks, surrogates can't exist in Rust strings); tabs and line/paragraph
/// separators become spaces; cut to `limit` characters. Stops lyrics or a
/// track title from driving the terminal (title, clipboard via OSC 52, ...).
pub fn clean_text(s: &str, limit: usize) -> String {
    let chars: Vec<char> = s.chars().take(limit.saturating_mul(4)).collect();
    let mut out = String::new();
    let mut kept = 0;
    let mut i = 0;
    while i < chars.len() && kept < limit {
        let c = chars[i];
        if c == '\x1b' || matches!(c as u32, 0x90 | 0x98 | 0x9b | 0x9d | 0x9e | 0x9f) {
            i = skip_escape(&chars, i);
            continue;
        }
        i += 1;
        if c == '\t' || c == '\u{2028}' || c == '\u{2029}' {
            out.push(' ');
        } else if c.is_control() || is_format(c) {
            continue;
        } else {
            out.push(c);
        }
        kept += 1;
    }
    out
}

/// Terminal cells one character takes.
pub fn cell_width(c: char) -> usize {
    c.width().unwrap_or(0)
}

pub fn text_width(s: &str) -> usize {
    s.chars().map(cell_width).sum()
}

pub fn truncate(s: &str, width: usize) -> String {
    if text_width(s) <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = cell_width(c);
        if w + cw + 1 > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// Wraps on spaces, splitting overlong words (CJK) by cells. Returns rows as
/// (start, end) char index ranges, so per-character timing still lines up.
pub fn wrap(text: &[char], width: usize) -> Vec<(usize, usize)> {
    let n = text.len();
    let mut rows = Vec::new();
    let mut start = 0;
    while start < n {
        while start < n && text[start] == ' ' {
            start += 1;
        }
        if start >= n {
            break;
        }
        let (mut w, mut i, mut last_space) = (0usize, start, None);
        while i < n {
            let cw = cell_width(text[i]);
            if w + cw > width {
                break;
            }
            if text[i] == ' ' {
                last_space = Some(i);
            }
            w += cw;
            i += 1;
        }
        let end = if i >= n {
            n
        } else if let Some(ls) = last_space.filter(|&ls| ls > start) {
            ls
        } else {
            i.max(start + 1)
        };
        let mut stop = end;
        while stop > start && text[stop - 1] == ' ' {
            stop -= 1;
        }
        rows.push((start, stop));
        start = end;
    }
    if rows.is_empty() {
        rows.push((0, 0));
    }
    rows
}

/// A JSON value as a finite number (bools and strings aren't numbers).
pub fn json_num(v: Option<&serde_json::Value>) -> Option<f64> {
    v.and_then(|v| v.as_f64()).filter(|f| f.is_finite())
}

/// Lower-cases like Python's str.lower() for the cache key (same keys as the
/// Python version, so its cache and sync offsets keep working).
pub fn lower(s: &str) -> String {
    s.to_lowercase()
}
