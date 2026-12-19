//! Genius (genius.com) as a lyrics source: plain lyrics, no timing.
//!
//! Genius's API gives no lyrics, so the song is found with its public search
//! and the lyrics are read out of the song page's HTML. The page is size-capped
//! and read by a small linear-time scanner that only keeps text inside the
//! `data-lyrics-container` blocks; if Genius changes its pages this finds
//! nothing rather than anything wrong. Results must match the artist and
//! title, so translations and covers aren't picked up.

use serde_json::Value;

use crate::lrc::MAX_LYRICS_BYTES;
use crate::player::Track;
use crate::sources::{clean_title, http_get, http_json, urlencode, HttpError};

pub const GENIUS_API: &str = "https://genius.com/api";
pub const GENIUS_PAGES: &str = "https://genius.com/";
const MAX_PAGE: usize = 4 * 1024 * 1024;

/// Lowercase letters and digits only, for loose name matching.
pub fn norm(s: &str) -> String {
    s.chars().flat_map(char::to_lowercase).filter(|c| c.is_alphanumeric()).collect()
}

fn artists(s: &str) -> Vec<String> {
    s.split([',', '&', '/'])
        .flat_map(|p| p.split(" feat. "))
        .flat_map(|p| p.split(" x "))
        .map(|a| {
            let a = a.trim();
            let a = a.strip_prefix("The ").or_else(|| a.strip_prefix("the ")).unwrap_or(a);
            norm(a.strip_suffix(" - Topic").unwrap_or(a))
        })
        .filter(|a| !a.is_empty())
        .collect()
}

/// Does a search hit (artist, title) belong to this track?
pub fn matches(track: &Track, hit_artist: &str, hit_title: &str) -> bool {
    let want_t = norm(&clean_title(&track.title));
    let got_t = norm(&clean_title(hit_title));
    if want_t.is_empty() || got_t.is_empty() {
        return false;
    }
    let title_ok = want_t == got_t || (want_t.len() >= 4 && got_t.starts_with(&want_t)) || (got_t.len() >= 4 && want_t.starts_with(&got_t));
    let mine = artists(&track.artist);
    let theirs = artists(hit_artist);
    // the same name (any one of several artists), not just a shared word:
    // "Band" must not match "Other Band"
    let artist_ok = mine.is_empty() || mine.iter().any(|a| theirs.contains(a));
    title_ok && artist_ok
}

