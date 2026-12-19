//! `lyrics --selftest`: offline checks of the hardening and the drawing.
//! No player, no internet and no terminal needed (lrclib is faked by a tiny
//! local HTTP server). Returns the number of failures.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use zbus::zvariant::Value as DValue;

use crate::app::{load_offsets, App, Source, MAX_SYNC_OFFSET};
use crate::lrc::{Lyrics, MAX_LINES, MAX_LYRICS_BYTES};
use crate::palette::{hex_rgb, Palette};
use crate::player::{track_from_metadata, Track};
use crate::sources::{
    file_path_of, find_lyrics_at, from_sidecar, http_json, prune_cache, read_capped, read_json, track_key,
    write_json_atomic, HttpError, LrcResult, MAX_HTTP_BYTES,
};
use crate::term::write_all_fd;
use crate::text::{clean_text, MAX_LINE_CHARS};

struct T {
    count: usize,
    fails: Vec<String>,
}

impl T {
    fn check(&mut self, name: &str, ok: bool) {
        self.count += 1;
        println!("{}{name}", if ok { "  ok    " } else { "  FAIL  " });
        if !ok {
            self.fails.push(name.to_string());
        }
    }
}

/// Nothing a terminal could act on: no controls, no format/bidi characters.
fn safe(s: &str) -> bool {
    s.chars().all(|c| {
        !(c.is_control()
            || matches!(c as u32, 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0xFEFF | 0x2028 | 0x2029 | 0xAD))
    })
}

fn lines_safe(l: &Option<Lyrics>) -> bool {
    l.as_ref().is_some_and(|l| l.lines.iter().all(|x| safe(&x.text.iter().collect::<String>())))
}

fn no_panic<R>(f: impl FnOnce() -> R + std::panic::UnwindSafe) -> Option<R> {
    std::panic::catch_unwind(f).ok()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let base = std::env::temp_dir();
        for i in 0..1000u32 {
            let p = base.join(format!("lyrics-selftest-{}-{i}", std::process::id()));
            if std::fs::create_dir(&p).is_ok() {
                return TempDir(p);
            }
        }
        panic!("no temp dir");
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A tiny HTTP/1.1 server: `route(path) -> (status, extra headers, body)`.
struct Server {
    port: u16,
    hits: Arc<AtomicUsize>,
}

impl Server {
    fn start(route: fn(&str, u16) -> (u16, Vec<(String, String)>, Vec<u8>)) -> Server {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                h.fetch_add(1, Ordering::SeqCst);
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut first = String::new();
                if r.read_line(&mut first).is_err() {
                    continue;
                }
                let mut clen = 0usize;
                let mut token = String::new();
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).map(|n| n == 0).unwrap_or(true) || l == "\r\n" {
                        break;
                    }
                    let low = l.to_ascii_lowercase();
                    if let Some(v) = low.strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0).min(1 << 20);
                    }
                    if low.starts_with("x-publish-token:") {
                        token = l[16..].trim().to_string();
                    }
                }
                let mut body = vec![0u8; clen];
                let _ = r.read_exact(&mut body);
                let mut path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                if first.starts_with("POST") {
                    // publish: the route checks the proof-of-work token and the body
                    path = format!("POST {path} {token} {}", String::from_utf8_lossy(&body));
                }
                let (code, hdrs, body) = route(&path, port);
                let mut head = format!("HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
                for (k, v) in hdrs {
                    head += &format!("{k}: {v}\r\n");
                }
                head += "\r\n";
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&body);
            }
        });
        Server { port, hits }
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

const GENIUS_PAGE: &str = r#"<html><head><script>var x = '<div data-lyrics-container="true">FAKE from script</div>';</script></head><body>
<!-- <div data-lyrics-container="true">FAKE from comment</div> -->
<div data-lyrics-container="true" class="c"><div data-exclude-from-selection="true"><span>135 Contributors</span><div>Translations</div></div>[Verse 1]<br/>Hello &amp; welcome<br/><a href="/x"><span>to the <i>show</i></span></a><br><br>[Chorus]<br>Sing it &#x27;loud&#39; &lt;3 &#128512;<br>evil &#27;]0;pwned&#7; line</div>
<div class="ad">Buy stuff</div>
<div data-lyrics-container="true">Second part</div></body></html>"#;

