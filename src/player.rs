//! Follows the active MPRIS player over D-Bus (Spotify, browsers, Audacious,
//! mpv, ...). All D-Bus work happens on a background thread with timeouts,
//! so a stuck player can never freeze the screen.

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

use crate::text::{clean_text, MAX_META_CHARS};

const POLL: Duration = Duration::from_millis(300);
const PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub length: f64,
    pub url: String,
    pub player: String,
}

impl Track {
    pub fn id(&self) -> (String, String, String, String) {
        (self.title.clone(), self.artist.clone(), self.album.clone(), self.player.clone())
    }
}

/// A metadata value as text; arrays of strings (artists) are joined.
fn value_text(v: &Value) -> String {
    let s = match v {
        Value::Str(s) => s.as_str().to_string(),
        Value::Array(a) => a
            .iter()
            .filter_map(|x| match x {
                Value::Str(s) => Some(s.as_str().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(", "),
        Value::Value(inner) => return value_text(inner),
        _ => String::new(),
    };
    clean_text(&s, MAX_META_CHARS).trim().to_string()
}

fn value_num(v: &Value) -> Option<f64> {
    let f = match v {
        Value::I64(n) => *n as f64,
        Value::U64(n) => *n as f64,
        Value::I32(n) => *n as f64,
        Value::U32(n) => *n as f64,
        Value::I16(n) => *n as f64,
        Value::U16(n) => *n as f64,
        Value::U8(n) => *n as f64,
        Value::F64(n) => *n,
        Value::Value(inner) => return value_num(inner),
        _ => return None,
    };
    f.is_finite().then_some(f)
}

/// The track from an MPRIS metadata map, whatever junk is in it.
pub fn track_from_metadata(md: &HashMap<String, Value>, player: &str) -> Track {
    let get = |k: &str| md.get(k).map(value_text).unwrap_or_default();
    let mut artist = get("xesam:artist");
    let mut title = get("xesam:title");
    if artist.is_empty() {
        if let Some((a, t)) = title.split_once(" - ") {
            // browsers: "Artist - Title"
            (artist, title) = (a.trim().to_string(), t.trim().to_string());
        }
    }
    if let Some(a) = artist.strip_suffix(" - Topic") {
        artist = a.trim().to_string();
    }
    let length = md.get("mpris:length").and_then(value_num).unwrap_or(0.0).clamp(0.0, 24.0 * 3600.0 * 1e6) / 1e6;
    let url = match md.get("xesam:url") {
        Some(Value::Str(s)) => s.as_str().chars().take(4096).collect(),
        _ => String::new(),
    };
    Track { title, artist, album: get("xesam:album"), length, url, player: clean_text(player, 100) }
}

#[derive(Clone, Debug, Default)]
struct Snapshot {
    seq: u64,
    name: Option<String>,
    track: Option<Track>,
    playing: bool,
    position: Option<f64>,
    at: Option<Instant>,
    no_bus: bool,
}

enum Cmd {
    PlayPause,
    Seek(f64),
}

struct Poller {
    conn: Connection,
    prefer: Option<String>,
    proxies: HashMap<String, Proxy<'static>>,
    current: Option<String>,
}

impl Poller {
    fn proxy(&mut self, name: &str) -> Option<&Proxy<'static>> {
        if !self.proxies.contains_key(name) {
            let p = zbus::blocking::proxy::Builder::<Proxy>::new(&self.conn)
                .destination(format!("{PREFIX}{name}"))
                .ok()?
                .path(MPRIS_PATH)
                .ok()?
                .interface(PLAYER_IFACE)
                .ok()?
                // Position never announces changes, so always ask afresh
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .ok()?;
            self.proxies.insert(name.to_string(), p);
        }
        self.proxies.get(name)
    }

    fn list(&self) -> Vec<String> {
        let Ok(dbus) = zbus::blocking::fdo::DBusProxy::new(&self.conn) else { return vec![] };
        let Ok(names) = dbus.list_names() else { return vec![] };
        let mut out: Vec<String> = names
            .iter()
            .filter_map(|n| n.as_str().strip_prefix(PREFIX).map(str::to_string))
            .filter(|n| n != "playerctld") // a proxy for the others; would double them
            .collect();
        out.sort();
        out
    }

    fn playing(&mut self, name: &str) -> bool {
        self.proxy(name)
            .and_then(|p| p.get_property::<String>("PlaybackStatus").ok())
            .is_some_and(|s| s == "Playing")
    }

    /// The player to follow: the current one while it plays, else any
    /// playing one, else the current one, else the first.
    fn choose(&mut self) -> Option<String> {
        let live = self.list();
        self.proxies.retain(|k, _| live.contains(k));
        let cands: Vec<String> = live
            .into_iter()
            .filter(|n| self.prefer.as_deref().is_none_or(|p| n.starts_with(p)))
            .collect();
        if cands.is_empty() {
            return None;
        }
        let cur = self.current.clone().filter(|c| cands.contains(c));
        if let Some(c) = &cur {
            if self.playing(c) {
                return cur;
            }
        }
        for n in &cands {
            if self.playing(n) {
                return Some(n.clone());
            }
        }
        cur.or_else(|| cands.first().cloned())
    }

    fn poll(&mut self, seq: u64) -> Snapshot {
        let name = self.choose();
        self.current = name.clone();
        let mut snap = Snapshot { seq, name: name.clone(), at: Some(Instant::now()), ..Default::default() };
        let Some(name) = name else { return snap };
        let Some(p) = self.proxy(&name) else { return snap };
        let md: HashMap<String, Value> = p
            .get_property::<HashMap<String, OwnedValue>>("Metadata")
            .map(|m| m.into_iter().map(|(k, v)| (k, Value::from(v))).collect())
            .unwrap_or_default();
        let track = track_from_metadata(&md, &name);
        let has = !track.title.is_empty() || !track.artist.is_empty();
        snap.track = has.then_some(track);
        snap.playing = p.get_property::<String>("PlaybackStatus").is_ok_and(|s| s == "Playing");
        snap.position = p
            .get_property::<OwnedValue>("Position")
            .ok()
            .and_then(|v| value_num(&v))
            .map(|us| us.max(0.0) / 1e6);
        snap.at = Some(Instant::now());
        snap
    }

    fn command(&mut self, cmd: Cmd) {
        let Some(name) = self.current.clone() else { return };
        let Some(p) = self.proxy(&name) else { return };
        let _ = match cmd {
            Cmd::PlayPause => p.call_method("PlayPause", &()),
            Cmd::Seek(secs) => p.call_method("Seek", &((secs * 1e6) as i64)),
        };
    }
}

fn run_poller(prefer: Option<String>, shared: Arc<Mutex<Snapshot>>, rx: Receiver<Cmd>) {
    let conn = zbus::blocking::connection::Builder::session()
        .map(|b| b.method_timeout(Duration::from_secs(2)))
        .and_then(|b| b.build());
    let Ok(conn) = conn else {
        if let Ok(mut s) = shared.lock() {
            s.no_bus = true;
            s.seq += 1;
        }
        return;
    };
    let mut poller = Poller { conn, prefer, proxies: HashMap::new(), current: None };
    let mut seq = 0;
    loop {
        seq += 1;
        let snap = poller.poll(seq);
        match shared.lock() {
            Ok(mut s) => *s = snap,
            Err(_) => return,
        }
        // wait for the next poll, or act on a key right away and poll again
        match rx.recv_timeout(POLL) {
            Ok(cmd) => poller.command(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// The UI side: the latest snapshot plus a smoothed position.
pub struct PlayerWatch {
    shared: Arc<Mutex<Snapshot>>,
    tx: Sender<Cmd>,
    seen: u64,
    pub name: Option<String>,
    pub track: Option<Track>,
    pub playing: bool,
    pub no_bus: bool,
    rate: f64,
    pos: f64,
    pos_at: Instant,
}

impl PlayerWatch {
    pub fn new(prefer: Option<String>) -> PlayerWatch {
        let shared = Arc::new(Mutex::new(Snapshot::default()));
        let (tx, rx) = channel();
        let s2 = shared.clone();
        std::thread::Builder::new()
            .name("mpris".into())
            .spawn(move || run_poller(prefer, s2, rx))
            .expect("thread");
        PlayerWatch {
            shared,
            tx,
            seen: 0,
            name: None,
            track: None,
            playing: false,
            no_bus: false,
            rate: 1.0,
            pos: 0.0,
            pos_at: Instant::now(),
        }
    }

    /// Takes in the newest snapshot, if there is one.
    pub fn poll(&mut self) {
        let snap = match self.shared.lock() {
            Ok(s) if s.seq != self.seen => s.clone(),
            _ => return,
        };
        self.seen = snap.seq;
        self.no_bus = snap.no_bus;
        self.name = snap.name;
        self.track = snap.track;
        self.playing = snap.playing;
        let (Some(real), Some(at)) = (snap.position, snap.at) else { return };
        let guess = self.position_at(at);
        // Snap on seeks/pauses; otherwise ease toward the reported value so
        // the lyrics don't jitter with the player's coarse updates.
        self.pos = if !self.playing || (real - guess).abs() > 0.35 { real } else { guess + (real - guess) * 0.3 };
        self.pos_at = at;
    }

    fn position_at(&self, t: Instant) -> f64 {
        if self.playing {
            self.pos + t.saturating_duration_since(self.pos_at).as_secs_f64() * self.rate
        } else {
            self.pos
        }
    }

    pub fn position(&self) -> f64 {
        self.position_at(Instant::now())
    }

    pub fn has_player(&self) -> bool {
        self.name.is_some()
    }

    pub fn play_pause(&self) {
        let _ = self.tx.send(Cmd::PlayPause);
    }

    pub fn seek(&self, secs: f64) {
        let _ = self.tx.send(Cmd::Seek(secs));
    }

    /// Waits (up to `max`) for the first snapshot, so the first frame
    /// already knows what's playing.
    pub fn wait_first(&mut self, max: Duration) {
        let t0 = Instant::now();
        while t0.elapsed() < max {
            self.poll();
            if self.seen > 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
