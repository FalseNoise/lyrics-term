//! `lyrics --line`: no screen, just the current lyric line on stdout each
//! time it changes, for status bars (`--json` prints Waybar-style objects).

use std::io::Write;
use std::sync::mpsc::channel;
use std::time::Duration;

use serde_json::json;

use crate::app::{load_offsets, offsets_file, App};
use crate::lrc::Lyrics;
use crate::player::{PlayerWatch, Track};
use crate::settings::Settings;
use crate::sources::{find_lyrics, track_key};
use crate::text::{clean_text, truncate};

const MAX_OUT: usize = 200; // cells; a status bar has no room for more

/// The line to show now ("" when there's nothing to sing).
pub fn current_line(lyr: Option<&Lyrics>, pos: f64) -> String {
    let Some(l) = lyr else { return String::new() };
    if !l.synced || l.lines.is_empty() {
        return String::new();
    }
    let i = App::active_index(&l.lines, pos);
    if i < 0 {
        return String::new();
    }
    let text: String = l.lines[i as usize].text.iter().collect();
    truncate(&clean_text(&text, MAX_OUT * 2), MAX_OUT)
}

pub fn format(text: &str, track: Option<&Track>, synced: Option<bool>, as_json: bool) -> String {
    if !as_json {
        return text.to_string();
    }
    let tip = track.map(|t| if t.artist.is_empty() { t.title.clone() } else { format!("{} - {}", t.artist, t.title) });
    let class = match synced {
        Some(true) => "synced",
        Some(false) => "unsynced",
        None => "none",
    };
    json!({"text": text, "tooltip": tip.unwrap_or_default(), "class": class}).to_string()
}

pub fn run(prefer: Option<String>, as_json: bool) {
    // a closed pipe (the bar restarted) ends us quietly instead of a panic
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let settings = Settings::load();
    let mut watch = PlayerWatch::new(prefer);
    watch.wait_first(Duration::from_secs(1));
    let (tx, rx) = channel::<(u64, Option<Lyrics>)>();
    let mut gen = 0u64;
    let mut lyrics: Option<Lyrics> = None;
    let mut offset = 0.0;
    let mut tid = None;
    let mut last: Option<String> = None;
    let mut out = std::io::stdout();
    loop {
        watch.poll();
        let now_id = watch.track.as_ref().map(Track::id);
        if now_id != tid {
            tid = now_id;
            gen += 1;
            lyrics = None;
            if let Some(t) = watch.track.clone() {
                offset = load_offsets(&offsets_file()).get(&track_key(&t)).copied().unwrap_or(0.0);
                let (tx, g, extra) = (tx.clone(), gen, settings.extra_sources);
                let _ = std::thread::Builder::new().name("fetch".into()).spawn(move || {
                    let found = std::panic::catch_unwind(|| find_lyrics(&t, false, extra).0).ok().flatten();
                    let _ = tx.send((g, found));
                });
            }
        }
        while let Ok((g, l)) = rx.try_recv() {
            if g == gen {
                lyrics = l;
            }
        }
        let text = current_line(lyrics.as_ref(), watch.position() + offset);
        let synced = lyrics.as_ref().map(|l| l.synced);
        let line = format(&text, watch.track.as_ref(), synced, as_json);
        if last.as_ref() != Some(&line) {
            if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
                return;
            }
            last = Some(line);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