fn route(path: &str, port: u16) -> (u16, Vec<(String, String)>, Vec<u8>) {
    if let Some(rest) = path.strip_prefix("POST ") {
        if rest.starts_with("/api/request-challenge") {
            return (200, vec![], br#"{"prefix": "testprefix", "target": "0fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}"#.to_vec());
        }
        if let Some(r) = rest.strip_prefix("/api/publish ") {
            let (tok, body) = r.split_once(' ').unwrap_or(("", ""));
            let nonce = tok.strip_prefix("testprefix:").unwrap_or("x");
            let d = ring::digest::digest(&ring::digest::SHA256, format!("testprefix{nonce}").as_bytes());
            let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
            let ok = d.as_ref()[0] <= 0x0f && v["syncedLyrics"].as_str().is_some_and(|s| s.contains("[00:01.50]one")) && v["duration"] == 200.0;
            return (if ok { 201 } else { 400 }, vec![], b"{}".to_vec());
        }
        return (404, vec![], vec![]);
    }
    if path.starts_with("/big") {
        let mut b = vec![b'"'];
        b.extend(std::iter::repeat_n(b'x', MAX_HTTP_BYTES + 10));
        b.push(b'"');
        (200, vec![], b)
    } else if path.starts_with("/redir") {
        (302, vec![("Location".into(), format!("http://127.0.0.1:{port}/ok"))], vec![])
    } else if path.starts_with("/junk") {
        (200, vec![], b"{not json".to_vec())
    } else if path.starts_with("/api/get?") && path.contains("track_name=Known") {
        let body = serde_json::json!({
            "trackName": "Known", "artistName": "Band", "duration": 200,
            "syncedLyrics": "[00:01.00]first \u{1b}]0;pwned\u{7}line\n[00:04.00]second line\n[00:08.00]third",
            "plainLyrics": "first line\nsecond line\nthird",
        });
        (200, vec![], body.to_string().into_bytes())
    } else if path.starts_with("/genius/search/song?") {
        let me = format!("http://127.0.0.1:{port}/");
        let hit = |url: String, artist: &str, title: &str| serde_json::json!({"result": {"url": url, "title": title, "primary_artist": {"name": artist}, "lyrics_state": "complete"}});
        let hits = if path.contains("OnlyGenius") {
            vec![
                hit("https://evil.example/Band-onlygenius-lyrics".into(), "Band", "OnlyGenius"),
                hit(format!("{me}Genius-translations-band-onlygenius-lyrics"), "Genius Translations", "Band - OnlyGenius (Translation)"),
                hit(format!("{me}Band-onlygenius-lyrics"), "Band", "OnlyGenius"),
            ]
        } else {
            vec![hit(format!("{me}Someone-else-lyrics"), "Someone Else", "Other Song")]
        };
        (200, vec![], serde_json::json!({"response": {"sections": [{"hits": hits}]}}).to_string().into_bytes())
    } else if path.starts_with("/Band-onlygenius-lyrics") {
        (200, vec![], GENIUS_PAGE.as_bytes().to_vec())
    } else if path.starts_with("/ovh/Band/OnlyOvh") {
        let body = serde_json::json!({"lyrics": "Paroles de la chanson OnlyOvh par Band\r\nplain one\u{1b}[2J\r\nplain two"});
        (200, vec![], body.to_string().into_bytes())
    } else if path.starts_with("/ovh/") {
        (404, vec![], b"{\"error\": \"No lyrics found\"}".to_vec())
    } else if path.starts_with("/api/search?") && path.contains("Cut") {
        // two cuts of a song: the extended one (208 s) and, for TwoCuts, the
        // one that's playing (201 s; the test track is 200 s)
        let hit = |d: i64, first: &str| serde_json::json!({
            "trackName": if path.contains("TwoCuts") { "TwoCuts" } else { "OneCut" }, "artistName": "Band", "duration": d,
            "syncedLyrics": format!("[00:30.00]{first}\n[00:34.00]next"), "plainLyrics": format!("{first}\nnext"),
        });
        let mut hits = vec![hit(208, "extended")];
        if path.contains("TwoCuts") {
            hits.push(hit(201, "this cut"));
        }
        (200, vec![], serde_json::Value::Array(hits).to_string().into_bytes())
    } else if path.starts_with("/api/search?") {
        (200, vec![], b"[]".to_vec())
    } else if path.starts_with("/api/") {
        (404, vec![], b"{}".to_vec())
    } else {
        (200, vec![], b"{\"ok\": true}".to_vec())
    }
}

fn track(title: &str) -> Track {
    Track { title: title.into(), artist: "Band".into(), album: String::new(), length: 200.0, url: String::new(), player: "test".into() }
}

pub fn run() -> usize {
    // keep everything this test touches out of the real cache
    let tmp = TempDir::new();
    std::env::set_var("XDG_CACHE_HOME", tmp.0.join("cache"));
    std::env::set_var("XDG_CONFIG_HOME", tmp.0.join("config"));
    std::panic::set_hook(Box::new(|_| {})); // panics are counted as failures, not printed

    let mut t = T { count: 0, fails: vec![] };
    let evil = "\x1b]52;c;cm0gLXJmIH4=\x07\x1b]0;pwned\x07\x1b[2J\u{9b}31m\x7f\u{202e}evil\u{2066}\u{200b}\u{2028}\r\x00";

    println!("text cleaning");
    let out = clean_text(&format!("a{evil}b"), MAX_LINE_CHARS);
    t.check("escape / OSC / CSI / C1 / bidi / zero-width all removed", safe(&out) && out == "aevil b");
    t.check("no leftovers from removed sequences", clean_text("x\x1b[1;31mred\x1b[0m\x1b]8;;http://e\x1b\\y", 400) == "xredy");
    t.check("ordinary text kept (accents, CJK, emoji)", clean_text("Café 夜に駆ける 🎵", 400) == "Café 夜に駆ける 🎵");
    t.check("length capped", clean_text(&"x".repeat(10000), MAX_LINE_CHARS).chars().count() == MAX_LINE_CHARS);
    t.check("an escape cut off at the end doesn't leak", safe(&clean_text("ok\x1b]0;never ends", 400)));

    println!("lyrics parser");
    let l = Lyrics::parse(&format!("[00:01.00]hello {evil}\n[00:03.50]world"), "t", Some(10.0));
    t.check("synced lyrics with escapes parse, nothing unsafe left", lines_safe(&l) && l.as_ref().unwrap().lines.len() == 2);
    let l = Lyrics::parse("[00:01.00]<00:01.00>one <00:01.50>two\x1b[31m <00:02.00>three", "t", Some(5.0));
    t.check(
        "word-timed lyrics parse, timing matches text",
        lines_safe(&l) && {
            let ln = &l.as_ref().unwrap().lines[0];
            ln.text.iter().collect::<String>() == "one two three" && ln.char_times.len() == ln.text.len()
        },
    );
    let l = Lyrics::parse(&format!("plain line\n{evil}\nsecond"), "t", None);
    t.check("plain lyrics with escapes", lines_safe(&l) && !l.as_ref().unwrap().synced);
    let n = "9".repeat(5000);
    let huge = format!("[{n}:00]x\n[00:{}]y\n[offset:{n}]\n<{n}:1>z", "1".repeat(5000));
    t.check("huge numbers in tags don't crash", no_panic(|| Lyrics::parse(&huge, "t", None)).is_some());
    let l = no_panic(|| Lyrics::parse(&format!("[00:00.00]{}", "x".repeat(100000)), "t", None)).flatten();
    t.check("overlong line cut", l.is_some_and(|l| l.lines[0].text.len() <= MAX_LINE_CHARS));
    let many: String = (0..20000).map(|i| format!("[00:{:02}.00]l{i}\n", i % 60)).collect();
    let l = no_panic(|| Lyrics::parse(&many, "t", None)).flatten();
    t.check("line count capped", l.is_some_and(|l| l.lines.len() <= MAX_LINES));
    let l = no_panic(|| Lyrics::parse(&format!("[00:00.00]{}x", "[00:01.00]".repeat(5000)), "t", None)).flatten();
    t.check("many stamps on one line capped", l.is_some_and(|l| l.lines.len() <= 64));
    t.check("junk input returns None", ["", "\n\n", "   \n \t"].iter().all(|x| Lyrics::parse(x, "t", None).is_none()));
    let odd = ["[", "[:]", "[00:]", "[00:00", "<", "[00:01.00]<", "[00:01.00]<00:0", "[offset:-]", "[-1:-1]x", "\u{feff}[00:01]x"];
    t.check("broken tags don't crash", odd.iter().all(|x| no_panic(|| Lyrics::parse(x, "t", Some(3.0))).is_some()));
    let t0 = Instant::now();
    let big = format!("[00:01.00]{}\n", "<00:01.00>a ".repeat(300)).repeat(2000);
    let _ = Lyrics::parse(&big, "t", Some(100.0));
    t.check("big word-timed file parses quickly", t0.elapsed() < Duration::from_secs(2));

    println!("player metadata");
    let mut md: HashMap<String, DValue> = HashMap::new();
    md.insert("xesam:title".into(), DValue::from("Song\x1b]0;x\x07"));
    md.insert("xesam:artist".into(), DValue::from(vec!["A\x1b[2J", "B"]));
    md.insert("xesam:album".into(), DValue::from(7i32));
    md.insert("mpris:length".into(), DValue::from("nope"));
    md.insert("xesam:url".into(), DValue::from(5u8));
    let tr = track_from_metadata(&md, "spotify");
    t.check("escapes stripped from title/artist", safe(&(tr.title.clone() + &tr.artist)) && tr.artist == "A, B");
    t.check("wrong types become empty / 0", tr.album.is_empty() && tr.length == 0.0 && tr.url.is_empty());
    let mut md: HashMap<String, DValue> = HashMap::new();
    md.insert("xesam:title".into(), DValue::from("Artist - Title"));
    md.insert("mpris:length".into(), DValue::from(f64::NAN));
    let tr = track_from_metadata(&md, "");
    t.check("browser 'Artist - Title' split, NaN length", tr.artist == "Artist" && tr.title == "Title" && tr.length == 0.0);
    let mut md: HashMap<String, DValue> = HashMap::new();
    md.insert("xesam:title".into(), DValue::from(DValue::from("wrapped")));
    md.insert("mpris:length".into(), DValue::from(-5i64));
    let tr = track_from_metadata(&md, "x");
    t.check("variant-wrapped values read, negative length is 0", tr.title == "wrapped" && tr.length == 0.0);
    t.check("empty metadata doesn't crash", track_from_metadata(&HashMap::new(), "").title.is_empty());
    t.check(
        "Spotify-style track (no file) goes to lrclib, not the disk",
        file_path_of("https://open.spotify.com/track/x").is_none() && file_path_of("spotify:track:x").is_none(),
    );
    t.check(
        "file:// URLs: remote hosts and relative paths refused",
        file_path_of("file://evil.host/etc/passwd").is_none()
            && file_path_of("file:relative").is_none()
            && file_path_of("file:///music/a%20b.flac") == Some(PathBuf::from("/music/a b.flac")),
    );
    t.check("broken %-escapes in file:// URLs don't crash", no_panic(|| file_path_of("file:///a%zz%e2%82")).is_some());

    println!("lrclib answers");
    t.check("non-object answers dropped", LrcResult::from_json(&serde_json::json!([1])).is_none()
        && LrcResult::from_json(&serde_json::json!("x")).is_none());
    let r = LrcResult::from_json(&serde_json::json!({
        "syncedLyrics": 5, "plainLyrics": ["x"], "duration": "200", "instrumental": "yes", "trackName": null}));
    t.check(
        "wrong field types dropped",
        r.is_some_and(|r| r.synced.is_none() && r.plain.is_none() && r.duration.is_none() && !r.instrumental),
    );

    println!("files");
    let d = &tmp.0;
    let fifo = d.join("song.lrc");
    let cpath = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
    let t0 = Instant::now();
    t.check("a FIFO .lrc is refused without hanging", from_sidecar(&d.join("song.flac")).is_none() && t0.elapsed() < Duration::from_secs(1));
    let bigf = d.join("big.lrc");
    std::fs::write(&bigf, "[00:01.00]x\n".repeat(200000)).unwrap();
    t.check("big .lrc read is capped", read_capped(&bigf).is_some_and(|s| s.len() <= MAX_LYRICS_BYTES));
    t.check("directory refused", read_capped(d).is_none());
    let bad = d.join("bad.json");
    let mut ok = true;
    for junk in [&b"{"[..], &b"\xff\xfe"[..], "[".repeat(100000).as_bytes()] {
        std::fs::write(&bad, junk).unwrap();
        ok &= no_panic(|| read_json(&bad)).is_some_and(|v| v.is_none());
    }
    t.check("broken / hostile JSON files read as None, no crash", ok);
    std::fs::write(&bad, r##"{"mode": ["x"], "colors": {"dark": {"primary": "#12345", "background": 4}}}"##).unwrap();
    let pal = Palette::load(bad.clone());
    std::fs::write(&bad, r##"{"colors": {"dark": {"primary": "#ff0000"}}}"##).unwrap();
    let pal2 = Palette::load(bad.clone());
    let fallback = Palette::load(d.join("missing.json"));
    t.check(
        "broken palette falls back, good colours still apply",
        pal.primary == fallback.primary && pal2.primary == (255.0, 0.0, 0.0) && hex_rgb("#12345").is_none(),
    );
    std::fs::write(
        &bad,
        format!(
            r#"{{"{}": 1e308, "0123456789abcdef0123": 1.5, "x": "y", "fedcba9876543210fedc": true, "aaaaaaaaaaaaaaaaaaab": "NaN"}}"#,
            "a".repeat(20)
        ),
    )
    .unwrap();
    let off = load_offsets(&bad);
    let want: HashMap<String, f64> = [("a".repeat(20), MAX_SYNC_OFFSET), ("0123456789abcdef0123".into(), 1.5)].into();
    t.check("stored sync offsets validated and clamped", off == want);
    let p = d.join("sub").join("x.json");
    write_json_atomic(&p, &serde_json::json!({"a": 1}));
    let leftovers = std::fs::read_dir(d.join("sub")).map(|r| r.filter_map(|e| e.ok()).any(|e| e.file_name().to_string_lossy().ends_with(".tmp"))).unwrap_or(true);
    t.check("atomic JSON write", read_json(&p) == Some(serde_json::json!({"a": 1})) && !leftovers);
    let cache = d.join("prune");
    std::fs::create_dir(&cache).unwrap();
    for i in 0..12 {
        std::fs::write(cache.join(format!("{:020x}.json", i)), "{}").unwrap();
    }
    std::fs::write(cache.join("offsets.json"), "{}").unwrap();
    prune_cache(&cache, 5);
    let left: Vec<String> = std::fs::read_dir(&cache).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    t.check("cache pruned to its cap, other files left alone", left.len() == 6 && left.contains(&"offsets.json".to_string()));

    println!("network (local test server only)");
    let srv = Server::start(route);
    let base = srv.base();
    t.check("normal answer read", matches!(http_json(&format!("{base}/ok"), 1), Ok(Some(v)) if v == serde_json::json!({"ok": true})));
    t.check("oversized answer refused", matches!(http_json(&format!("{base}/big"), 1), Err(HttpError::TooBig)));
    t.check("redirect to plain http refused", matches!(http_json(&format!("{base}/redir"), 1), Err(HttpError::Redirect)));
    t.check("broken JSON answer is an error, not a crash", matches!(http_json(&format!("{base}/junk"), 1), Err(HttpError::BadJson)));
    t.check("404 is 'not found'", matches!(http_json(&format!("{base}/api/nope"), 1), Ok(None)));
    let api = format!("{base}/api");
    let cache = d.join("lrc-cache");
    let look = |cache: &Path, api: &str, ovh: Option<String>| crate::sources::Lookup {
        cache: cache.to_path_buf(),
        user_lrc: d.join("user-lrc"),
        lrclib: api.to_string(),
        ovh,
        genius: None,
    };
    let (l, msg) = find_lyrics_at(&track("Known"), false, &look(&cache, &api, None));
    t.check("lrclib lyrics found and cleaned", lines_safe(&l) && msg.is_empty() && l.as_ref().unwrap().lines.len() == 3);
    let hits = srv.hits.load(Ordering::SeqCst);
    let (l2, _) = find_lyrics_at(&track("Known"), false, &look(&cache, &api, None));
    t.check("second lookup comes from the cache", l2.is_some() && srv.hits.load(Ordering::SeqCst) == hits);
    let (l3, msg3) = find_lyrics_at(&track("Unknown"), false, &look(&cache, &api, None));
    let hits = srv.hits.load(Ordering::SeqCst);
    let (_, msg4) = find_lyrics_at(&track("Unknown"), false, &look(&cache, &api, None));
    t.check(
        "'not found' is remembered, not asked again",
        l3.is_none() && msg3 == "no lyrics found" && msg4 == msg3 && srv.hits.load(Ordering::SeqCst) == hits,
    );
    let (_, msg5) = find_lyrics_at(&track("Known"), false, &look(&d.join("c2"), "http://127.0.0.1:1/api", None));
    t.check("offline gives a message, no crash", msg5.starts_with("couldn't reach lrclib"));
    let ovh = Some(format!("{base}/ovh"));
    let (l6, _) = find_lyrics_at(&track("OnlyOvh"), false, &look(&d.join("c3"), &api, ovh.clone()));
    t.check(
        "lyrics.ovh used when lrclib has nothing: heading dropped, cleaned, unsynced",
        l6.as_ref().is_some_and(|l| !l.synced && l.source == "lyrics.ovh" && l.lines[0].text.iter().collect::<String>() == "plain one")
            && lines_safe(&l6),
    );
    let hits = srv.hits.load(Ordering::SeqCst);
    let (l7, _) = find_lyrics_at(&track("OnlyOvh"), false, &look(&d.join("c3"), &api, ovh.clone()));
    t.check("lyrics.ovh answer cached with its source", l7.is_some_and(|l| l.source == "lyrics.ovh") && srv.hits.load(Ordering::SeqCst) == hits);
    let (_, m8) = find_lyrics_at(&track("OnlyOvh"), false, &look(&d.join("c4"), &api, Some("http://127.0.0.1:1/ovh".into())));
    let (l9, _) = find_lyrics_at(&track("OnlyOvh"), false, &look(&d.join("c4"), &api, ovh.clone()));
    t.check("lyrics.ovh down isn't remembered as 'not found'", m8 == "no lyrics found" && l9.is_some());
    std::fs::create_dir_all(d.join("user-lrc")).unwrap();
    std::fs::write(d.join("user-lrc").join(format!("{}.lrc", track_key(&track("Known")))), "[00:02.00]my own timing").unwrap();
    let (l10, _) = find_lyrics_at(&track("Known"), false, &look(&cache, &api, None));
    t.check("lyrics you synced yourself win over lrclib", l10.is_some_and(|l| l.source == "your sync"));
    let (l11, _) = find_lyrics_at(&track("TwoCuts"), false, &look(&d.join("c7"), &api, None));
    t.check("synced lyrics come from the cut with the same length", l11.is_some_and(|l| l.synced && l.lines[0].text.iter().collect::<String>() == "this cut"));
    let (l12, _) = find_lyrics_at(&track("OneCut"), false, &look(&d.join("c8"), &api, None));
    t.check("another cut's timing isn't trusted (plain text instead)", l12.is_some_and(|l| !l.synced && l.lines[0].text.iter().collect::<String>() == "extended"));
    t.check("track keys are stable", track_key(&track("Known")) == track_key(&track("Known")) && track_key(&track("Known")).len() == 20);

    println!("genius");
    let g = crate::genius::extract(GENIUS_PAGE).unwrap_or_default();
    t.check(
        "page read: only lyrics, no header, scripts, comments or [labels]",
        g == "Hello & welcome\nto the show\n\nSing it 'loud' <3 😀\nevil \u{1b}]0;pwned\u{7} line\nSecond part",
    );
    let lyr = Lyrics::parse(&g, "genius", None);
    t.check("control codes from a page are cleaned before showing", lines_safe(&lyr));
    let deep = format!("<div data-lyrics-container=\"true\">{}x", "<span>".repeat(100000));
    let t0 = Instant::now();
    t.check("absurd nesting refused quickly", crate::genius::extract(&deep).is_none() && t0.elapsed() < Duration::from_secs(1));
    let many_scripts = format!("{}<div data-lyrics-container=\"true\">ok</div>", "<script>x</script>".repeat(50000));
    let t0 = Instant::now();
    t.check("a page full of scripts reads in linear time", crate::genius::extract(&many_scripts).as_deref() == Some("ok") && t0.elapsed() < Duration::from_secs(1));
    t.check("pages without lyrics give nothing", ["", "<div>", "<<<>>>", "&#99999999;", "<div data-lyrics-container=\"true\">"].iter().all(|x| crate::genius::extract(x).is_none()));
    let m = |a: &str, ti: &str, ha: &str, ht: &str| crate::genius::matches(&Track { artist: a.into(), title: ti.into(), ..Default::default() }, ha, ht);
    t.check(
        "search hits must be the same song",
        m("Avril Lavigne", "Sk8er Boi", "Avril Lavigne", "Sk8er Boi")
            && m("The Weeknd", "Blinding Lights (Official Video)", "The Weeknd", "Blinding Lights")
            && m("A, B", "Song", "B", "Song")
            && !m("Avril Lavigne", "Sk8er Boi", "Genius Deutsche Übersetzungen", "Avril Lavigne - Sk8er Boi (Deutsche Übersetzung)")
            && !m("Band", "Song", "Other Band", "Song")
            && !m("Band", "Song", "Band", "Another Song"),
    );
    let gl = crate::sources::Lookup {
        cache: d.join("c6"),
        user_lrc: d.join("none"),
        lrclib: api.clone(),
        ovh: Some(format!("{base}/ovh")),
        genius: Some((format!("{base}/genius"), format!("{base}/"))),
    };
    let (l, _) = find_lyrics_at(&track("OnlyGenius"), false, &gl);
    t.check(
        "Genius used when lrclib has nothing; off-site and translation hits skipped",
        l.as_ref().is_some_and(|l| l.source == "genius" && !l.synced && l.lines[0].text.iter().collect::<String>() == "Hello & welcome") && lines_safe(&l),
    );
    let (l, _) = find_lyrics_at(&track("OnlyOvh"), false, &gl);
    t.check("Genius has nothing: lyrics.ovh still asked", l.is_some_and(|l| l.source == "lyrics.ovh"));
    // "not found" from before Genius was on: Genius is still asked now
    let old_cache = d.join("c7");
    let (none, _) = find_lyrics_at(&track("OnlyGenius"), false, &look(&old_cache, &api, None));
    let (l, _) = find_lyrics_at(&track("OnlyGenius"), false, &crate::sources::Lookup { cache: old_cache.clone(), ..gl });
    t.check("a newly switched-on source is asked despite an old 'not found'", none.is_none() && l.is_some_and(|l| l.source == "genius"));

    println!("terminal output");
    let mut fds = [0; 2];
    unsafe { libc::pipe(fds.as_mut_ptr()) };
    let rfd = fds[0];
    let reader = std::thread::spawn(move || {
        let mut f = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(rfd) };
        let mut v = Vec::new();
        let _ = f.read_to_end(&mut v);
        v.len()
    });
    let frame = format!("\x1b[0m{}", "é".repeat(500000));
    let mut data = frame.as_bytes();
    let wrote = write_all_fd(fds[1], &mut data).is_ok();
    unsafe { libc::close(fds[1]) };
    t.check("big frames are written in full", wrote && reader.join().ok() == Some(frame.len()));

    println!("settings and colours");
    let sp = d.join("settings.json");
    std::fs::write(&sp, r#"{"big": "yes", "visualizer": false, "header": 3, "colors": "wal", "update_check": null, "extra": [1]}"#).unwrap();
    let st = crate::settings::Settings::load_from(sp.clone());
    t.check(
        "settings: good fields kept, wrong types fall back",
        st.big.is_none() && !st.visualizer && st.header && st.colors == crate::settings::Colors::Wal,
    );
    std::fs::write(&sp, "[".repeat(100000)).unwrap();
    t.check("broken settings file = defaults", crate::settings::Settings::load_from(sp.clone()).visualizer);
    let mut st = crate::settings::Settings::load_from(sp.clone());
    st.big = Some(true);
    st.save();
    t.check("settings saved and read back", crate::settings::Settings::load_from(sp.clone()).big == Some(true));
    let wp = d.join("wal.json");
    std::fs::write(&wp, r##"{"special": {"background": "#101010", "foreground": "#f0f0f0"}, "colors": {"color4": "#3366ff", "color5": 7}}"##).unwrap();
    let wal = Palette::load_wal(wp.clone());
    t.check("pywal palette read, broken entries fall back", wal.bg == (16.0, 16.0, 16.0) && wal.primary == (51.0, 102.0, 255.0) && wal.tertiary == fallback.tertiary);
    std::fs::write(&wp, r##"{"special": {"background": "#808080", "foreground": "#818181"}}"##).unwrap();
    t.check("unreadable (no contrast) palette swaps to the built-in greys", Palette::load_wal(wp).bg == fallback.bg);
    let tc = crate::term::parse_color_replies("\x1b]11;rgb:1111/2222/3333\x1b\\\x1b]10;rgb:ff/ee/dd\x07\x1b]4;4;rgb:0/8/f\x1b\\\x1b]4;5;rgb:zz/00/00\x07\x1b[?62;22c");
    t.check(
        "terminal colour replies parsed (4/8/16-bit), junk ignored",
        tc.bg == Some((17.0, 34.0, 51.0)) && tc.fg == Some((255.0, 238.0, 221.0)) && tc.blue == Some((0.0, 136.0, 255.0)) && tc.magenta.is_none(),
    );
    let junk = format!("\x1b]11;rgb:{}\x07\x1b]10;rgb:1/2\x07\x1b]4;6;rgb:11111/0/0\x07", "f/".repeat(5000));
    t.check("oversized or malformed colour replies ignored", crate::term::parse_color_replies(&junk) == Default::default());

    println!("wallpaper colours (matugen)");
    {
        use crate::matugen::{find_wallpaper, generate, parse_output, parse_wallpaper, run_capped, Wallpaper};
        use std::os::unix::fs::PermissionsExt;
        let v4 = serde_json::json!({"colors": {
            "background": {"dark": {"color": "#111318"}, "light": {"color": "#f9f9ff"}},
            "on_surface": {"dark": {"color": "#e2e2e9"}, "light": {"color": "#191c20"}},
            "primary": {"dark": {"color": "#aac7ff"}, "light": {"color": "#415f91"}},
            "tertiary": {"dark": {"color": "not a colour"}}}});
        let v2 = serde_json::json!({"colors": {"dark": {"background": "#000000", "on_surface": "#ffffff", "primary": "#ff0000"}}});
        let m4 = parse_output(&v4, "dark");
        let pal = m4.as_ref().map(|m| Palette::from_material(&|n| m.get(n).copied()));
        t.check(
            "matugen output read (new and old layouts, light/dark), broken colours fall back",
            pal.as_ref().is_some_and(|p| p.bg == (17.0, 19.0, 24.0) && p.primary == (170.0, 199.0, 255.0) && p.tertiary == fallback.tertiary)
                && parse_output(&v4, "light").is_some_and(|m| m["background"] == (249.0, 249.0, 255.0))
                && parse_output(&v2, "dark").is_some_and(|m| m["primary"] == (255.0, 0.0, 0.0)),
        );
        t.check(
            "matugen junk gives nothing",
            [serde_json::json!({}), serde_json::json!({"colors": 3}), serde_json::json!({"colors": {"primary": {"dark": "#fff"}}})]
                .iter()
                .all(|v| parse_output(v, "dark").is_none()),
        );
        let img = d.join("my wall.png");
        std::fs::write(&img, b"\x89PNG fake").unwrap();
        let url = format!("file://{}", img.display()).replace(' ', "%20");
        t.check(
            "wallpaper paths: plain, quoted, file:// (%20), colours; junk refused",
            parse_wallpaper(&img.display().to_string()) == Some(Wallpaper::Image(img.clone()))
                && parse_wallpaper(&format!("'{url}'\n")) == Some(Wallpaper::Image(img.clone()))
                && parse_wallpaper("#336699") == Some(Wallpaper::Color((51.0, 102.0, 153.0)))
                && ["", "relative.png", "/no/such/file.png", "#zzz", "file:///bad%zz", "/tmp\n/x"].iter().all(|x| parse_wallpaper(x).is_none())
                && parse_wallpaper(&d.display().to_string()).is_none(),
        );
        let session = d.join("session.json");
        std::fs::write(&session, serde_json::json!({"wallpaperPath": img, "isLightMode": true}).to_string()).unwrap();
        t.check(
            "wallpaper found from DankMaterialShell; the setting wins; light mode followed",
            find_wallpaper(None, &session) == Ok(Wallpaper::Image(img.clone()))
                && find_wallpaper(Some("#102030"), &session) == Ok(Wallpaper::Color((16.0, 32.0, 48.0)))
                && find_wallpaper(Some("/nope.png"), &session).is_err()
                && crate::matugen::mode_from_session(&session) == "light"
                && crate::matugen::mode_from_session(&d.join("none.json")) == "dark",
        );
        // a fake matugen: answers only a dry run with our config and the colour index
        let bin = d.join("fake-matugen");
        let cfg = d.join("empty.toml");
        std::fs::write(&cfg, "[config]\n\n[templates]\n").unwrap();
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *--dry-run*-c\\ {cfg}*--source-color-index\\ 0*) ;; *) exit 3;; esac\nprintf '%s' '{}'\n",
            v4.to_string().replace('\'', ""),
            cfg = cfg.display()
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let got = generate(&bin, &Wallpaper::Image(img.clone()), "dark", &cfg);
        t.check("matugen run as a dry run with our empty config only", got.as_ref().is_ok_and(|m| m["primary"] == (170.0, 199.0, 255.0)));
        std::fs::write(&bin, "#!/bin/sh\necho '{not json'\n").unwrap();
        t.check("matugen errors reported, not crashed on", generate(&bin, &Wallpaper::Image(img.clone()), "dark", &cfg).is_err());
        let t0 = Instant::now();
        let hung = run_capped(std::process::Command::new("sleep").arg("30"), Duration::from_millis(300), 1000);
        let flood = run_capped(&mut std::process::Command::new("yes"), Duration::from_secs(5), 1 << 20);
        t.check("a hanging or flooding matugen is cut off", hung.is_none() && flood.is_none() && t0.elapsed() < Duration::from_secs(3));
        let mut app = App::new(Source::Fixed { track: None, playing: true, pos: 0.0 });
        app.no_fetch = true;
        app.settings.colors = crate::settings::Colors::Dms;
        let before = app.pal.bg;
        app.on_key("m");
        let on = app.settings.colors == crate::settings::Colors::Matugen;
        app.on_key("m");
        t.check("m turns wallpaper colours on, and off back to the colours before", on && app.settings.colors == crate::settings::Colors::Dms && app.pal.bg == before);
        let mut st = crate::settings::Settings::load_from(d.join("s2.json"));
        st.colors = crate::settings::Colors::Matugen;
        st.wallpaper = Some("~/w.png".into());
        st.save();
        let back = crate::settings::Settings::load_from(d.join("s2.json"));
        t.check("wallpaper colours and the wallpaper setting are remembered", back.colors == crate::settings::Colors::Matugen && back.wallpaper.as_deref() == Some("~/w.png"));
    }

    println!("updates");
    use crate::update::{parse_version, replace_binary, verified_sum};
    t.check(
        "versions parsed strictly",
        parse_version("v2.10.3") == Some((2, 10, 3)) && parse_version("2.0.0") == Some((2, 0, 0))
            && ["v2.0", "2.0.0-rc1", "v2.0.0.1", "", "v-1.0.0", "v1.0.99999999"].iter().all(|x| parse_version(x).is_none()),
    );
    let rng = ring::rand::SystemRandom::new();
    let kp = ring::signature::Ed25519KeyPair::from_pkcs8(ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
    use ring::signature::KeyPair;
    let pk = kp.public_key().as_ref().to_vec();
    let sum_hex = "ab".repeat(32);
    let sums = format!("{sum_hex}  lyrics-x86_64-linux\n{}  lyrics-aarch64-linux\n", "cd".repeat(32));
    let sig = kp.sign(sums.as_bytes()).as_ref().to_vec();
    t.check("good signature: checksum found", verified_sum(sums.as_bytes(), &sig, &pk, "lyrics-x86_64-linux") == Ok([0xab; 32]));
    let tampered = sums.replace("ab", "ac");
    t.check("tampered checksum list rejected", verified_sum(tampered.as_bytes(), &sig, &pk, "lyrics-x86_64-linux").is_err());
    t.check("signature by another key rejected", verified_sum(sums.as_bytes(), &sig, &crate::update::RELEASE_KEY, "lyrics-x86_64-linux").is_err());
    t.check("malformed signature rejected", verified_sum(sums.as_bytes(), &sig[..63], &pk, "lyrics-x86_64-linux").is_err()
        && verified_sum(sums.as_bytes(), &[], &pk, "lyrics-x86_64-linux").is_err());
    t.check("no entry for this machine = error", verified_sum(sums.as_bytes(), &sig, &pk, "lyrics-riscv-linux").is_err());
    let target = d.join("installed-lyrics");
    std::fs::write(&target, b"old").unwrap();
    let bad = replace_binary(&target, b"#!/bin/sh\necho nope\n");
    let left = std::fs::read_dir(d).unwrap().filter_map(|e| e.ok()).any(|e| e.file_name().to_string_lossy().starts_with(".lyrics-update"));
    t.check("a download that doesn't run is refused, old copy kept, nothing left over", bad.is_err() && std::fs::read(&target).unwrap() == b"old" && !left);
    let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    t.check("a working binary is swapped in", replace_binary(&target, &me).is_ok() && std::fs::read(&target).unwrap().len() == me.len());

    println!("sync mode");
    std::env::set_var("XDG_DATA_HOME", d.join("data"));
    let lyr = Lyrics::parse("one\n\ntwo [x]\nthree", "t", None).unwrap();
    let mut sy = crate::sync::Sync::new(&lyr, &track("Known")).unwrap();
    use crate::sync::Stamp;
    let a = matches!(sy.stamp(1.5), Stamp::Next) && matches!(sy.stamp(1.0), Stamp::TooEarly) && matches!(sy.stamp(f64::NAN), Stamp::TooEarly);
    let b = matches!(sy.stamp(4.0), Stamp::Next) && sy.undo() == Some(1.0) && matches!(sy.stamp(4.25), Stamp::Next) && matches!(sy.stamp(65.5), Stamp::Done);
    t.check("taps in order, earlier taps refused, undo goes back, blank lines skipped", a && b && sy.lines.len() == 3);
    let lrc = sy.to_lrc();
    t.check("written as LRC", lrc.contains("[00:01.50]one\n[00:04.25]two [x]\n[01:05.50]three\n") && lrc.starts_with("[ti:Known]\n[ar:Band]\n"));
    t.check("saved where lookups find it, read back synced", sy.save() && {
        let (l, _) = find_lyrics_at(&track("Known"), false, &crate::sources::Lookup {
            cache: d.join("c5"), user_lrc: crate::sources::user_lrc_dir(), lrclib: "http://127.0.0.1:1".into(), ovh: None, genius: None });
        l.is_some_and(|l| l.synced && l.source == "your sync" && l.lines.len() == 3)
    });
    t.check("nothing to time = no sync mode", crate::sync::Sync::new(&Lyrics::instrumental("x"), &track("Known")).is_none()
        && crate::sync::Sync::new(&lyr, &Track::default()).is_none());
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let n = crate::sync::solve_challenge("p", "00ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff", 10, &cancel);
    t.check("lrclib challenge solved", n.is_some_and(|n| ring::digest::digest(&ring::digest::SHA256, format!("p{n}").as_bytes()).as_ref()[0] == 0));
    let impossible = "0".repeat(64);
    let t0 = Instant::now();
    t.check("impossible challenge gives up on time", crate::sync::solve_challenge("p", &impossible, 1, &cancel).is_none() && t0.elapsed() < Duration::from_secs(3));
    t.check("broken challenge refused", ["", "zz", &"0".repeat(63), &"f".repeat(66)].iter().all(|x| crate::sync::solve_challenge("p", x, 1, &cancel).is_none()));
    let pub_ok = crate::sync::publish(&track("Known"), &sy.to_lrc(), &sy.plain(), &api, &cancel);
    t.check("published with a valid token and the right fields", pub_ok.is_ok());
    let mut no_len = track("Known");
    no_len.length = 0.0;
    t.check("won't publish without a length", crate::sync::publish(&no_len, "x", "x", &api, &cancel).is_err());
    t.check("won't post to plain http", crate::sources::http_post_json("http://example.com/x", &[], &serde_json::json!({})).is_err());

    println!("status-bar line");
    let synced_l = Lyrics::parse("[00:01.00]first \u{1b}]0;x\u{7}line\n[00:05.00]second", "t", Some(10.0));
    t.check("current line, cleaned", crate::line::current_line(synced_l.as_ref(), 2.0) == "first line"
        && crate::line::current_line(synced_l.as_ref(), 0.5).is_empty() && crate::line::current_line(None, 2.0).is_empty());
    let j = crate::line::format("a \"quoted\" line", Some(&track("Known")), Some(true), true);
    let v: serde_json::Value = serde_json::from_str(&j).unwrap_or_default();
    t.check("--json is valid JSON with text/tooltip/class", v["text"] == "a \"quoted\" line" && v["tooltip"] == "Band - Known" && v["class"] == "synced" && !j.contains('\n'));

    println!("player clock");
    {
        use crate::player::PlayerWatch;
        let tr = Some(track("Known"));
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        // a player whose reports wobble +-0.4 s around the true time
        let mut w = PlayerWatch::detached();
        let mut rng: u64 = 0x2545F4914F6CDD1D;
        let mut noise = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % 1000) as f64 / 1000.0 * 0.8 - 0.4
        };
        let (mut last, mut backwards, mut worst) = (f64::MIN, 0, 0.0f64);
        let (mut slowest, mut fastest) = (f64::MAX, 0.0f64);
        for k in 0..400 {
            let t = k as f64 * 0.3;
            w.feed(tr.clone(), true, Some(t + noise()), at(t));
            for j in 0..12 {
                let tt = t + j as f64 * 0.025;
                let p = w.position_at_for_test(at(tt));
                if p < last {
                    backwards += 1;
                }
                if k > 0 {
                    // speed over this 25 ms frame, report moments included
                    let speed = (p - last) / 0.025;
                    slowest = slowest.min(speed);
                    fastest = fastest.max(speed);
                }
                last = p;
                if k > 20 {
                    worst = worst.max((p - tt).abs());
                }
            }
        }
        t.check(&format!("wobbly reports: never steps back, stays within {:.2} s of the truth", worst), backwards == 0 && worst < 0.3);
        t.check(
            &format!("wobbly reports: the clock glides (speed {slowest:.3}x..{fastest:.3}x, no hops or stalls)"),
            slowest > 0.93 && fastest < 1.07,
        );
        // a player 1 s ahead (under the seek threshold) is caught up smoothly
        let mut w = PlayerWatch::detached();
        w.feed(tr.clone(), true, Some(50.0), at(0.0));
        let (mut last, mut smooth) = (50.0, true);
        for k in 1..100 {
            let tt = k as f64 * 0.3;
            w.feed(tr.clone(), true, Some(50.0 + tt + 1.0), at(tt));
            let p = w.position_at_for_test(at(tt));
            smooth &= (p - last - 0.3).abs() < 0.3 * 0.07;
            last = p;
        }
        let caught = (w.position_at_for_test(at(29.7)) - (50.0 + 29.7 + 1.0)).abs() < 0.05;
        t.check("a 1 s drift is caught up without a jump", smooth && caught);
        // a real seek back, a pause and a new song all jump at once
        let mut w = PlayerWatch::detached();
        for k in 0..20 {
            w.feed(tr.clone(), true, Some(30.0 + k as f64 * 0.3), at(k as f64 * 0.3));
        }
        w.feed(tr.clone(), true, Some(10.0), at(6.0));
        let seek_back = (w.position_at_for_test(at(6.0)) - 10.0).abs() < 0.01;
        w.feed(tr.clone(), true, Some(40.0), at(6.3));
        let seek_fwd = (w.position_at_for_test(at(6.3)) - 40.0).abs() < 0.01;
        w.feed(tr.clone(), false, Some(39.0), at(6.6));
        let paused = (w.position_at_for_test(at(9.0)) - 39.0).abs() < 0.01;
        let mut other = track("Other");
        other.length = 100.0;
        w.feed(Some(other.clone()), true, Some(0.5), at(9.3));
        let new_song = (w.position_at_for_test(at(9.3)) - 0.5).abs() < 0.01;
        w.feed(Some(track("Third")), true, None, at(9.6));
        let no_pos = w.position_at_for_test(at(9.6)).abs() < 0.01;
        t.check("seeks (both ways), pause, new song and position-less players jump at once", seek_back && seek_fwd && paused && new_song && no_pos);
    }

    println!("keys");
    let k = |s: &str| crate::term::parse_keys(s);
    t.check("arrows, plain and ESC O form", k("\x1b[C\x1bOD") == ["\x1b[C", "\x1b[D"]);
    t.check("Ctrl/Shift+arrow is an arrow, its bytes aren't letter keys", k("\x1b[1;5C\x1b[1;2A") == ["\x1b[C", "\x1b[A"]);
    t.check(
        "F-keys, Home, mouse and focus reports dropped whole",
        k("\x1b[15~\x1b[H\x1b[<0;12;5M\x1b[I\x1b[200~p\x1b[201~").iter().all(|x| x != "c" && x != "h" && x != "M") && k("\x1b[15~").is_empty(),
    );
    t.check("Esc alone still quits, Alt+key ignored", k("\x1b") == ["\x1b"] && k("\x1bq").is_empty());
    t.check("a cut-off sequence is dropped, not read as keys", k("\x1b[1;5").is_empty());
    t.check("plain keys and UTF-8 pass through", k("q é") == ["q", " ", "é"]);

    println!("drawing (offscreen)");
    render_checks(&mut t, d);

    let _ = std::panic::take_hook();
    println!(
        "\n{}/{} passed{}",
        t.count - t.fails.len(),
        t.count,
        if t.fails.is_empty() { String::new() } else { format!(", {} FAILED", t.fails.len()) }
    );
    t.fails.len()
}

/// Draws whole frames without a terminal: many sizes and moments, every
/// screen state, both lyric modes. Checks nothing panics and the output only
/// holds the escapes we write ourselves.
fn render_checks(t: &mut T, d: &Path) {
    let synced = "[00:01.00]Hello there, this is the first line\n[00:04.00]<00:04.00>word <00:04.40>timed <00:05.00>line\n\
                  [00:07.00]夜に駆ける 🎵 wide characters\n[00:10.00]\n[00:12.00]a very long line that has to wrap across \
                  several rows on a narrow terminal because it just keeps going and going\n[00:20.00]last";
    let plain = "just words\nno timing at all\n\nanother verse";
    let mut all_ok = true;
    let mut escapes_ok = true;
    let mut frames = 0;
    let mut slow = Duration::ZERO;
    for (lyr, playing) in [(Some(synced), true), (Some(plain), false), (None, true)] {
        for &(cols, rows) in &[(80usize, 24usize), (200, 60), (20, 6), (12, 3), (1, 1), (0, 0), (300, 10)] {
            for &big in &[true, false] {
                let r = no_panic(|| {
                    let tr = Track { title: "Song".into(), artist: "Band".into(), length: 30.0, ..Default::default() };
                    let mut app = App::new(Source::Fixed { track: Some(tr), playing, pos: 0.0 });
                    app.no_fetch = true;
                    app.fake_size = Some((cols, rows));
                    app.fake_cell = Some((9.0, 20.0));
                    app.fake_now = Some(1000.0);
                    app.big_on = big;
                    app.update();
                    app.loading = false;
                    app.set_lyrics(lyr.and_then(|s| Lyrics::parse(s, "t", Some(30.0))));
                    let mut outs = vec![];
                    let mut worst = Duration::ZERO;
                    for step in 0..120 {
                        let ts = step as f64 * 0.25 - 1.0;
                        if let Source::Fixed { pos, .. } = &mut app.source {
                            *pos = ts;
                        }
                        app.fake_now = Some(1000.0 + step as f64 * 0.25);
                        if step == 60 {
                            app.on_key("h");
                        }
                        if step == 80 {
                            app.on_key("p");
                        }
                        // sync mode: start, tap, undo, tap past the end, cancel
                        match step {
                            90 => app.on_key("s"),
                            92 | 94 | 96 => app.on_key(" "),
                            98 => app.on_key("\x7f"),
                            100 => app.on_key("\x1b[1;5C"),
                            110 => app.on_key("\x1b"),
                            _ => {}
                        }
                        let t0 = Instant::now();
                        outs.push(app.frame(0.025));
                        worst = worst.max(t0.elapsed());
                    }
                    (outs, worst)
                });
                match r {
                    Some((outs, worst)) => {
                        frames += outs.len();
                        slow = slow.max(worst);
                        escapes_ok &= outs.iter().all(|o| only_our_escapes(o));
                    }
                    None => all_ok = false,
                }
            }
        }
    }
    t.check(&format!("{frames} frames drawn across sizes and states, no crash"), all_ok);
    // the lyrics really are on screen: small lines as text, the sung line big
    let seen = no_panic(|| {
        let tr = Track { title: "Song".into(), artist: "Band".into(), length: 30.0, ..Default::default() };
        let mut out = HashMap::new();
        for big in [false, true] {
            let mut app = App::new(Source::Fixed { track: Some(tr.clone()), playing: true, pos: 2.0 });
            app.no_fetch = true;
            app.fake_size = Some((100, 30));
            app.fake_cell = Some((9.0, 20.0));
            app.fake_now = Some(1000.0);
            app.big_on = big;
            app.update();
            app.loading = false;
            app.set_lyrics(Lyrics::parse(synced, "t", Some(30.0)));
            let mut text = String::new();
            for k in 0..20 {
                app.fake_now = Some(1000.0 + k as f64 * 0.1);
                text = strip_escapes(&app.frame(0.1));
            }
            app.last_rows = None;
            text = strip_escapes(&app.frame(0.1)) + &text;
            out.insert(big, text);
        }
        out
    });
    if std::env::var_os("LYRICS_DEBUG_DRAW").is_some() {
        if let Some(m) = &seen {
            eprintln!("--- small ---\n{}\n--- big ---\n{}", m[&false], m[&true]);
        }
    }
    let ok = seen.as_ref().is_some_and(|m| {
        let small = &m[&false];
        let big = &m[&true];
        small.contains("first line") && small.contains("timed") && small.contains("Song")
            && big.chars().any(|c| ('\u{1CD00}'..='\u{1CDE5}').contains(&c) || ('\u{2580}'..='\u{259F}').contains(&c))
            && big.contains("timed")
    });
    t.check("lyrics, title and the big sung line are really drawn", ok);
    t.check("frames hold only our own colour / cursor escapes", escapes_ok);
    t.check(&format!("slowest frame {:.1} ms (under 25 ms)", slow.as_secs_f64() * 1000.0), slow < Duration::from_millis(25));
    let _ = d;
}

/// True if every escape in `s` is CSI with digits/semicolons ending in a
/// letter, and nothing else is a control character (but newline).
fn only_our_escapes(s: &str) -> bool {
    let c: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch == '\x1b' {
            if c.get(i + 1) != Some(&'[') {
                return false;
            }
            let mut j = i + 2;
            while j < c.len() && (c[j].is_ascii_digit() || c[j] == ';' || c[j] == '?') {
                j += 1;
            }
            if j >= c.len() || !c[j].is_ascii_alphabetic() {
                return false;
            }
            i = j + 1;
            continue;
        }
        if ch != '\n' && !safe(&ch.to_string()) {
            return false;
        }
        i += 1;
    }
    true
}

fn strip_escapes(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            for d in it.by_ref() {
                if d.is_ascii_alphabetic() && d != '[' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}
