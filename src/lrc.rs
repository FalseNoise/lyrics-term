//! LRC lyrics: plain, line-timed and word-timed ("enhanced") lyrics, parsed
//! into lines with per-character timings.

use crate::text::{clean_text, MAX_LINE_CHARS};

pub const MAX_LYRICS_BYTES: usize = 512 * 1024;
pub const MAX_LINES: usize = 3000;
const MAX_STAMPS_PER_LINE: usize = 64;

fn clamp(x: f64, lo: f64, hi: f64) -> f64 {
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

#[derive(Clone, Debug)]
pub struct Line {
    pub t: f64,
    pub text: Vec<char>,
    pub end: f64,
    /// per-character start times
    pub char_times: Vec<f64>,
    /// per-character: when its word stops being sung
    pub word_ends: Vec<f64>,
    words: Option<Vec<(f64, String)>>,
}

impl Line {
    fn new(t: f64, text: &str, words: Option<Vec<(f64, String)>>) -> Line {
        Line { t, text: text.chars().collect(), end: 0.0, char_times: vec![], word_ends: vec![], words }
    }

    fn resolve(&mut self, end: f64) {
        self.end = end;
        let n = self.text.len();
        if let Some(words) = self.words.as_ref().filter(|w| !w.is_empty()) {
            let (mut out, mut ends) = (Vec::with_capacity(n), Vec::with_capacity(n));
            for (i, (wt, wtext)) in words.iter().enumerate() {
                let wchars: Vec<char> = wtext.chars().collect();
                let nxt = words.get(i + 1).map(|w| w.0);
                let visible = {
                    let v = wtext.trim_end().chars().count();
                    if v == 0 { 1 } else { v }
                } as f64;
                // A word lasts until the next one starts, but a held last word
                // shouldn't drag its fill across a long instrumental.
                let held = nxt.unwrap_or_else(|| end.min(wt + 0.25 * visible + 0.4)) - wt;
                let dur = clamp(held, 0.05, 0.12 * visible + 0.6);
                for j in 0..wchars.len() {
                    out.push(wt + dur * (j as f64).min(visible) / visible);
                    ends.push(wt + clamp(held, 0.05, 2.5));
                }
            }
            let last_o = out.last().copied().unwrap_or(self.t);
            let last_e = ends.last().copied().unwrap_or(self.t);
            out.resize(n.max(out.len()), last_o);
            ends.resize(n.max(ends.len()), last_e);
            out.truncate(n);
            ends.truncate(n);
            self.char_times = out;
            self.word_ends = ends;
        } else {
            let span = (end - self.t - 0.2).max(0.4).min((n as f64 * 0.07).max(1.0));
            let nn = n.max(1) as f64;
            self.char_times = (0..n).map(|i| self.t + span * i as f64 / nn).collect();
            // estimated words end where the next one starts
            self.word_ends = vec![0.0; n];
            let mut word_end = end.min(self.t + span + 0.4);
            for k in (0..n).rev() {
                if self.text[k] == ' ' {
                    word_end = self.char_times[(k + 1).min(n - 1)];
                }
                self.word_ends[k] = word_end;
            }
        }
        self.words = None;
    }
}

#[derive(Clone, Debug)]
pub struct Lyrics {
    pub lines: Vec<Line>,
    pub synced: bool,
    pub source: String,
    pub instrumental: bool,
}

fn digits(c: &[char], mut i: usize, lo: usize, hi: usize) -> Option<(usize, usize)> {
    let s = i;
    while i < c.len() && c[i].is_ascii_digit() && i - s < hi {
        i += 1;
    }
    if i - s < lo || (i < c.len() && c[i].is_ascii_digit()) {
        return None;
    }
    Some((s, i))
}

fn num(c: &[char], r: (usize, usize)) -> f64 {
    c[r.0..r.1].iter().collect::<String>().parse::<f64>().unwrap_or(0.0)
}

/// A time tag `<open>m:ss[.xx]<close>` at c[i]: (seconds, index after it).
/// Digit runs are bounded, like the Python version's regexes.
fn time_tag(c: &[char], i: usize, open: char, close: char) -> Option<(f64, usize)> {
    if c.get(i) != Some(&open) {
        return None;
    }
    let m = digits(c, i + 1, 1, 5)?;
    if c.get(m.1) != Some(&':') {
        return None;
    }
    let s = digits(c, m.1 + 1, 1, 2)?;
    let mut j = s.1;
    let mut frac = 0.0;
    if matches!(c.get(j), Some('.') | Some(':')) {
        if let Some(f) = digits(c, j + 1, 1, 6) {
            let fs: String = c[f.0..f.1].iter().collect();
            frac = format!("0.{fs}").parse::<f64>().unwrap_or(0.0);
            j = f.1;
        }
    }
    if c.get(j) != Some(&close) {
        return None;
    }
    Some((num(c, m) * 60.0 + num(c, s) + frac, j + 1))
}

fn offset_tag(raw: &str) -> f64 {
    // [offset: +-digits{1,9}] anywhere, case-insensitive; the first one wins
    let low = raw.to_ascii_lowercase();
    let mut from = 0;
    while let Some(p) = low[from..].find("[offset:") {
        let start = from + p + 8;
        let rest: Vec<char> = low[start..].chars().take(32).collect();
        let mut i = 0;
        while i < rest.len() && rest[i].is_whitespace() {
            i += 1;
        }
        let neg = rest.get(i) == Some(&'-');
        if matches!(rest.get(i), Some('+') | Some('-')) {
            i += 1;
        }
        if let Some(d) = digits(&rest, i, 1, 9) {
            if rest.get(d.1) == Some(&']') {
                let v = num(&rest, d) / 1000.0;
                return if neg { -v } else { v };
            }
        }
        from = start;
    }
    0.0
}

/// `[tag:...]` metadata lines like [ar:Artist].
fn is_meta_line(s: &str) -> bool {
    let s = s.trim();
    let c: Vec<char> = s.chars().collect();
    if c.len() < 3 || c[0] != '[' || *c.last().unwrap() != ']' {
        return false;
    }
    let mut i = 1;
    while i < c.len() && c[i].is_ascii_alphabetic() {
        i += 1;
    }
    i > 1 && c.get(i) == Some(&':')
}

/// Collapses runs of whitespace across word boundaries, like " ".join(s.split()).
fn collapse_words(words: Vec<(f64, String)>) -> Vec<(f64, String)> {
    let mut out: Vec<(f64, String)> = Vec::new();
    let mut prev_space = true; // also strips leading space
    for (wt, w) in words {
        let mut buf = String::new();
        for ch in w.chars() {
            if ch.is_whitespace() {
                if !prev_space {
                    buf.push(' ');
                }
                prev_space = true;
            } else {
                buf.push(ch);
                prev_space = false;
            }
        }
        if !buf.is_empty() {
            out.push((wt, buf));
        }
    }
    while let Some(last) = out.last_mut() {
        if !last.1.ends_with(' ') {
            break;
        }
        last.1 = last.1.trim_end().to_string();
        if last.1.is_empty() {
            out.pop();
        } else {
            break;
        }
    }
    out
}

/// Splits lines like Python's str.splitlines(): \n, \r\n, \r, \v, \f,
/// \x1c-\x1e, NEL and the Unicode line / paragraph separators.
pub fn split_lines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&s[start..i]);
            let mut next = i + c.len_utf8();
            if c == '\r' {
                if let Some(&(j, '\n')) = it.peek() {
                    it.next();
                    next = j + 1;
                }
            }
            start = next;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