/// The song page URL for a track, from Genius search.
pub fn search(track: &Track, api: &str, pages: &str) -> Result<Option<String>, HttpError> {
    let q = format!("{} {}", track.artist.split(", ").next().unwrap_or(""), clean_title(&track.title));
    let v = http_json(&format!("{api}/search/song?{}", urlencode(&[("q", q.trim()), ("per_page", "10")])), 2)?;
    let hits = v
        .as_ref()
        .and_then(|v| v.get("response"))
        .and_then(|r| r.get("sections"))
        .and_then(Value::as_array)
        .and_then(|s| s.first())
        .and_then(|s| s.get("hits"))
        .and_then(Value::as_array);
    for h in hits.into_iter().flatten().take(10) {
        let Some(r) = h.get("result") else { continue };
        let url = r.get("url").and_then(Value::as_str).unwrap_or("");
        let title = r.get("title").and_then(Value::as_str).unwrap_or("");
        let artist = r.get("primary_artist").and_then(|a| a.get("name")).and_then(Value::as_str).unwrap_or("");
        let complete = r.get("lyrics_state").and_then(Value::as_str).is_none_or(|s| s == "complete");
        // only Genius's own song pages, nothing a search answer points elsewhere
        let url_ok = url.starts_with(pages) && url.ends_with("-lyrics") && url.len() < 300 && !url[pages.len()..].contains(['?', '#', '/']);
        if url_ok && complete && matches(track, artist, title) {
            return Ok(Some(url.to_string()));
        }
    }
    Ok(None)
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[..rest.len().min(12)].find(';');
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ if name.starts_with("#x") || name.starts_with("#X") => u32::from_str_radix(&name[2..], 16).ok().and_then(char::from_u32),
                _ if name.starts_with('#') => name[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            c.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Case-insensitive search for an ASCII needle, without copying the page.
fn find_ci(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&k| hay[k..k + needle.len()].eq_ignore_ascii_case(needle))
}

const VOID: [&str; 8] = ["br", "img", "input", "meta", "link", "hr", "source", "wbr"];

/// The lyrics text from a Genius song page (None if there's none).
pub fn extract(html: &str) -> Option<String> {
    let b = html.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    // depth of open elements inside a lyrics container (0 = outside), and the
    // depth at which an excluded part (contributors header etc.) started
    let mut depth = 0usize;
    let mut skip_from: Option<usize> = None;
    while i < b.len() && out.len() < MAX_LYRICS_BYTES {
        if b[i] != b'<' {
            let j = html[i..].find('<').map_or(b.len(), |k| i + k);
            if depth > 0 && skip_from.is_none() {
                out.push_str(&decode_entities(&html[i..j]));
            }
            i = j;
            continue;
        }
        if html[i..].starts_with("<!--") {
            i = html[i..].find("-->").map_or(b.len(), |k| i + k + 3);
            continue;
        }
        let Some(close) = html[i..].find('>').map(|k| i + k) else { break };
        let tag = &html[i + 1..close];
        i = close + 1;
        let closing = tag.starts_with('/');
        let name: String = tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
        if name == "script" || name == "style" {
            if !closing {
                let end = format!("</{name}");
                i = find_ci(&b[i..], end.as_bytes()).map_or(b.len(), |k| i + k);
            }
            continue;
        }
        let void = VOID.contains(&name.as_str()) || tag.ends_with('/');
        if depth == 0 {
            if !closing && !void && tag.contains("data-lyrics-container=\"true\"") {
                depth = 1;
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n'); // Genius splits lyrics into blocks mid-verse
                }
            }
            continue;
        }
        if closing {
            depth -= 1;
            if skip_from.is_some_and(|d| depth < d) {
                skip_from = None;
            }
            if depth == 0 {
                out.push('\n');
            }
        } else if void {
            if name == "br" && skip_from.is_none() {
                out.push('\n');
            }
        } else {
            depth += 1;
            if depth > 200 {
                return None; // nesting no real page has
            }
            if skip_from.is_none() && tag.contains("data-exclude-from-selection=\"true\"") {
                skip_from = Some(depth);
            }
        }
    }
    let lines: Vec<&str> = out
        .lines()
        .map(str::trim)
        // section labels like [Chorus] or [Verse 1: Name] aren't sung
        .filter(|l| !(l.starts_with('[') && l.ends_with(']')))
        .collect();
    // squash runs of blank lines into one (verse breaks)
    let mut text = String::new();
    let mut blank = true;
    for l in lines {
        if l.is_empty() {
            if !blank {
                text.push('\n');
            }
            blank = true;
        } else {
            text.push_str(l);
            text.push('\n');
            blank = false;
        }
    }
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Plain lyrics for a track from Genius, or None.
pub fn from_genius(track: &Track, api: &str, pages: &str) -> Result<Option<String>, HttpError> {
    if track.title.is_empty() {
        return Ok(None);
    }
    let Some(url) = search(track, api, pages)? else { return Ok(None) };
    let Some(page) = http_get(&url, 2, MAX_PAGE, "text/html")? else { return Ok(None) };
    Ok(extract(&String::from_utf8_lossy(&page)))
}

#[cfg(test)]
mod live {
    use crate::player::Track;

    /// LYRICS_GENIUS_PAGE=file.html cargo test --release genius_page -- --nocapture
    #[test]
    fn genius_page() {
        let Some(f) = std::env::var_os("LYRICS_GENIUS_PAGE") else { return };
        let html = std::fs::read_to_string(f).unwrap();
        let t0 = std::time::Instant::now();
        let text = super::extract(&html).expect("lyrics");
        println!("extracted {} lines in {:?}:\n{}", text.lines().count(), t0.elapsed(), text.lines().take(14).collect::<Vec<_>>().join("\n"));
    }

    /// LYRICS_GENIUS_LIVE=1 cargo test --release genius_live -- --nocapture
    #[test]
    fn genius_live() {
        if std::env::var_os("LYRICS_GENIUS_LIVE").is_none() {
            return;
        }
        for (a, t) in [("Avril Lavigne", "Sk8er Boi"), ("Geoxor", "REN"), ("Feng", "Princess"), ("The Weeknd", "Blinding Lights (Official Video)"), ("Nobody Real", "zzqx no such song")] {
            let tr = Track { title: t.into(), artist: a.into(), ..Default::default() };
            let r = super::from_genius(&tr, super::GENIUS_API, super::GENIUS_PAGES);
            match r {
                Ok(Some(text)) => println!("{a} - {t}: {} lines, first: {:?}", text.lines().count(), text.lines().next()),
                Ok(None) => println!("{a} - {t}: none"),
                Err(e) => println!("{a} - {t}: error {}", e.name()),
            }
        }
    }
}
