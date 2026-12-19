//! Where lyrics come from, in order: a sidecar .lrc next to the file, lyrics
//! in the file's tags, then lrclib.net (cached).

use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::lrc::{Lyrics, MAX_LYRICS_BYTES};
use crate::player::Track;
use crate::text::{json_num, lower};

pub const USER_AGENT: &str = concat!("lyrics-term/", env!("CARGO_PKG_VERSION"), " (terminal lyrics viewer)");
pub const MAX_HTTP_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CACHE_FILES: usize = 4000;
const NEGATIVE_CACHE_SECS: f64 = 24.0 * 3600.0; // retry "not found" once a day
const MAX_JSON_FILE: usize = 8 * 1024 * 1024;

pub fn cache_dir() -> PathBuf {
    match std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d).join("lyrics-term"),
        None => home().join(".cache").join("lyrics-term"),
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

// --- files -------------------------------------------------------------------

/// A regular file's bytes, at most `limit`. FIFOs, devices and directories are
/// refused (opened non-blocking, checked before reading), so a ".lrc" that is
/// really a pipe can't hang us.
pub fn read_capped_bytes(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let f = fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
    let ft = f.metadata().ok()?.file_type();
    if !ft.is_file() || ft.is_fifo() {
        return None;
    }
    let mut buf = Vec::new();
    f.take(limit as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

pub fn read_capped(path: &Path) -> Option<String> {
    read_capped_bytes(path, MAX_LYRICS_BYTES).map(|b| String::from_utf8_lossy(&b).into_owned())
}

pub fn read_json(path: &Path) -> Option<Value> {
    let b = read_capped_bytes(path, MAX_JSON_FILE)?;
    serde_json::from_slice(&b).ok() // serde_json stops at 128 levels of nesting
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Writes next to path and renames over it, so a crash or a second lyrics
/// window never leaves half a file behind. The temp file is created fresh
/// (never through an existing file or symlink). True on success.
pub fn write_atomic(path: &Path, data: &[u8]) -> bool {
    use std::io::Write;
    let Some(dir) = path.parent() else { return false };
    let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let ok = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(data))
        .is_ok()
        && fs::rename(&tmp, path).is_ok();
    if !ok {
        let _ = fs::remove_file(&tmp);
    }
    ok
}

pub fn write_json_atomic(path: &Path, data: &Value) {
    if let Ok(b) = serde_json::to_vec(data) {
        write_atomic(path, &b);
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() + 0 && i + 2 <= b.len() - 1 {
            let h = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(v) = h {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The local path of a file:// URL; None for anything else (streams,
/// spotify:track:..., remote hosts) or for paths that aren't absolute.
pub fn file_path_of(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let (host, path) = match rest.find('/') {
        Some(p) => (&rest[..p], &rest[p..]),
        None => (rest, ""),
    };
    if !(host.is_empty() || host == "localhost") {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    let path = percent_decode(path);
    if !path.starts_with('/') || path.contains('\0') {
        return None;
    }
    Some(PathBuf::from(path))
}

pub fn from_sidecar(path: &Path) -> Option<String> {
    for ext in ["lrc", "LRC"] {
        if let Some(raw) = read_capped(&path.with_extension(ext)) {
            if !raw.is_empty() {
                return Some(raw);
            }
        }
    }
    None
}

fn has_time_tag(s: &str) -> bool {
    Lyrics::parse(s, "", None).is_some_and(|l| l.synced)
}

/// Lyrics stored in the file's own tags (ID3 USLT, Vorbis LYRICS, MP4 ©lyr,
/// and any custom tag with "lyric" in its name); timed ones preferred.
pub fn from_tags(path: &Path) -> Option<String> {
    use lofty::config::ParseOptions;
    use lofty::prelude::*;
    use lofty::probe::Probe;
    use lofty::tag::ItemKey;

    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let path = path.to_path_buf();
    // a malformed file must never take the program down
    std::panic::catch_unwind(move || {
        let tagged = Probe::open(&path).ok()?.options(ParseOptions::new().read_properties(false)).read().ok()?;
        let mut best: Option<String> = None;
        for tag in tagged.tags() {
            for item in tag.items() {
                let is_lyrics = match item.key() {
                    ItemKey::Lyrics => true,
                    ItemKey::Unknown(k) => k.to_lowercase().contains("lyric"),
                    _ => false,
                };
                let Some(v) = item.value().text() else { continue };
                if !is_lyrics || v.trim().is_empty() {
                    continue;
                }
                let v: String = v.chars().take(MAX_LYRICS_BYTES).collect();
                if best.as_ref().is_none_or(|b| has_time_tag(&v) && !has_time_tag(b)) {
                    best = Some(v);
                }
            }
        }
        best
    })
    .ok()
    .flatten()
}

// --- lrclib --------------------------------------------------------------------

#[derive(Debug)]
pub enum HttpError {
    TooBig,
    Unreachable,
    Status(#[allow(dead_code)] u16),
    BadJson,
    Redirect,
}

impl HttpError {
    pub fn name(&self) -> &'static str {
        match self {
            HttpError::TooBig => "TooBig",
            HttpError::Unreachable => "OSError",
            HttpError::Status(_) => "HTTPError",
            HttpError::BadJson => "JSONDecodeError",
            HttpError::Redirect => "HTTPError",
        }
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .redirects(0) // followed by hand: https only, at most 3
        .user_agent(USER_AGENT)
        .build()
}

/// GETs a body with retries (rate limits, server hiccups, network trouble).
/// 404 is None. At most `cap` bytes; redirects are only followed to https.
pub fn http_get(url: &str, retries: usize, cap: usize, accept: &str) -> Result<Option<Vec<u8>>, HttpError> {
    let agent = agent();
    for attempt in 0..retries.max(1) {
        let mut target = url.to_string();
        let mut hops = 0;
        let outcome = loop {
            let res = agent.get(&target).set("Accept", accept).call();
            let resp = match res {
                Ok(r) => r,
                Err(ureq::Error::Status(code, r)) => {
                    if (300..400).contains(&code) {
                        r
                    } else {
                        break Err(code);
                    }
                }
                Err(ureq::Error::Transport(_)) => break Err(0),
            };
            let code = resp.status();
            if (300..400).contains(&code) {
                let loc = resp.header("location").unwrap_or("").to_string();
                if !loc.to_ascii_lowercase().starts_with("https://") || hops >= 3 {
                    return Err(HttpError::Redirect);
                }
                hops += 1;
                target = loc;
                continue;
            }
            if resp.header("content-length").and_then(|v| v.trim().parse::<u64>().ok()).is_some_and(|n| n > cap as u64) {
                return Err(HttpError::TooBig);
            }
            let mut body = Vec::new();
            if resp.into_reader().take(cap as u64 + 1).read_to_end(&mut body).is_err() {
                break Err(0);
            }
            if body.len() > cap {
                return Err(HttpError::TooBig);
            }
            return Ok(Some(body));
        };
        match outcome {
            Err(404) => return Ok(None),
            Err(0) | Err(429) | Err(500) | Err(502) | Err(503) | Err(504) => {}
            Err(code) => return Err(HttpError::Status(code)),
            Ok(()) => unreachable!(),
        }
        if attempt + 1 < retries {
            std::thread::sleep(Duration::from_secs_f64(1.5 * (attempt + 1) as f64));
        }
    }
    Err(HttpError::Unreachable)
}

/// GETs JSON (see http_get). 404 is None.
pub fn http_json(url: &str, retries: usize) -> Result<Option<Value>, HttpError> {
    match http_get(url, retries, MAX_HTTP_BYTES, "application/json")? {
        Some(body) => serde_json::from_slice(&body).map(Some).map_err(|_| HttpError::BadJson),
        None => Ok(None),
    }
}

/// POSTs JSON once (no retries: posting twice could publish twice), with
/// extra headers. Only to https, unless it's a local test server. Returns
/// the status and a capped body.
pub fn http_post_json(url: &str, headers: &[(&str, &str)], body: &Value) -> Result<(u16, Vec<u8>), HttpError> {
    if !url.starts_with("https://") && !url.starts_with("http://127.0.0.1:") {
        return Err(HttpError::Redirect);
    }
    let mut req = agent().post(url).set("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let resp = match req.send_string(&body.to_string()) {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(_)) => return Err(HttpError::Unreachable),
    };
    let code = resp.status();
    let mut out = Vec::new();
    let _ = resp.into_reader().take(64 * 1024).read_to_end(&mut out);
    Ok((code, out))
}

/// An lrclib answer with every field checked for its type.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LrcResult {
    pub synced: Option<String>,
    pub plain: Option<String>,
    pub track_name: Option<String>,
    pub artist_name: Option<String>,
    pub album_name: Option<String>,
    pub duration: Option<f64>,
    pub instrumental: bool,
}

fn str_field(m: &Map<String, Value>, k: &str) -> Option<String> {
    m.get(k).and_then(|v| v.as_str()).map(|s| {
        let mut e = s.len().min(MAX_LYRICS_BYTES);
        while !s.is_char_boundary(e) {
            e -= 1;
        }
        s[..e].to_string()
    })
}

impl LrcResult {
    /// None unless v is a JSON object; wrong-typed fields are dropped.
    pub fn from_json(v: &Value) -> Option<LrcResult> {
        let m = v.as_object()?;
        Some(LrcResult {
            synced: str_field(m, "syncedLyrics"),
            plain: str_field(m, "plainLyrics"),
            track_name: str_field(m, "trackName"),
            artist_name: str_field(m, "artistName"),
            album_name: str_field(m, "albumName"),
            duration: json_num(m.get("duration")).filter(|d| *d > 0.0),
            instrumental: m.get("instrumental") == Some(&Value::Bool(true)),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "syncedLyrics": self.synced, "plainLyrics": self.plain, "trackName": self.track_name,
            "artistName": self.artist_name, "albumName": self.album_name,
            "duration": self.duration, "instrumental": self.instrumental,
        })
    }

    fn usable(&self) -> bool {
        self.synced.as_deref().is_some_and(|s| !s.is_empty())
            || self.plain.as_deref().is_some_and(|s| !s.is_empty())
            || self.instrumental
    }
}

const NOISE_WORDS: [&str; 14] = [
    "official", "lyric", "audio", "video", "visualizer", "visualiser", "hd", "hq", "4k", "remaster",
    "explicit", "clean", "mv", "m/v",
];

/// "Song (Official Video) feat. X" -> "Song".
pub fn clean_title(t: &str) -> String {
    let c: Vec<char> = t.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(c.len());
    let mut i = 0;
    while i < c.len() {
        if c[i] == '(' || c[i] == '[' {
            let rest: String = c[i + 1..].iter().take(12).collect::<String>().to_ascii_lowercase();
            if NOISE_WORDS.iter().any(|w| rest.starts_with(w)) {
                if let Some(close) = (i + 1..c.len()).find(|&j| c[j] == ')' || c[j] == ']') {
                    while out.last().is_some_and(|ch| ch.is_whitespace()) {
                        out.pop();
                    }
                    i = close + 1;
                    continue;
                }
            }
        }
        out.push(c[i]);
        i += 1;
    }
    // \s+(ft\.?|feat\.?)\s.*$
    let mut cut = out.len();
    let mut i = 0;
    while i < out.len() {
        if out[i].is_whitespace() {
            let mut j = i;
            while j < out.len() && out[j].is_whitespace() {
                j += 1;
            }
            let word: String = out[j..].iter().take(5).collect::<String>().to_ascii_lowercase();
            let after = |n: usize| out.get(j + n).is_some_and(|c| c.is_whitespace());
            let hit = (word.starts_with("ft.") && after(3))
                || (word.starts_with("ft") && after(2))
                || (word.starts_with("feat.") && after(5))
                || (word.starts_with("feat") && after(4));
            if hit {
                cut = i;
                break;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out[..cut].iter().collect::<String>().trim().to_string()
}

/// application/x-www-form-urlencoded, like Python's urlencode.
pub fn urlencode(pairs: &[(&str, &str)]) -> String {
    fn enc(s: &str) -> String {
        let mut o = String::new();
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => o.push(b as char),
                b' ' => o.push('+'),
                _ => o.push_str(&format!("%{b:02X}")),
            }
        }
        o
    }
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// How far a search hit's length may be from the song's for its timing to
/// be trusted (lrclib's own /get allows 2 s).
pub const SYNC_DURATION_SLACK: f64 = 3.0;

pub fn from_lrclib(track: &Track, base: &str) -> Result<Option<LrcResult>, HttpError> {
    let dur = if track.length > 0.0 { Some(track.length.round_ties_even() as i64) } else { None };
    let dur_s = dur.map(|d| d.to_string());
    let ct = clean_title(&track.title);
    let mut tries: Vec<Vec<(&str, &str)>> = Vec::new();
    let params = vec![("track_name", track.title.as_str()), ("artist_name", track.artist.as_str())];
    if !track.album.is_empty() {
        let mut p = params.clone();
        p.push(("album_name", track.album.as_str()));
        tries.push(p);
    }
    tries.push(params);
    if ct != track.title {
        tries.push(vec![("track_name", ct.as_str()), ("artist_name", track.artist.as_str())]);
    }
    for mut p in tries {
        if let Some(d) = dur_s.as_deref() {
            p.push(("duration", d));
        }
        let res = http_json(&format!("{base}/get?{}", urlencode(&p)), 4)?;
        if let Some(r) = res.as_ref().and_then(LrcResult::from_json) {
            if r.usable() {
                return Ok(Some(r));
            }
        }
    }
    let first_artist = track.artist.split(", ").next().unwrap_or("").to_string();
    let both = format!("{first_artist} {ct}");
    let mut searches: Vec<Vec<(&str, &str)>> = Vec::new();
    if !track.artist.is_empty() {
        searches.push(vec![("track_name", ct.as_str()), ("artist_name", track.artist.as_str())]);
        // artist spelled differently there ("X feat. Y", "X - Topic"): free text
        searches.push(vec![("q", both.trim())]);
    } else {
        searches.push(vec![("q", ct.as_str())]);
    }
    let mut results: Vec<LrcResult> = Vec::new();
    for q in searches {
        if let Some(Value::Array(a)) = http_json(&format!("{base}/search?{}", urlencode(&q)), 4)? {
            results = a.iter().take(200).filter_map(LrcResult::from_json).collect();
            // free-text hits must still be this song
            if q[0].0 == "q" {
                results.retain(|r| {
                    let (ra, rt) = (r.artist_name.as_deref().unwrap_or(""), r.track_name.as_deref().unwrap_or(""));
                    crate::genius::matches(track, ra, rt)
                });
            }
        }
        if !results.is_empty() {
            break;
        }
    }
    // synced lines from another cut of the song (radio edit, extended
    // intro) run early or late the whole way through, so a search hit only
    // keeps its timing when its length matches this song's within a few
    // seconds; otherwise only its plain text is used
    let mut results = results;
    for r in &mut results {
        if let (Some(d), Some(rd)) = (dur, r.duration) {
            if (rd - d as f64).abs() > SYNC_DURATION_SLACK && r.plain.as_deref().is_some_and(|x| !x.trim().is_empty()) {
                r.synced = None;
            }
        }
    }
    let score = |r: &LrcResult| -> f64 {
        let mut s = 0.0;
        if r.synced.as_deref().is_some_and(|x| !x.is_empty()) {
            s += 10.0;
        } else if !r.plain.as_deref().is_some_and(|x| !x.is_empty()) {
            return -1.0;
        }
        if let (Some(d), Some(rd)) = (dur, r.duration) {
            let diff = (rd - d as f64).abs();
            if diff > 10.0 {
                return -1.0;
            }
            s += 5.0 - diff / 2.0;
        }
        if lower(r.track_name.as_deref().unwrap_or("")) == lower(&ct) {
            s += 3.0;
        }
        s
    };
    // like Python's max(): the first of equal best scores wins
    let mut best: Option<(f64, LrcResult)> = None;
    for r in results {
        let s = score(&r);
        if s >= 0.0 && best.as_ref().is_none_or(|(bs, _)| s > *bs) {
            best = Some((s, r));
        }
    }
    Ok(best.map(|(_, r)| r))
}

pub fn track_key(track: &Track) -> String {
    let raw = format!("{}\n{}\n{}", lower(&track.artist), lower(&track.title), lower(&track.album));
    sha1_smol::Sha1::from(raw.as_bytes()).digest().to_string()[..20].to_string()
}

pub const LRCLIB: &str = "https://lrclib.net/api";
pub const LYRICS_OVH: &str = "https://api.lyrics.ovh/v1";

/// Where lyrics synced by hand (sync mode) are kept: data, not cache, so
/// they're never pruned. $XDG_DATA_HOME/lyrics-term/lrc/<track key>.lrc
pub fn user_lrc_dir() -> PathBuf {
    match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d).join("lyrics-term").join("lrc"),
        None => home().join(".local/share/lyrics-term/lrc"),
    }
}

/// Which optional sources the settings allow.
#[derive(Clone, Copy, Debug)]
pub struct Sources {
    pub ovh: bool,
    pub genius: bool,
}

/// Where to look; tests point these at local servers and temp folders.
pub struct Lookup {
    pub cache: PathBuf,
    pub user_lrc: PathBuf,
    pub lrclib: String,
    /// lyrics.ovh, asked when lrclib and Genius have nothing (None = off)
    pub ovh: Option<String>,
    /// Genius (api base, page prefix), asked when lrclib has nothing
    pub genius: Option<(String, String)>,
}

impl Lookup {
    /// The sources this lookup asks, e.g. "lrclib,genius,ovh".
    pub fn sources_tag(&self) -> String {
        let mut t = vec!["lrclib"];
        if self.genius.is_some() {
            t.push("genius");
        }
        if self.ovh.is_some() {
            t.push("ovh");
        }
        t.join(",")
    }

    pub fn new(src: Sources) -> Lookup {
        Lookup {
            cache: cache_dir(),
            user_lrc: user_lrc_dir(),
            lrclib: LRCLIB.into(),
            ovh: src.ovh.then(|| LYRICS_OVH.into()),
            genius: src.genius.then(|| (crate::genius::GENIUS_API.into(), crate::genius::GENIUS_PAGES.into())),
        }
    }
}

/// Percent-encodes one URL path segment (everything but unreserved chars).
fn path_seg(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => o.push(b as char),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

/// Plain lyrics from lyrics.ovh, or None. Its answers sometimes start with
/// a "Paroles de la chanson ... par ..." heading line, which is dropped.
pub fn from_ovh(track: &Track, base: &str) -> Result<Option<String>, HttpError> {
    if track.artist.is_empty() || track.title.is_empty() {
        return Ok(None);
    }
    let first_artist = track.artist.split(", ").next().unwrap_or(&track.artist);
    let url = format!("{base}/{}/{}", path_seg(first_artist), path_seg(&clean_title(&track.title)));
    let v = http_json(&url, 2)?;
    let Some(text) = v.as_ref().and_then(|v| v.get("lyrics")).and_then(Value::as_str) else { return Ok(None) };
    let mut text: String = text.chars().take(MAX_LYRICS_BYTES).collect();
    if text.starts_with("Paroles de la chanson") {
        text = text.split_once('\n').map(|x| x.1.to_string()).unwrap_or_default();
    }
    let text = text.replace("\r\n", "\n");
    Ok((!text.trim().is_empty()).then_some(text))
}

/// (lyrics, status message).
pub fn find_lyrics(track: &Track, refetch: bool, src: Sources) -> (Option<Lyrics>, String) {
    find_lyrics_at(track, refetch, &Lookup::new(src))
}

pub fn find_lyrics_at(track: &Track, refetch: bool, at: &Lookup) -> (Option<Lyrics>, String) {
    let length = Some(track.length).filter(|l| *l > 0.0);
    if let Some(path) = file_path_of(&track.url) {
        if let Some(raw) = from_sidecar(&path) {
            if let Some(l) = Lyrics::parse(&raw, "lrc file", length) {
                return (Some(l), String::new());
            }
        }
    }
    if !track.title.is_empty() {
        // synced by hand in sync mode: beats everything but a real .lrc
        if let Some(raw) = read_capped(&at.user_lrc.join(format!("{}.lrc", track_key(track)))) {
            if let Some(l) = Lyrics::parse(&raw, "your sync", length) {
                return (Some(l), String::new());
            }
        }
    }
    if let Some(path) = file_path_of(&track.url) {
        if let Some(raw) = from_tags(&path) {
            if let Some(l) = Lyrics::parse(&raw, "file tags", length) {
                return (Some(l), String::new());
            }
        }
    }
    if track.title.is_empty() {
        return (None, "nothing to search for".into());
    }
    let file = at.cache.join(format!("{}.json", track_key(track)));
    let mut res: Option<LrcResult> = None;
    let mut source = "lrclib";
    let mut negative = false;
    if !refetch {
        if let Some(cached) = read_json(&file) {
            let none_flag = cached.get("_none").is_some_and(|v| v.as_bool() == Some(true) || v.as_i64().is_some_and(|i| i != 0));
            if none_flag {
                let at_t = json_num(cached.get("_at")).unwrap_or(0.0);
                // a source switched on since then hasn't been asked yet
                let tried = cached.get("_tried").and_then(Value::as_str).unwrap_or("lrclib");
                let untried = at.sources_tag().split(',').any(|src| !tried.split(',').any(|t| t == src));
                negative = now_secs() - at_t <= NEGATIVE_CACHE_SECS && !untried;
            } else {
                res = LrcResult::from_json(&cached);
                match cached.get("_source").and_then(Value::as_str) {
                    Some("lyrics.ovh") => source = "lyrics.ovh",
                    Some("genius") => source = "genius",
                    _ => {}
                }
            }
        }
    }
    if res.is_none() && !negative {
        match from_lrclib(track, &at.lrclib) {
            Ok(Some(r)) => {
                write_json_atomic(&file, &r.to_json());
                res = Some(r);
            }
            Ok(None) => {
                // lrclib has nothing: plain lyrics from Genius, then lyrics.ovh
                let mut down = false;
                let mut found: Option<(String, &str)> = None;
                if let Some((api, pages)) = &at.genius {
                    match crate::genius::from_genius(track, api, pages) {
                        Ok(Some(t)) => found = Some((t, "genius")),
                        Ok(None) => {}
                        Err(_) => down = true,
                    }
                }
                if found.is_none() {
                    if let Some(base) = &at.ovh {
                        match from_ovh(track, base) {
                            Ok(Some(t)) => found = Some((t, "lyrics.ovh")),
                            Ok(None) => {}
                            Err(_) => down = true,
                        }
                    }
                }
                match found {
                    Some((text, src)) => {
                        let r = LrcResult { plain: Some(text), ..Default::default() };
                        let mut j = r.to_json();
                        j["_source"] = json!(src);
                        write_json_atomic(&file, &j);
                        res = Some(r);
                        source = src;
                    }
                    // a source that was down isn't remembered as "none"
                    None if down => return (None, "no lyrics found".into()),
                    None => {
                        write_json_atomic(&file, &json!({"_none": true, "_at": now_secs(), "_tried": at.sources_tag()}));
                        negative = true;
                    }
                }
            }
            Err(HttpError::TooBig) => return (None, "lrclib's answer was too big, skipped".into()),
            Err(e) => return (None, format!("couldn't reach lrclib ({})", e.name())),
        }
    }
    if negative {
        return (None, "no lyrics found".into());
    }
    let Some(r) = res else { return (None, "no lyrics found".into()) };
    if r.instrumental {
        return (Some(Lyrics::instrumental(source)), String::new());
    }
    let raw = r.synced.filter(|s| !s.is_empty()).or(r.plain).unwrap_or_default();
    match Lyrics::parse(&raw, source, length) {
        Some(l) => (Some(l), String::new()),
        None => (None, "no lyrics found".into()),
    }
}

/// Keeps the lrclib cache from growing forever: the oldest answers go once
/// there are more than MAX_CACHE_FILES.
pub fn prune_cache(dir: &Path, keep: usize) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.len() == 25 && n.ends_with(".json") && n[..20].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .filter_map(|e| {
            let md = e.metadata().ok()?; // DirEntry metadata doesn't follow symlinks
            md.is_file().then(|| (md.modified().unwrap_or(UNIX_EPOCH), e.path()))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    let extra = files.len() - keep;
    for (_, p) in files.into_iter().take(extra) {
        let _ = fs::remove_file(p);
    }
}

#[cfg(test)]
mod fuzz {
    /// LYRICS_FUZZ_DIR=dir cargo test --release fuzz_tags -- --nocapture
    /// Flips and cuts bytes in every file in dir; from_tags must never crash
    /// or hang.
    #[test]
    fn fuzz_tags() {
        let Some(dir) = std::env::var_os("LYRICS_FUZZ_DIR") else { return };
        let out = std::env::temp_dir().join(format!("lyrics-fuzz-{}", std::process::id()));
        std::fs::create_dir_all(&out).unwrap();
        let mut seed: u64 = 0x9E3779B97F4A7C15;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut n = 0;
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let data = std::fs::read(&p).unwrap();
            let ext = p.extension().unwrap().to_string_lossy().into_owned();
            for i in 0..600 {
                let mut d = data.clone();
                for _ in 0..(1 + rnd() % 16) {
                    let at = (rnd() as usize) % d.len();
                    d[at] = if i % 3 == 0 { 0xff } else { rnd() as u8 };
                }
                if i % 5 == 0 {
                    d.truncate((rnd() as usize) % d.len().max(1));
                }
                let f = out.join(format!("f.{ext}"));
                std::fs::write(&f, &d).unwrap();
                let t0 = std::time::Instant::now();
                let _ = super::from_tags(&f);
                assert!(t0.elapsed().as_secs() < 2, "slow on {ext} case {i}");
                n += 1;
            }
        }
        std::fs::remove_dir_all(&out).unwrap();
        println!("{n} corrupted files read without a crash");
    }
}