fn squash_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

impl Lyrics {
    pub fn parse(raw: &str, source: &str, duration: Option<f64>) -> Option<Lyrics> {
        if raw.is_empty() {
            return None;
        }
        let raw = if raw.len() > MAX_LYRICS_BYTES {
            let mut e = MAX_LYRICS_BYTES;
            while !raw.is_char_boundary(e) {
                e -= 1;
            }
            &raw[..e]
        } else {
            raw
        };
        let duration = duration.filter(|d| d.is_finite() && *d > 0.0).map(|d| d.min(86400.0));
        let offset = offset_tag(raw);
        let mut timed: Vec<Line> = Vec::new();
        let mut plain: Vec<String> = Vec::new();
        for rawline in split_lines(raw) {
            if timed.len() + plain.len() >= MAX_LINES {
                break;
            }
            // cleaned before parsing: escapes and control characters never
            // reach the screen, and tags still parse (they're plain ASCII)
            let line = clean_text(rawline, MAX_LINE_CHARS * 4);
            let c: Vec<char> = line.chars().collect();
            // every [m:ss.xx] tag anywhere in the line, removed from the body
            let mut stamps = Vec::new();
            let mut body: Vec<char> = Vec::with_capacity(c.len());
            let mut i = 0;
            while i < c.len() {
                if let Some((t, j)) = time_tag(&c, i, '[', ']') {
                    if stamps.len() < MAX_STAMPS_PER_LINE {
                        stamps.push(t);
                    }
                    i = j;
                } else {
                    body.push(c[i]);
                    i += 1;
                }
            }
            if !stamps.is_empty() {
                // word tags <m:ss.xx> split the body into timed words
                let mut parts: Vec<(Option<f64>, String)> = vec![(None, String::new())];
                let mut has_words = false;
                let mut i = 0;
                while i < body.len() {
                    if let Some((t, j)) = time_tag(&body, i, '<', '>') {
                        parts.push((Some(t - offset), String::new()));
                        has_words = true;
                        i = j;
                    } else {
                        parts.last_mut().unwrap().1.push(body[i]);
                        i += 1;
                    }
                }
                let (text, words) = if has_words {
                    let lead = parts.remove(0).1;
                    let mut words: Vec<(f64, String)> = parts.into_iter().map(|(t, w)| (t.unwrap(), w)).collect();
                    if !lead.is_empty() {
                        if let Some(first) = words.first_mut() {
                            first.1 = lead + &first.1;
                        }
                    }
                    let mut words = collapse_words(words);
                    // cut overlong lines word by word
                    let mut kept = Vec::new();
                    let mut n = 0;
                    for (wt, w) in words.drain(..) {
                        let wl = w.chars().count();
                        if n + wl > MAX_LINE_CHARS {
                            if kept.is_empty() {
                                kept.push((wt, cut(&w, MAX_LINE_CHARS)));
                            }
                            break;
                        }
                        n += wl;
                        kept.push((wt, w));
                    }
                    let text: String = kept.iter().map(|(_, w)| w.as_str()).collect();
                    (text, if kept.is_empty() { None } else { Some(kept) })
                } else {
                    let b: String = body.iter().collect();
                    (cut(&squash_spaces(&b), MAX_LINE_CHARS), None)
                };
                for t in stamps {
                    timed.push(Line::new(t - offset, &text, words.clone()));
                }
            } else if !is_meta_line(&line) {
                plain.push(cut(&squash_spaces(&line), MAX_LINE_CHARS));
            }
        }
        if !timed.is_empty() {
            timed.truncate(MAX_LINES);
            timed.sort_by(|a, b| a.t.total_cmp(&b.t));
            let n = timed.len();
            for i in 0..n {
                let nxt = if i + 1 < n { timed[i + 1].t } else { duration.unwrap_or(timed[i].t + 8.0) };
                let t = timed[i].t;
                timed[i].resolve(nxt.max(t + 0.5));
            }
            return Some(Lyrics { lines: timed, synced: true, source: source.into(), instrumental: false });
        }
        while plain.first().is_some_and(|l| l.is_empty()) {
            plain.remove(0);
        }
        while plain.last().is_some_and(|l| l.is_empty()) {
            plain.pop();
        }
        if plain.is_empty() {
            return None;
        }
        let lines = plain
            .iter()
            .map(|t| {
                let mut l = Line::new(0.0, t, None);
                l.resolve(0.0);
                l
            })
            .collect();
        Some(Lyrics { lines, synced: false, source: source.into(), instrumental: false })
    }

    pub fn instrumental(source: &str) -> Lyrics {
        Lyrics { lines: vec![], synced: false, source: source.into(), instrumental: true }
    }
}
