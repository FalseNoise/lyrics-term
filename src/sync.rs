//! Sync mode: play the song and tap a key as each line starts; the result is
//! saved as your own synced lyrics and can, on request, be shared on
//! lrclib.net (publishing there needs a small proof-of-work token).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::lrc::{Lyrics, MAX_LINES};
use crate::player::Track;
use crate::sources::{http_post_json, track_key, user_lrc_dir, write_atomic, HttpError};
use crate::text::{clean_text, MAX_LINE_CHARS};

pub struct Sync {
    pub lines: Vec<String>,
    pub stamps: Vec<f64>,
    pub track: Track,
    pub saved: bool,
    /// when `u` was pressed once (asks to press again to really publish)
    pub confirm_at: Option<f64>,
    pub uploading: bool,
}

pub enum Stamp {
    Next,
    Done,
    TooEarly,
}

/// "[mm:ss.xx]", hundredths rounded down.
pub fn fmt_ts(t: f64) -> String {
    let cs = (t.max(0.0) * 100.0) as u64;
    format!("[{:02}:{:02}.{:02}]", cs / 6000, (cs / 100) % 60, cs % 100)
}

impl Sync {
    /// The lines to time: every non-empty line of the current lyrics.
    pub fn new(lyr: &Lyrics, track: &Track) -> Option<Sync> {
        if track.title.is_empty() {
            return None;
        }
        let lines: Vec<String> = lyr
            .lines
            .iter()
            .map(|l| clean_text(&l.text.iter().collect::<String>(), MAX_LINE_CHARS).trim().to_string())
            .filter(|l| !l.is_empty())
            .take(MAX_LINES)
            .collect();
        (!lines.is_empty()).then(|| Sync { lines, stamps: vec![], track: track.clone(), saved: false, confirm_at: None, uploading: false })
    }

    /// The next line starts at `pos`.
    pub fn stamp(&mut self, pos: f64) -> Stamp {
        if self.stamps.len() >= self.lines.len() {
            return Stamp::Done;
        }
        if !pos.is_finite() || self.stamps.last().is_some_and(|&l| pos < l) {
            return Stamp::TooEarly; // seeked back past the last line: undo first
        }
        self.stamps.push(pos.max(0.0));
        if self.stamps.len() == self.lines.len() {
            Stamp::Done
        } else {
            Stamp::Next
        }
    }

    /// Takes back the last tap; returns where to play from to redo it.
    pub fn undo(&mut self) -> Option<f64> {
        let t = self.stamps.pop()?;
        Some((t - 3.0).max(0.0))
    }

    pub fn to_lrc(&self) -> String {
        let mut out = String::new();
        if !self.track.title.is_empty() {
            out += &format!("[ti:{}]\n", self.track.title.replace(['[', ']'], ""));
        }
        if !self.track.artist.is_empty() {
            out += &format!("[ar:{}]\n", self.track.artist.replace(['[', ']'], ""));
        }
        for (t, l) in self.stamps.iter().zip(&self.lines) {
            out += &format!("{}{}\n", fmt_ts(*t), l);
        }
        out
    }

    pub fn plain(&self) -> String {
        self.lines.join("\n")
    }

    /// Saves to the user lyrics folder (data, never pruned). True if saved.
    pub fn save(&mut self) -> bool {
        let path = user_lrc_dir().join(format!("{}.lrc", track_key(&self.track)));
        self.saved = write_atomic(&path, self.to_lrc().as_bytes());
        self.saved
    }
}

// --- lrclib publishing -------------------------------------------------------

fn sha256(data: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, data);
    let mut o = [0u8; 32];
    o.copy_from_slice(d.as_ref());
    o
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || s.len() > 128 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// lrclib's challenge: a nonce whose sha256(prefix + nonce) is at most the
/// target. Gives up after `max_secs`, or when `cancel` is set.
pub fn solve_challenge(prefix: &str, target_hex: &str, max_secs: u64, cancel: &AtomicBool) -> Option<u64> {
    let target = unhex(target_hex).filter(|t| t.len() == 32)?;
    if prefix.len() > 256 {
        return None;
    }
    let t0 = Instant::now();
    let mut buf = prefix.as_bytes().to_vec();
    let base = buf.len();
    for nonce in 0u64.. {
        if nonce % 65536 == 0 && (t0.elapsed() > Duration::from_secs(max_secs) || cancel.load(Ordering::Relaxed)) {
            return None;
        }
        buf.truncate(base);
        buf.extend_from_slice(nonce.to_string().as_bytes());
        if sha256(&buf).as_slice() <= target.as_slice() {
            return Some(nonce);
        }
    }
    None
}

/// Publishes to lrclib. Needs title, artist and length (lrclib matches on them).
pub fn publish(track: &Track, synced: &str, plain: &str, base: &str, cancel: &AtomicBool) -> Result<(), String> {
    if track.title.is_empty() || track.artist.is_empty() || track.length <= 0.0 {
        return Err("can't share: the player gives no title, artist or length".into());
    }
    let net = |e: HttpError| format!("couldn't reach lrclib ({})", e.name());
    let (code, body) = http_post_json(&format!("{base}/request-challenge"), &[], &json!({})).map_err(net)?;
    if code != 200 {
        return Err(format!("lrclib refused the challenge request ({code})"));
    }
    let ch: Value = serde_json::from_slice(&body).map_err(|_| "odd answer from lrclib".to_string())?;
    let (Some(prefix), Some(target)) = (ch.get("prefix").and_then(Value::as_str), ch.get("target").and_then(Value::as_str)) else {
        return Err("odd answer from lrclib".into());
    };
    let nonce = solve_challenge(prefix, target, 300, cancel).ok_or("gave up on lrclib's challenge")?;
    let token = format!("{prefix}:{nonce}");
    let payload = json!({
        "trackName": track.title,
        "artistName": track.artist,
        "albumName": track.album,
        "duration": track.length.round(),
        "plainLyrics": plain,
        "syncedLyrics": synced,
    });
    let (code, _) = http_post_json(&format!("{base}/publish"), &[("X-Publish-Token", &token)], &payload).map_err(net)?;
    match code {
        200 | 201 => Ok(()),
        400 => Err("lrclib rejected it (400)".into()),
        c => Err(format!("lrclib said {c}")),
    }
}

#[cfg(test)]
mod live {
    /// LYRICS_CHALLENGE="prefix target" cargo test --release solve_real -- --nocapture
    #[test]
    fn solve_real() {
        let Ok(v) = std::env::var("LYRICS_CHALLENGE") else { return };
        let (p, t) = v.split_once(' ').unwrap();
        let t0 = std::time::Instant::now();
        let n = super::solve_challenge(p, t, 300, &std::sync::atomic::AtomicBool::new(false));
        println!("nonce {n:?} in {:.1}s", t0.elapsed().as_secs_f64());
        assert!(n.is_some());
    }
}
