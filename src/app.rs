//! The app: follows the player, fetches lyrics and draws every frame.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::big::{patterns, BigText, Mask, HEADROOM};
use crate::cava::{Cava, CAVA_BARS, CAVA_ROWS};
use crate::lrc::{Line, Lyrics};
use crate::octants::OCTANTS;
use crate::palette::{mix, Palette, Rgb};
use crate::player::{PlayerWatch, Track};
use crate::settings::{Colors, Settings};
use crate::sources::{cache_dir, find_lyrics, prune_cache, read_json, track_key, write_json_atomic, MAX_CACHE_FILES};
use crate::term::{Terminal, QUIT, RESIZED, SUSPEND};
use crate::text::{clean_text, text_width, truncate, wrap};

pub const FPS: u32 = 40;
const BIG_ROWS: usize = 4; // terminal rows per row of big text for the sung line
const BIG_MIN_PX: f64 = 6.0; // below this a big line is drawn as normal text
const LINE_GAP: usize = 2; // blank rows between the small lines
const STAGE_GAP: f64 = 2.0; // blank rows around the big sung line
const STAGE_SECS: f64 = 0.55; // how long the lines take to glide to their new places
const HOP_PX: f64 = 2.0; // how far (in quarter rows) a letter bounces as it is sung
const HOP_MIN_SECS: f64 = 0.16; // quickest bounce, for fast singing
const HOP_MAX_SECS: f64 = 0.4; // slowest bounce, even on held notes
pub const MAX_SYNC_OFFSET: f64 = 600.0;

// --- small maths, with Python's rounding and floor division ---------------

pub fn clamp(x: f64) -> f64 {
    x.clamp(0.0, 1.0)
}
fn clamp_to(x: f64, lo: f64, hi: f64) -> f64 {
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}
pub fn ease_out(t: f64) -> f64 {
    let t = clamp(t);
    1.0 - (1.0 - t).powi(3)
}
/// Ease that overshoots a little before settling, for the pop.
fn back_out(t: f64, s: f64) -> f64 {
    let t = clamp(t) - 1.0;
    1.0 + (s + 1.0) * t.powi(3) + s * t.powi(2)
}
fn smooth(t: f64) -> f64 {
    let t = clamp(t);
    t * t * (3.0 - 2.0 * t)
}
/// Python's round(): halves go to the even neighbour.
fn pround(x: f64) -> i64 {
    x.round_ties_even() as i64
}
fn fdiv(a: i64, b: i64) -> i64 {
    a.div_euclid(b)
}

pub fn fg(c: Rgb) -> String {
    format!("\x1b[38;2;{};{};{}m", c.0 as i64, c.1 as i64, c.2 as i64)
}

// --- canvas ----------------------------------------------------------------

#[derive(Clone)]
pub enum Paint {
    One(Rgb),
    Each(Vec<Rgb>),
}

struct Run {
    col: i64,
    text: Vec<char>,
    paint: Paint,
    bold: bool,
}

/// Rows of (col, text, colour, bold) runs, flattened to one escape string.
pub struct Canvas {
    pub cols: usize,
    pub rows: usize,
    runs: Vec<Vec<Run>>,
}

impl Canvas {
    pub fn new(cols: usize, rows: usize) -> Canvas {
        Canvas { cols, rows, runs: (0..rows).map(|_| Vec::new()).collect() }
    }

    pub fn put(&mut self, row: i64, col: i64, text: &[char], paint: Paint, bold: bool) {
        if row >= 0 && (row as usize) < self.rows && !text.is_empty() {
            self.runs[row as usize].push(Run { col: col.max(0), text: text.to_vec(), paint, bold });
        }
    }

    pub fn put_str(&mut self, row: i64, col: i64, text: &str, paint: Paint, bold: bool) {
        let c: Vec<char> = text.chars().collect();
        self.put(row, col, &c, paint, bold);
    }

    pub fn centered(&mut self, row: i64, text: &str, paint: Paint, bold: bool) {
        let col = fdiv(self.cols as i64 - text_width(text) as i64, 2).max(0);
        self.put_str(row, col, text, paint, bold);
    }

    /// (escape string, row strings); unchanged rows are skipped.
    pub fn render(&mut self, previous: Option<&Vec<String>>) -> (String, Vec<String>) {
        let mut rows_out = Vec::with_capacity(self.rows);
        for (r, runs) in self.runs.iter_mut().enumerate() {
            let mut out = format!("\x1b[{};1H\x1b[0m\x1b[2K", r + 1);
            runs.sort_by_key(|x| x.col); // stable, like Python's sorted()
            for run in runs.iter() {
                out.push_str(&format!("\x1b[{};{}H", r + 1, run.col + 1));
                out.push_str(if run.bold { "\x1b[1m" } else { "\x1b[22m" });
                match &run.paint {
                    Paint::Each(colors) => {
                        let mut last = String::new();
                        for (ch, c) in run.text.iter().zip(colors.iter()) {
                            let code = fg(*c);
                            if code != last {
                                out.push_str(&code);
                                last = code;
                            }
                            out.push(*ch);
                        }
                    }
                    Paint::One(c) => {
                        out.push_str(&fg(*c));
                        out.extend(run.text.iter());
                    }
                }
            }
            rows_out.push(out);
        }
        let changed: Vec<&String> = match previous {
            Some(p) if p.len() == rows_out.len() => rows_out.iter().zip(p.iter()).filter(|(s, p)| s != p).map(|(s, _)| s).collect(),
            _ => rows_out.iter().collect(),
        };
        if changed.is_empty() {
            return (String::new(), rows_out);
        }
        let mut s = String::from("\x1b[?2026h");
        for c in changed {
            s.push_str(c);
        }
        s.push_str("\x1b[0m\x1b[?2026l");
        (s, rows_out)
    }
}

/// Fades colours toward the background by visibility.
#[derive(Clone, Copy)]
struct Shade {
    bg: Rgb,
    k: f64,
}

impl Shade {
    fn of(&self, c: Rgb, a: f64) -> Rgb {
        mix(self.bg, c, a * self.k)
    }
}

// --- the app -----------------------------------------------------------------

struct Block {
    y: i64,
    h: usize,
    rows: Vec<(usize, usize)>,
    gap: bool,
}

struct FetchResult {
    gen: u64,
    lyrics: Option<Lyrics>,
    status: String,
}

/// Where the track info comes from: the live player, or a fixed one (tests).
pub enum Source {
    Live(PlayerWatch),
    Fixed { track: Option<Track>, playing: bool, pos: f64 },
}

pub struct App {
    pub pal: Palette,
    pub settings: Settings,
    /// the palette should come from the terminal, asked once it's set up
    want_term_colors: bool,
    /// follows the wallpaper while its colours are on (m)
    matugen: Option<crate::matugen::Watch>,
    /// whether matugen has given colours yet (a first failure turns m off)
    matugen_got: bool,
    /// what m goes back to
    colors_before: Option<(Colors, Palette)>,
    pub sync: Option<crate::sync::Sync>,
    publish_rx: Option<Receiver<Result<(), String>>>,
    publish_cancel: Arc<std::sync::atomic::AtomicBool>,
    pub source: Source,
    pub track: Option<Track>,
    pub playing: bool,
    has_player: bool,
    no_bus: bool,
    track_id: Option<(String, String, String, String)>,
    pub lyrics: Option<Rc<Lyrics>>,
    lyrics_id: u64,
    pub status: String,
    pub loading: bool,
    gen: Arc<AtomicU64>,
    results_tx: Sender<FetchResult>,
    results_rx: Receiver<FetchResult>,
    offsets: HashMap<String, f64>,
    pub offset: f64,
    toast: (String, f64),
    pub chrome: bool,
    cava: Cava,
    pub cava_on: bool,
    cava_peak: f64,
    big: Option<BigText>,
    pub big_on: bool,
    scroll: Option<f64>,
    active: i64,
    active_since: f64,
    emph: HashMap<usize, f64>,
    stage_key: Option<(i64, u64, usize, usize, i64)>,
    stage_now: Option<Vec<(f64, f64)>>,
    stage_from: Option<Vec<(f64, f64)>>,
    stage_target: Vec<(f64, f64)>,
    stage_at: f64,
    track_since: f64,
    pause_dim: f64,
    pub last_rows: Option<Vec<String>>,
    layout_key: Option<(u64, usize)>,
    blocks: Vec<Block>,
    total_h: i64,
    big_wrap: HashMap<usize, ((Vec<char>, u64, i64, u64), Vec<(usize, usize)>, f64)>,
    dots_at: Option<f64>,
    dots_phase: f64,
    // clock and screen; tests pin these
    start: Instant,
    pub fake_now: Option<f64>,
    pub fake_size: Option<(usize, usize)>,
    pub fake_cell: Option<(f64, f64)>,
    pub no_fetch: bool,
}

pub fn offsets_file() -> std::path::PathBuf {
    cache_dir().join("offsets.json")
}

pub fn load_offsets(path: &std::path::Path) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    if let Some(Value::Object(m)) = read_json(path) {
        for (k, v) in m {
            let Some(v) = crate::text::json_num(Some(&v)) else { continue };
            let v = v.clamp(-MAX_SYNC_OFFSET, MAX_SYNC_OFFSET);
            if k.len() == 20 && k.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) && v != 0.0 {
                out.insert(k, v);
            }
        }
    }
    out
}

/// The palette a colours setting starts with, and whether the terminal
/// should be asked for its colours. Wallpaper colours start from the auto
/// look (without asking the terminal) until matugen has answered.
pub fn palette_for(c: Colors) -> (Palette, bool) {
    let dms = crate::palette::palette_file();
    let wal = crate::palette::wal_file();
    match c {
        Colors::Dms => (Palette::load(dms), false),
        Colors::Wal => (Palette::load_wal(wal), false),
        Colors::Builtin => (Palette::builtin(), false),
        Colors::Terminal => (Palette::builtin(), true),
        Colors::Auto | Colors::Matugen if dms.is_file() => (Palette::load(dms), false),
        Colors::Auto | Colors::Matugen if wal.is_file() => (Palette::load_wal(wal), false),
        Colors::Auto => (Palette::builtin(), true),
        Colors::Matugen => (Palette::builtin(), false),
    }
}

impl App {
    pub fn new(source: Source) -> App {
        let (tx, rx) = channel();
        let big = BigText::load();
        let settings = Settings::load();
        let (pal, want_term_colors) = palette_for(settings.colors);
        let big_wanted = settings.big.unwrap_or_else(crate::settings::terminal_draws_octants);
        let mut app = App {
            pal,
            want_term_colors,
            matugen: None,
            matugen_got: false,
            colors_before: None,
            sync: None,
            publish_rx: None,
            publish_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            source,
            track: None,
            playing: false,
            has_player: false,
            no_bus: false,
            track_id: None,
            lyrics: None,
            lyrics_id: 0,
            status: String::new(),
            loading: false,
            gen: Arc::new(AtomicU64::new(0)),
            results_tx: tx,
            results_rx: rx,
            offsets: load_offsets(&offsets_file()),
            offset: 0.0,
            toast: (String::new(), 0.0),
            chrome: settings.header,
            cava: Cava::new(),
            cava_on: settings.visualizer,
            cava_peak: 0.0,
            big_on: big.is_some() && big_wanted,
            big,
            scroll: None,
            active: -2,
            active_since: 0.0,
            emph: HashMap::new(),
            stage_key: None,
            stage_now: None,
            stage_from: None,
            stage_target: vec![],
            stage_at: 0.0,
            track_since: 0.0,
            pause_dim: 0.0,
            last_rows: None,
            layout_key: None,
            blocks: vec![],
            total_h: 0,
            big_wrap: HashMap::new(),
            dots_at: None,
            dots_phase: 0.0,
            start: Instant::now(),
            fake_now: None,
            fake_size: None,
            fake_cell: None,
            no_fetch: false,
            settings,
        };
        if app.big.is_some() && app.settings.big.is_none() && !big_wanted {
            app.toast = ("press p for big lyrics (needs a terminal that draws octants)".into(), app.now() + 2.0);
        }
        app.track_since = app.now();
        app
    }

    pub fn now(&self) -> f64 {
        // offset so the clock never starts near zero (phases look the same)
        self.fake_now.unwrap_or_else(|| 1000.0 + self.start.elapsed().as_secs_f64())
    }

    fn size(&self) -> (usize, usize) {
        self.fake_size.unwrap_or_else(Terminal::size)
    }

    fn cell_px(&self) -> (f64, f64) {
        self.fake_cell.unwrap_or_else(Terminal::cell_px)
    }

    pub fn position(&self) -> f64 {
        match &self.source {
            Source::Live(w) => w.position(),
            Source::Fixed { pos, .. } => *pos,
        }
    }

    pub fn set_lyrics(&mut self, lyrics: Option<Lyrics>) {
        self.lyrics = lyrics.map(Rc::new);
        self.lyrics_id += 1;
    }

    // offsets are remembered per track
    fn save_offsets(&self) {
        let m: Map<String, Value> = self.offsets.iter().map(|(k, v)| (k.clone(), Value::from(*v))).collect();
        write_json_atomic(&offsets_file(), &Value::Object(m));
    }

    fn nudge(&mut self, delta: Option<f64>) {
        let Some(t) = &self.track else { return };
        let key = track_key(t);
        self.offset = match delta {
            None => 0.0,
            Some(d) => ((self.offset + d).clamp(-MAX_SYNC_OFFSET, MAX_SYNC_OFFSET) * 100.0).round_ties_even() / 100.0,
        };
        if self.offset != 0.0 {
            self.offsets.insert(key, self.offset);
        } else {
            self.offsets.remove(&key);
        }
        self.save_offsets();
        let sign = if self.offset > 0.0 { "+" } else { "" };
        let hint = if self.offset < 0.0 {
            "  (lyrics later)"
        } else if self.offset > 0.0 {
            "  (lyrics earlier)"
        } else {
            ""
        };
        self.show_toast(&format!("sync {sign}{:.1}s{hint}", self.offset));
    }

    fn start_matugen(&mut self) {
        self.matugen_got = false;
        if !self.no_fetch {
            self.matugen = Some(crate::matugen::Watch::start(self.settings.wallpaper.clone()));
        }
    }

    /// m: wallpaper colours on or off (remembered).
    pub fn toggle_matugen(&mut self) {
        if self.settings.colors == Colors::Matugen {
            self.matugen_off();
            self.show_toast("wallpaper colours off");
        } else {
            self.colors_before = Some((self.settings.colors, self.pal.clone()));
            self.settings.colors = Colors::Matugen;
            self.save_settings();
            self.start_matugen();
            self.show_toast("reading your wallpaper…");
        }
    }

    fn matugen_off(&mut self) {
        self.matugen = None;
        let (c, pal) = self.colors_before.take().unwrap_or_else(|| (Colors::Auto, palette_for(Colors::Auto).0));
        self.settings.colors = c;
        self.pal = pal;
        self.save_settings();
    }

    fn take_matugen(&mut self) {
        let mut msgs = Vec::new();
        if let Some(w) = &self.matugen {
            while let Ok(m) = w.rx.try_recv() {
                msgs.push(m);
            }
        }
        for m in msgs {
            match m {
                crate::matugen::Msg::Colors(c) => {
                    self.pal = Palette::from_material(&|n| c.get(n).copied());
                    if !self.matugen_got {
                        self.show_toast("colours from your wallpaper");
                    }
                    self.matugen_got = true;
                }
                crate::matugen::Msg::Failed(e) if !self.matugen_got => {
                    // never worked: go back to the colours from before
                    self.matugen_off();
                    self.show_toast(&e);
                }
                crate::matugen::Msg::Failed(e) => self.show_toast(&e), // keep the last good colours
            }
        }
    }

    fn save_settings(&self) {
        if !self.no_fetch {
            self.settings.save(); // offscreen tests never write the real file
        }
    }

    fn show_toast(&mut self, text: &str) {
        self.toast = (text.to_string(), self.now());
    }

    fn fetch(&mut self, refetch: bool) {
        let gen = self.gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.set_lyrics(None);
        self.status.clear();
        self.loading = true;
        self.layout_key = None;
        let Some(track) = self.track.clone() else { return };
        if self.no_fetch {
            return;
        }
        let cur = self.gen.clone();
        let tx = self.results_tx.clone();
        let extra = self.settings.sources();
        let _ = std::thread::Builder::new().name("fetch".into()).spawn(move || {
            for attempt in 0..6u64 {
                let found = std::panic::catch_unwind(|| find_lyrics(&track, refetch, extra));
                let (lyr, mut msg) = match found {
                    Ok(r) => r,
                    Err(_) => (None, "error: couldn't read the lyrics".to_string()),
                };
                if cur.load(Ordering::SeqCst) != gen {
                    return;
                }
                let offline = msg.starts_with("couldn't reach");
                if offline && attempt < 5 {
                    msg += " · retrying";
                }
                if tx.send(FetchResult { gen, lyrics: lyr, status: clean_text(&msg, 200) }).is_err() || !offline {
                    return;
                }
                // lrclib rate-limits now and then; try again shortly
                for _ in 0..20 * (attempt + 1) {
                    std::thread::sleep(Duration::from_secs(1));
                    if cur.load(Ordering::SeqCst) != gen {
                        return;
                    }
                }
            }
        });
    }

    fn take_results(&mut self) {
        while let Ok(r) = self.results_rx.try_recv() {
            if r.gen != self.gen.load(Ordering::SeqCst) {
                continue;
            }
            self.set_lyrics(r.lyrics);
            self.status = r.status;
            self.loading = false;
            self.layout_key = None;
            self.scroll = None;
            self.stage_key = None;
            self.stage_now = None;
        }
    }

    /// Keys while syncing. True if the key was used up here.
    fn on_sync_key(&mut self, k: &str) -> bool {
        let pos = self.position();
        let now = self.now();
        let Some(sy) = self.sync.as_mut() else { return false };
        if sy.saved {
            if matches!(k, "u" | "U") && !sy.uploading {
                if sy.confirm_at.is_some_and(|t| now - t < 6.0) {
                    sy.uploading = true;
                    sy.confirm_at = None;
                    let (track, synced, plain) = (sy.track.clone(), sy.to_lrc(), sy.plain());
                    let (tx, rx) = channel();
                    self.publish_rx = Some(rx);
                    self.publish_cancel.store(false, Ordering::SeqCst);
                    let cancel = self.publish_cancel.clone();
                    let _ = std::thread::Builder::new().name("publish".into()).spawn(move || {
                        let r = std::panic::catch_unwind(|| crate::sync::publish(&track, &synced, &plain, crate::sources::LRCLIB, &cancel))
                            .unwrap_or_else(|_| Err("publishing failed".into()));
                        let _ = tx.send(r);
                    });
                    self.show_toast("sharing on lrclib.net… (solving its challenge)");
                } else {
                    sy.confirm_at = Some(now);
                    self.show_toast("press u again to publish to lrclib.net: public, for everyone");
                }
                return true;
            }
            if sy.uploading && k == "\x1b" {
                self.publish_cancel.store(true, Ordering::SeqCst);
            }
            if !sy.uploading {
                self.sync = None;
                self.layout_key = None;
            }
            return k != "q" && k != "Q";
        }
        match k {
            " " | "\n" | "\r" => match sy.stamp(pos) {
                crate::sync::Stamp::Next => {}
                crate::sync::Stamp::TooEarly => self.show_toast("that's before the last line: ⌫ to redo it"),
                crate::sync::Stamp::Done => {
                    if sy.save() {
                        let lrc = sy.to_lrc();
                        let length = Some(sy.track.length).filter(|l| *l > 0.0);
                        self.set_lyrics(Lyrics::parse(&lrc, "your sync", length));
                        self.layout_key = None;
                        self.stage_key = None;
                        self.stage_now = None;
                        self.show_toast("saved your sync");
                    } else {
                        self.show_toast("couldn't save the sync");
                        self.sync = None;
                    }
                }
            },
            "\x7f" | "\x08" => {
                if let Some(to) = sy.undo() {
                    if let Source::Live(w) = &self.source {
                        w.seek(to - pos);
                    }
                }
            }
            "\x1b" => {
                self.sync = None;
                self.show_toast("sync cancelled");
            }
            "q" | "Q" | "\x1b[C" | "\x1b[D" => return false,
            _ => {}
        }
        true
    }

    pub fn on_key(&mut self, k: &str) {
        if self.sync.is_some() && self.on_sync_key(k) {
            return;
        }
        match k {
            "s" | "S" => {
                let made = match (&self.lyrics, &self.track) {
                    (Some(l), Some(t)) if !l.instrumental => crate::sync::Sync::new(l, t),
                    _ => None,
                };
                match made {
                    Some(sy) => {
                        self.sync = Some(sy);
                        self.show_toast("sync mode: play from the start, tap space as each line begins");
                    }
                    None => self.show_toast("sync mode needs lyrics to time"),
                }
            }
            "q" | "Q" | "\x1b" => QUIT.store(true, Ordering::SeqCst),
            " " => {
                if let Source::Live(w) = &self.source {
                    w.play_pause();
                }
            }
            "\x1b[C" | "\x1b[D" => {
                if let Source::Live(w) = &self.source {
                    w.seek(if k == "\x1b[C" { 5.0 } else { -5.0 });
                }
            }
            "+" | "=" | "\x1b[A" => self.nudge(Some(0.1)),
            "-" | "_" | "\x1b[B" => self.nudge(Some(-0.1)),
            "0" => self.nudge(None),
            "r" | "R" if self.track.is_some() => {
                self.show_toast("fetching lyrics again…");
                self.fetch(true);
            }
            "p" | "P" => {
                if self.big.is_none() {
                    self.show_toast("big lyrics unavailable");
                } else {
                    self.big_on = !self.big_on;
                    self.settings.big = Some(self.big_on);
                    self.save_settings();
                    let m = if self.big_on { "big lyrics on" } else { "big lyrics off" };
                    self.show_toast(m);
                }
            }
            "m" | "M" => self.toggle_matugen(),
            "c" | "C" => {
                if !self.cava.running() {
                    self.show_toast("visualizer needs cava");
                } else {
                    self.cava_on = !self.cava_on;
                    self.settings.visualizer = self.cava_on;
                    self.save_settings();
                    let m = if self.cava_on { "visualizer on" } else { "visualizer off" };
                    self.show_toast(m);
                }
            }
            "h" | "H" => {
                self.chrome = !self.chrome;
                self.settings.header = self.chrome;
                self.save_settings();
                self.layout_key = None;
            }
            _ => {}
        }
    }

    pub fn update(&mut self) {
        match &mut self.source {
            Source::Live(w) => {
                w.poll();
                self.track = w.track.clone();
                self.playing = w.playing;
                self.has_player = w.has_player();
                self.no_bus = w.no_bus;
            }
            Source::Fixed { track, playing, .. } => {
                self.track = track.clone();
                self.playing = *playing;
                self.has_player = track.is_some();
            }
        }
        self.pal.refresh();
        self.take_matugen();
        self.take_results();
        if let Some(rx) = &self.publish_rx {
            if let Ok(r) = rx.try_recv() {
                self.publish_rx = None;
                if let Some(sy) = self.sync.as_mut() {
                    sy.uploading = false;
                }
                match r {
                    Ok(()) => self.show_toast("shared on lrclib.net, thank you!"),
                    Err(e) => self.show_toast(&clean_text(&e, 120)),
                }
            }
        }
        let tid = self.track.as_ref().map(Track::id);
        if tid != self.track_id {
            self.track_id = tid;
            if self.sync.as_ref().is_some_and(|s| !s.uploading) {
                self.sync = None; // timings belong to the song that was playing
            }
            self.track_since = self.now();
            self.active = -2;
            self.emph.clear();
            self.scroll = None;
            self.stage_key = None;
            self.stage_now = None;
            if let Some(t) = &self.track {
                self.offset = self.offsets.get(&track_key(t)).copied().unwrap_or(0.0);
                self.fetch(false);
            } else {
                self.gen.fetch_add(1, Ordering::SeqCst);
                self.set_lyrics(None);
                self.status.clear();
                self.loading = false;
            }
        }
    }

    // -- layout ---------------------------------------------------------------

    fn layout(&mut self, width: usize) {
        let key = (self.lyrics_id, width);
        if self.layout_key == Some(key) {
            return;
        }
        self.layout_key = Some(key);
        self.big_wrap.clear();
        self.blocks.clear();
        let mut y = 0i64;
        if let Some(lyr) = &self.lyrics {
            for line in &lyr.lines {
                let gap = line.text.is_empty();
                let rows = if gap { vec![] } else { wrap(&line.text, width) };
                let h = if gap { 1 } else { rows.len() };
                self.blocks.push(Block { y, h, rows, gap });
                y += (h + LINE_GAP) as i64;
            }
        }
        self.total_h = y;
    }

    pub fn active_index(lines: &[Line], pos: f64) -> i64 {
        let (mut lo, mut hi, mut idx) = (0i64, lines.len() as i64 - 1, -1i64);
        while lo <= hi {
            let mid = (lo + hi) / 2;
            if lines[mid as usize].t <= pos {
                idx = mid;
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        idx
    }

    // -- frame ----------------------------------------------------------------

    pub fn frame(&mut self, dt: f64) -> String {
        let (cols, rows) = self.size();
        let mut cv = Canvas::new(cols, rows);
        let pal = self.pal.clone();
        let now = self.now();
        let pos = self.position() + self.offset;

        let target_dim = if self.playing || self.track.is_none() { 0.0 } else { 1.0 };
        self.pause_dim += (target_dim - self.pause_dim) * (1.0 - (-dt * 6.0).exp());
        // global fade-in after a track change
        let intro = ease_out((now - self.track_since) / 0.6);
        let shade = Shade { bg: pal.bg, k: intro * (1.0 - 0.45 * self.pause_dim) };

        let rows_i = rows as i64;
        let top = if self.chrome { 3 } else { 1 };
        let mut bottom = rows_i - if self.chrome { 3 } else { 1 };
        if self.chrome {
            self.draw_header(&mut cv, shade, cols);
            self.draw_progress(&mut cv, shade, cols, rows);
        }
        let cava_running = self.cava.running();
        if self.cava_on && cava_running && self.track.is_some() && bottom - top >= 18 {
            self.draw_cava(&mut cv, shade, bottom - CAVA_ROWS as i64, cols);
            bottom -= CAVA_ROWS as i64 + 1;
        }
        let area_h = bottom - top;
        let center = top + fdiv(area_h, 2);

        if area_h < 3 || cols < 20 {
            cv.centered(fdiv(rows_i, 2), "♪", Paint::One(shade.of(pal.primary, 1.0)), false);
        } else if self.track.is_none() {
            if self.no_bus {
                self.draw_message(&mut cv, shade, center, now, "♪", "can't reach the session bus", "players can't be seen without D-Bus; retrying", false);
            } else {
                let sub = if !self.has_player { "start something in any player" } else { "" };
                self.draw_message(&mut cv, shade, center, now, "♪", "nothing playing", sub, false);
            }
        } else if self.loading {
            self.draw_message(&mut cv, shade, center, now, "", "looking for lyrics", "", true);
        } else if self.lyrics.as_ref().is_some_and(|l| l.instrumental) {
            self.draw_message(&mut cv, shade, center, now, "♫", "instrumental", "enjoy the music", false);
        } else if self.lyrics.as_ref().is_none_or(|l| l.lines.is_empty()) {
            let status = if self.status.is_empty() { "no lyrics found".to_string() } else { self.status.clone() };
            self.draw_message(&mut cv, shade, center, now, "♪", &status, "r to search again", false);
        } else if self.sync.is_some() {
            self.draw_sync(&mut cv, shade, cols, top, bottom, center);
        } else {
            self.draw_lyrics(&mut cv, shade, cols, top, bottom, center, pos, dt, now);
        }

        let (text, at) = self.toast.clone();
        if !text.is_empty() && now - at < 2.2 {
            let a = clamp((2.2 - (now - at)) / 0.4) * ease_out((now - at) / 0.15);
            let row = if self.chrome { bottom - 1 } else { rows_i - 1 };
            cv.centered(row, &format!(" {text} "), Paint::One(mix(pal.bg, pal.tertiary, a)), true);
        }
        let (out, rows_now) = cv.render(self.last_rows.as_ref());
        self.last_rows = Some(rows_now);
        out
    }

    fn draw_cava(&mut self, cv: &mut Canvas, shade: Shade, top_row: i64, cols: usize) {
        let pal = &self.pal;
        let levels = self.cava.levels.lock().map(|l| l.clone()).unwrap_or_else(|_| vec![0.0; CAVA_BARS]);
        // Our own auto-gain on top of cava's: scale to the recent peak, which
        // falls slowly, so quiet songs still fill the strip.
        let peak = levels.iter().cloned().fold(0.0, f64::max);
        self.cava_peak = peak.max(self.cava_peak * 0.996).max(0.08);
        let levels: Vec<f64> = levels.iter().map(|v| (v / self.cava_peak).min(1.0).powf(0.85)).collect();
        let width = (cols.saturating_sub(8)).min(120).max(10);
        let n = (width + 1) / 2;
        let col0 = fdiv(cols as i64 - (n as i64 * 2 - 1), 2);
        let heights: Vec<f64> = (0..n)
            .map(|j| {
                let x = j as f64 / (n - 1).max(1) as f64 * (CAVA_BARS - 1) as f64;
                let i = x as usize;
                let f = x - i as f64;
                let v = levels[i] * (1.0 - f) + levels[(i + 1).min(CAVA_BARS - 1)] * f;
                v * CAVA_ROWS as f64 * 8.0
            })
            .collect();
        let steps: Vec<char> = " ▁▂▃▄▅▆▇█".chars().collect();
        for r in 0..CAVA_ROWS {
            let level = ((CAVA_ROWS - 1 - r) * 8) as f64; // eighths below this row
            let text: String = heights
                .iter()
                .map(|h| steps[clamp_to(h - level, 0.0, 8.0) as usize].to_string())
                .collect::<Vec<_>>()
                .join(" ");
            if !text.trim().is_empty() {
                let c = mix(pal.primary, pal.tertiary, 1.0 - r as f64 / (CAVA_ROWS - 1).max(1) as f64);
                cv.put_str(top_row + r as i64, col0, &text, Paint::One(shade.of(c, 0.55)), false);
            }
        }
    }

    fn draw_header(&self, cv: &mut Canvas, shade: Shade, cols: usize) {
        let Some(t) = &self.track else { return };
        let icon = if !self.playing { "⏸ " } else { "♪ " };
        let title = truncate(if t.title.is_empty() { "unknown" } else { &t.title }, cols.saturating_sub(8));
        cv.centered(0, &format!("{icon}{title}"), Paint::One(shade.of(self.pal.primary, 1.0)), true);
        let sub: Vec<&str> =
            [t.artist.as_str(), t.album.as_str()].into_iter().filter(|x| !x.is_empty() && *x != t.title).collect();
        if !sub.is_empty() {
            cv.centered(1, &truncate(&sub.join(" · "), cols.saturating_sub(8)), Paint::One(shade.of(self.pal.subtext, 0.75)), false);
        }
    }

    fn draw_progress(&self, cv: &mut Canvas, shade: Shade, cols: usize, rows: usize) {
        let pal = &self.pal;
        let Some(t) = &self.track else { return };
        if t.length <= 0.0 {
            return;
        }
        let length = t.length;
        let cur = clamp_to(self.position(), 0.0, length);
        let fmt = |s: f64| format!("{}:{:02}", (s as i64) / 60, (s as i64) % 60);
        let (left, right) = (fmt(cur), fmt(length));
        let bar_w = (cols as i64 - 8 - left.len() as i64 - right.len() as i64).min(90).max(10);
        let start = fdiv(cols as i64 - bar_w, 2);
        let fill = cur / length * bar_w as f64;
        let mut chars = Vec::new();
        let mut colors = Vec::new();
        for i in 0..bar_w {
            if i < fill as i64 {
                chars.push('━');
                colors.push(shade.of(mix(pal.primary, pal.tertiary, i as f64 / bar_w as f64), 1.0));
            } else if i == fill as i64 {
                chars.push('●');
                colors.push(shade.of(pal.white, 1.0));
            } else {
                chars.push('─');
                colors.push(shade.of(pal.faint, 1.0));
            }
        }
        let row = rows as i64 - 2;
        cv.put(row, start, &chars, Paint::Each(colors), false);
        cv.put_str(row, start - left.len() as i64 - 2, &left, Paint::One(shade.of(pal.subtext, 0.7)), false);
        cv.put_str(row, start + bar_w + 2, &right, Paint::One(shade.of(pal.subtext, 0.7)), false);
        if let Some(lyr) = &self.lyrics {
            if !lyr.source.is_empty() {
                let mut tag = format!("{} · {}", if lyr.synced { "synced" } else { "unsynced" }, lyr.source);
                if self.offset != 0.0 {
                    tag += &format!(" · {:+.1}s", self.offset);
                }
                let col = (cols as i64 - text_width(&tag) as i64 - 2).max(0);
                cv.put_str(rows as i64 - 1, col, &tag, Paint::One(shade.of(pal.faint, 1.0)), false);
            }
        }
    }

    fn draw_sync(&self, cv: &mut Canvas, shade: Shade, cols: usize, top: i64, bottom: i64, center: i64) {
        let pal = &self.pal;
        let Some(sy) = &self.sync else { return };
        let k = sy.stamps.len();
        let n = sy.lines.len();
        let head = if sy.saved { format!("SYNCED  {n}/{n}") } else { format!("SYNC MODE  {k}/{n}") };
        cv.centered(top, &head, Paint::One(shade.of(pal.tertiary, 1.0)), true);
        let hint = if sy.uploading {
            "sharing on lrclib.net… esc: stop"
        } else if sy.saved {
            "saved · u: share on lrclib.net (public) · any other key: done"
        } else {
            "space: this line starts now · ⌫ undo · ←/→ seek · esc cancel"
        };
        // one row above the toasts' row, so they never overlap
        cv.centered(bottom - 3, &truncate(hint, cols.saturating_sub(4)), Paint::One(shade.of(pal.subtext, 0.8)), false);
        let w = cols.saturating_sub(16).max(10);
        for off in -5i64..=6 {
            let i = k as i64 + off;
            let row = center + off * 2;
            if i < 0 || i >= n as i64 || row <= top || row >= bottom - 3 {
                continue;
            }
            let i = i as usize;
            let text = truncate(&sy.lines[i], w);
            if i < k {
                let ts = crate::sync::fmt_ts(sy.stamps[i]);
                cv.centered(row, &format!("{ts} {text}"), Paint::One(shade.of(pal.subtext, 0.55)), false);
            } else if i == k && !sy.saved {
                cv.centered(row, &format!("▶ {text}"), Paint::One(shade.of(pal.primary, 1.0)), true);
            } else {
                cv.centered(row, &text, Paint::One(shade.of(pal.text, 0.5)), false);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_message(&self, cv: &mut Canvas, shade: Shade, center: i64, now: f64, icon: &str, text: &str, sub: &str, spin: bool) {
        let pal = &self.pal;
        let breath = 0.65 + 0.35 * (now * 2.2).sin();
        let spinner: Vec<char> = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".chars().collect();
        let icon = if spin { spinner[((now * 12.0) as i64).rem_euclid(spinner.len() as i64) as usize].to_string() } else { icon.to_string() };
        cv.centered(center - 2, &icon, Paint::One(shade.of(pal.primary, breath)), true);
        // a soft highlight sweeping across the message
        let n = text.chars().count();
        let x0 = (now * 14.0).rem_euclid(n as f64 + 16.0) - 8.0;
        let colors = (0..n).map(|i| shade.of(mix(pal.subtext, pal.white, clamp(1.0 - (i as f64 - x0).abs() / 4.0)), 0.9)).collect();
        cv.centered(center, text, Paint::Each(colors), false);
        if !sub.is_empty() {
            cv.centered(center + 2, sub, Paint::One(shade.of(pal.faint, 1.0)), false);
        }
    }

    /// (pieces, full height in rows) when line i can be drawn big.
    #[allow(clippy::too_many_arguments)]
    fn big_info(
        big: &mut BigText,
        cache: &mut HashMap<usize, ((Vec<char>, u64, i64, u64), Vec<(usize, usize)>, f64)>,
        lines: &[Line],
        i: usize,
        max_cells: f64,
        big_px: i64,
        aspect: f64,
        big_rows: usize,
    ) -> Option<(Vec<(usize, usize)>, f64)> {
        let text = &lines[i].text;
        if !big.supports(text) {
            return None;
        }
        let key = (text.clone(), max_cells.to_bits(), big_px, aspect.to_bits());
        if let Some((k, pieces, h)) = cache.get(&i) {
            if *k == key {
                return Some((pieces.clone(), *h));
            }
        }
        let pieces = big.wrap(text, max_cells, big_px as f64, aspect);
        let h = (pieces.len() * big_rows) as f64;
        cache.insert(i, (key, pieces.clone(), h));
        Some((pieces, h))
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_lyrics(&mut self, cv: &mut Canvas, shade: Shade, cols: usize, top: i64, bottom: i64, center: i64, pos: f64, dt: f64, now: f64) {
        let pal = self.pal.clone();
        let lyr = self.lyrics.clone().unwrap();
        let width = (cols as i64 - 10).min(80).max(10) as usize;
        self.layout(width);
        let area_h = bottom - top;
        let lines = &lyr.lines;

        let act = if lyr.synced {
            let a = Self::active_index(lines, pos);
            if a != self.active {
                self.active = a;
                self.active_since = now;
            }
            a
        } else {
            -1
        };

        // emphasis eases in for the active line and out for the one before
        let keys: Vec<usize> = self.emph.keys().copied().collect();
        for i in keys {
            if i as i64 != act {
                let v = self.emph[&i] - dt / 0.4;
                if v <= 0.0 {
                    self.emph.remove(&i);
                } else {
                    self.emph.insert(i, v);
                }
            }
        }
        if act >= 0 {
            let v = (self.emph.get(&(act as usize)).copied().unwrap_or(0.0) + dt / 0.45).min(1.0);
            self.emph.insert(act as usize, v);
        }

        // Big text for the sung line. Its size follows the emphasis: it grows
        // with a springy overshoot on the way in and shrinks on the way out.
        let mut big = if self.big_on && lyr.synced && cols >= 50 && area_h >= 12 { self.big.take() } else { None };
        let (mut aspect, mut big_rows, mut big_px, mut max_cells) = (1.0, BIG_ROWS, 0i64, 0.0);
        if big.is_some() {
            let (cw, ch) = self.cell_px();
            aspect = ((ch / 4.0) / (cw / 2.0) * 1000.0).round_ties_even() / 1000.0;
            big_rows = if cols >= 90 { BIG_ROWS } else { 3 };
            big_px = (big_rows as f64 * 4.0 / (1.0 + HEADROOM) - 1.0) as i64;
            max_cells = (cols as f64 - 6.0) / 1.12; // room for the pop's overshoot
        }

        // Where every line sits, as (top row, height) relative to the center
        // row. The sung line gets a fixed stage in the middle, as tall as its
        // big text, and the small lines stack evenly above and below it. When
        // the sung line changes, everything glides once from where it was to
        // the new arrangement, then holds still.
        let placed: Vec<(f64, f64)> = if lyr.synced {
            let key = (act, self.lyrics_id, width, cols, if big.is_some() { big_px } else { 0 });
            if self.stage_key != Some(key) {
                self.stage_key = Some(key);
                self.stage_at = now;
                self.stage_from = self.stage_now.take();
                let act_info = if act >= 0 && !self.blocks[act as usize].gap {
                    big.as_mut().and_then(|b| {
                        Self::big_info(b, &mut self.big_wrap, lines, act as usize, max_cells, big_px, aspect, big_rows)
                    })
                } else {
                    None
                };
                self.stage_target = self.stage_layout(act, act_info.map(|i| i.1), big.is_some() || (self.big.is_some() && self.big_on));
            }
            let t = ease_out((now - self.stage_at) / STAGE_SECS);
            let tgt = &self.stage_target;
            let placed = match &self.stage_from {
                Some(frm) if frm.len() == tgt.len() && t < 1.0 => {
                    frm.iter().zip(tgt.iter()).map(|(&(fy, fh), &(ty, th))| (fy + (ty - fy) * t, fh + (th - fh) * t)).collect()
                }
                _ => tgt.clone(),
            };
            self.stage_now = Some(placed.clone());
            placed
        } else {
            let length = self.track.as_ref().map(|t| t.length).filter(|l| *l > 0.0).unwrap_or(1.0);
            let target = clamp(pos / length) * (self.total_h - 2).max(0) as f64;
            let s = self.scroll.get_or_insert(target);
            *s += (target - *s) * (1.0 - (-dt * 9.0).exp());
            let s = *s;
            self.blocks.iter().map(|b| (b.y as f64 - s, b.h as f64)).collect()
        };

        let half = area_h as f64 / 2.0 + 1.0;
        // drifts the sung-text gradient; stepped, so rows that are otherwise
        // still don't have to be resent every frame
        let flow = (now * 10.0).floor() / 10.0 * 1.4;
        let since = now - self.active_since;
        let big_avail = self.big_on && (self.big.is_some() || big.is_some());

        // instrumental intro before the first line
        if lyr.synced && act < 0 && !lines.is_empty() && lines[0].t > 4.0 && !placed.is_empty() {
            let y = center as f64 + placed[0].0 - STAGE_GAP - 1.0;
            self.draw_dots(cv, shade, y, pos, 0.0, lines[0].t, now, 1.0, big_avail);
        }

        for i in 0..self.blocks.len() {
            let (y0, h) = placed[i];
            if y0 + h < -half - 1.0 || y0 > half + 1.0 {
                continue;
            }
            let line = &lines[i];
            let d = (y0 + (h - 1.0) / 2.0).abs() / half;
            let vis = clamp(1.0 - d).powf(1.4);
            let e = self.emph.get(&i).copied().unwrap_or(0.0);
            if self.blocks[i].gap {
                if i as i64 == act {
                    let nxt = if i + 1 < lines.len() { lines[i + 1].t } else { line.end };
                    let y = center as f64 + y0 + (h - 1.0) / 2.0;
                    self.draw_dots(cv, shade, y, pos, line.t, nxt, now, ease_out(e), big_avail);
                }
                continue;
            }
            let is_act = i as i64 == act;
            let past = lyr.synced && (i as i64) < act;
            let base = if past { pal.subtext } else { pal.text };
            let next_bonus = if i as i64 == act + 1 && lyr.synced { 0.12 } else { 0.0 };
            let idle = shade.of(base, 0.08 + 0.37 * vis + next_bonus);
            let painter = LinePaint { line, pal: &pal, shade, pos, flow, since, active: is_act, e, idle };

            let mut grow = if is_act { back_out(e, 1.7) } else { smooth(e) };
            let mut info = match big.as_mut() {
                Some(b) => Self::big_info(b, &mut self.big_wrap, lines, i, max_cells, big_px, aspect, big_rows),
                None => None,
            };
            if let Some((_, ih)) = &info {
                // never bigger than the slot it is gliding into or out of, so
                // an outgoing line can't spill over the incoming one
                grow = grow.min(h / ih * if is_act { 1.1 } else { 1.0 });
                if grow * (big_px as f64) < BIG_MIN_PX {
                    info = None;
                }
            }
            if let (Some((pieces, _)), Some(b)) = (info, big.as_mut()) {
                draw_big(cv, b, &pieces, &painter, center as f64 + y0, h, grow, big_px, aspect, top, bottom, pal.bg);
                continue;
            }
            for (r, &(s, t_end)) in self.blocks[i].rows.iter().enumerate() {
                let row = (center as f64 + y0 + r as f64 + 0.5).floor() as i64;
                if row < top || row >= bottom {
                    continue;
                }
                let seg: Vec<char> = line.text[s..t_end].to_vec();
                let segw: usize = seg.iter().map(|&c| crate::text::cell_width(c)).sum();
                let col0 = fdiv(cv.cols as i64 - segw as i64, 2).max(0);
                if e <= 0.001 || !lyr.synced {
                    cv.put(row, col0, &seg, Paint::One(idle), false);
                } else {
                    let colors = (0..seg.len()).map(|j| painter.color(s + j)).collect();
                    cv.put(row, col0, &seg, Paint::Each(colors), e > 0.5);
                }
            }
        }
        if big.is_some() {
            self.big = big;
        }
    }

    /// Resting (top row, height) of every line with line `act` on stage.
    fn stage_layout(&self, act: i64, act_big_h: Option<f64>, big_on: bool) -> Vec<(f64, f64)> {
        let blocks = &self.blocks;
        let mut out = vec![(0.0, 0.0); blocks.len()];
        if act < 0 {
            // intro: the first lines wait below the middle
            let mut y = STAGE_GAP + 1.0;
            for (i, b) in blocks.iter().enumerate() {
                out[i] = (y, b.h as f64);
                y += (b.h + LINE_GAP) as f64;
            }
            return out;
        }
        let a = act as usize;
        let b = &blocks[a];
        let hh = match act_big_h {
            Some(h) if !b.gap => h,
            _ => {
                if b.gap {
                    if big_on {
                        5.0
                    } else {
                        3.0
                    }
                } else {
                    b.h as f64
                }
            }
        };
        let ya = -(fdiv(hh as i64, 2) as f64); // whole rows, or the lines round unevenly
        out[a] = (ya, hh);
        let mut y = ya + hh + STAGE_GAP;
        for i in a + 1..blocks.len() {
            out[i] = (y, blocks[i].h as f64);
            y += (blocks[i].h + LINE_GAP) as f64;
        }
        let mut y = ya - STAGE_GAP;
        for i in (0..a).rev() {
            y -= blocks[i].h as f64;
            out[i] = (y, blocks[i].h as f64);
            y -= LINE_GAP as f64;
        }
        out
    }

    /// Three dots that fill up over an instrumental break, bouncing in turn.
    #[allow(clippy::too_many_arguments)]
    fn draw_dots(&mut self, cv: &mut Canvas, shade: Shade, y: f64, pos: f64, start: f64, end: f64, now: f64, e: f64, big: bool) {
        let pal = self.pal.clone();
        let span = (end - start).max(0.1);
        let prog = clamp((pos - start) / span);
        // fade out just before the next line comes in
        let out = clamp((end - pos) / 0.5);
        let mut dot_colors: Vec<Rgb> = (0..3)
            .map(|k| {
                let kf = k as f64;
                let f = clamp(prog * 3.0 - kf);
                let breath = 0.75 + 0.25 * (now * 3.0 - kf * 0.7).sin();
                let c = mix(mix(pal.bg, pal.text, 0.3), mix(pal.primary, pal.tertiary, kf / 2.0), ease_out(f));
                shade.of(c, breath * e * out)
            })
            .collect();
        if !big {
            let col0 = fdiv(cv.cols as i64 - 5, 2);
            for (k, c) in dot_colors.iter().enumerate() {
                cv.put_str((y + 0.5).floor() as i64, col0 + 2 * k as i64, "●", Paint::One(*c), false);
            }
            return;
        }

        // Big pixel dots. Each one pops in, bounces with squash and stretch
        // (faster as the next line nears), bursts into sparks when it fills,
        // and hops away just before the line starts.
        let (cw, ch) = self.cell_px();
        let aspect = (ch / 4.0) / (cw / 2.0); // pixel height / width
        let r_dot = 4.0; // dot radius in pixel rows
        let gap_x = pround(13.0 * aspect);
        let (hpx, wpx) = (36usize, (gap_x * 2 + 40).max(1) as usize);
        let cx0 = wpx as f64 / 2.0 - gap_x as f64;
        let base = 24.0; // first dot x, resting center y
        let mut owner = vec![-1i8; hpx * wpx];
        // bounces per second, picking up a little as the next line nears.
        // The phase is stepped frame by frame: now * rate would leap when the
        // rate changes.
        let rate = 0.7 + 0.45 * prog * prog;
        let step = match self.dots_at {
            None => 0.0,
            Some(last) => clamp_to(now - last, 0.0, 0.1),
        };
        self.dots_at = Some(now);
        self.dots_phase = (self.dots_phase + step * rate).rem_euclid(1.0);
        for k in 0..3usize {
            let kf = k as f64;
            // in: staggered spring; out: staggered shrink with a last hop
            let appear = back_out((pos - start - kf * 0.12) / 0.45, 2.4);
            let leave = clamp((end - pos - (2.0 - kf) * 0.09) / 0.4);
            let mut scale = appear * ease_out(leave);
            if scale <= 0.05 {
                continue;
            }
            let ph = (self.dots_phase - kf * 0.16).rem_euclid(1.0);
            // a soft bob: eases up and back down with no hard landing, a
            // gentle stretch while moving and a light squash at the bottom
            let w = 2.0 * std::f64::consts::PI * ph;
            let mut hop = (0.5 - 0.5 * w.cos()) * (5.0 + 2.0 * prog);
            let low = w.cos().max(0.0).powi(3);
            let sy = 1.0 + 0.07 * w.sin().abs() - 0.12 * low;
            let sx = 1.0 - 0.05 * w.sin().abs() + 0.1 * low;
            hop += (1.0 - leave) * 10.0; // flies up as it leaves
            // pop when this dot finishes filling
            let t_full = start + span * (kf + 1.0) / 3.0;
            let ago = pos - t_full;
            if (0.0..0.45).contains(&ago) {
                let bump = (std::f64::consts::PI * ago / 0.45).sin() * (1.0 - ago / 0.45);
                scale *= 1.0 + 0.55 * bump;
                // and a white flash
                let flash = clamp(1.0 - ago / 0.35);
                dot_colors[k] = shade.of(mix(mix(pal.primary, pal.tertiary, kf / 2.0), pal.white, 0.8 * flash), e * out);
            }
            let ry = r_dot * scale * sy;
            let rx = r_dot * scale * sx * aspect;
            let cy = base - ry - hop + r_dot; // bottom stays on the ground
            let cx = cx0 + kf * gap_x as f64;
            for yy in 0..hpx {
                for xx in 0..wpx {
                    let dx = (xx as f64 + 0.5 - cx) / rx.max(0.1);
                    let dy = (yy as f64 + 0.5 - cy) / ry.max(0.1);
                    if dx * dx + dy * dy <= 1.0 {
                        owner[yy * wpx + xx] = k as i8;
                    }
                }
            }
            // sparks flying out of a freshly filled dot
            if (0.0..0.7).contains(&ago) && leave > 0.5 {
                let d = ease_out(ago / 0.7);
                for n in 0..8 {
                    let a = n as f64 / 8.0 * 2.0 * std::f64::consts::PI + kf;
                    let dist = r_dot + 1.5 + 6.5 * d;
                    let sx_ = (cx + a.cos() * dist * aspect) as i64;
                    let sy_ = (cy + a.sin() * dist + 4.0 * d * d) as i64; // they fall a bit
                    for yy in sy_.max(0)..(sy_ + 2).min(hpx as i64) {
                        for xx in sx_.max(0)..(sx_ + 2).min(wpx as i64) {
                            let o = &mut owner[yy as usize * wpx + xx as usize];
                            if *o < 0 {
                                *o = 3 + k as i8;
                            }
                        }
                    }
                }
            }
        }
        let mut colors_by = dot_colors.clone();
        for k in 0..3 {
            let kf = k as f64;
            let t_full = start + span * (kf + 1.0) / 3.0;
            let fade = clamp(1.0 - (pos - t_full) / 0.7).powf(0.6);
            let c = mix(mix(pal.primary, pal.tertiary, kf / 2.0), pal.white, 0.65);
            colors_by.push(shade.of(c, fade * e * out));
        }

        let y_px = pround(y * 4.0 + 2.0 - base); // resting dots sit centered on row y
        let x_px = pround(cv.cols as f64 - wpx as f64 / 2.0);
        let (oy, ox) = (y_px.rem_euclid(4) as usize, x_px.rem_euclid(2) as usize);
        let (fh, fw) = (hpx + oy, wpx + ox);
        let mut full = vec![-1i8; fh * fw];
        let mut m = Mask::new(fh, fw);
        for yy in 0..hpx {
            for xx in 0..wpx {
                let o = owner[yy * wpx + xx];
                full[(yy + oy) * fw + xx + ox] = o;
                if o >= 0 {
                    m.set(yy + oy, xx + ox, true);
                }
            }
        }
        let (prow_n, pcol_n, pats) = patterns(&m);
        for r in 0..prow_n {
            for c in 0..pcol_n {
                let p = pats[r * pcol_n + c];
                if p == 0 {
                    continue;
                }
                // whichever dot or spark covers most of the cell
                let mut counts = [0u8; 6];
                for dy in 0..4 {
                    for dx in 0..2 {
                        let (yy, xx) = (r * 4 + dy, c * 2 + dx);
                        if yy < fh && xx < fw {
                            let o = full[yy * fw + xx];
                            if o >= 0 {
                                counts[o as usize] += 1;
                            }
                        }
                    }
                }
                let mut best = 0;
                for i in 1..6 {
                    if counts[i] > counts[best] {
                        best = i;
                    }
                }
                // only the cells with pixels in them, so blank ones never
                // wipe out a lyric that shares the row
                let row = fdiv(y_px, 4) + r as i64;
                cv.put(row, fdiv(x_px, 2) + c as i64, &[OCTANTS[p as usize]], Paint::One(colors_by[best]), false);
            }
        }
    }

    pub fn run(&mut self) {
        prune_cache(&cache_dir(), MAX_CACHE_FILES);
        self.cava.start(&cache_dir(), FPS);
        let Ok(term) = Terminal::enter() else {
            self.cava.stop();
            return;
        };
        if self.want_term_colors {
            self.pal = Palette::from_terminal(crate::term::query_colors());
        }
        if self.settings.colors == Colors::Matugen {
            self.start_matugen();
        }
        if let Source::Live(w) = &mut self.source {
            w.wait_first(Duration::from_secs(1));
        }
        let mut last = self.now();
        while !QUIT.load(Ordering::SeqCst) {
            if SUSPEND.swap(false, Ordering::SeqCst) {
                term.suspend();
            }
            if RESIZED.swap(false, Ordering::SeqCst) {
                self.last_rows = None;
            }
            self.update();
            let now = self.now();
            let dt = (now - last).min(0.1);
            last = now;
            let out = self.frame(dt);
            if !out.is_empty() {
                term.write(&out);
            }
            for k in term.keys(1.0 / FPS as f64) {
                self.on_key(&k);
            }
        }
        drop(term);
        self.cava.stop();
    }
}

/// Colour of character k of a lyric line, sung or not.
struct LinePaint<'a> {
    line: &'a Line,
    pal: &'a Palette,
    shade: Shade,
    pos: f64,
    flow: f64,
    since: f64,
    active: bool,
    e: f64,
    idle: Rgb,
}

impl LinePaint<'_> {
    fn color(&self, k: usize) -> Rgb {
        let pal = self.pal;
        let ct = self.line.char_times[k];
        let nt = self.line.char_times.get(k + 1).copied().unwrap_or(ct + 0.12);
        let fill = if self.active { clamp((self.pos - ct) / (nt - ct).max(0.04)) } else { 1.0 };
        let wave = 0.5 + 0.5 * (k as f64 * 0.18 - self.flow).sin();
        let mut sung = mix(pal.primary, pal.tertiary, wave);
        // a bright crest riding just behind the fill edge
        let crest = if self.active { clamp(1.0 - (self.pos - ct - 0.08).abs() / 0.22) } else { 0.0 };
        sung = mix(sung, pal.white, crest * 0.75);
        let mut c = mix(mix(pal.bg, pal.text, 0.82), sung, ease_out(fill));
        let reveal = if self.active {
            // bloom: letters brighten in a ripple as the line arrives, with a
            // light sheen running across them
            let sheen = clamp(1.0 - (self.since * 70.0 - k as f64).abs() / 5.0) * clamp(1.0 - self.since / 0.9);
            c = mix(c, pal.white, sheen * 0.9);
            ease_out((self.since - k as f64 * 0.014) / 0.25)
        } else {
            1.0
        };
        self.shade.of(mix(self.idle, c, self.e * reveal), 1.0)
    }
}

/// Draws a line as big octant text, centred in its block at `grow` (0..~1.1)
/// of full size; the letter being sung bounces up a little.
#[allow(clippy::too_many_arguments)]
fn draw_big(
    cv: &mut Canvas,
    big: &mut BigText,
    pieces: &[(usize, usize)],
    paint: &LinePaint,
    y_top: f64,
    h_rows: f64,
    grow: f64,
    big_px: i64,
    aspect: f64,
    top: i64,
    bottom: i64,
    bg: Rgb,
) {
    let line = paint.line;
    let px_h = (pround(big_px as f64 * grow) as f64).max(BIG_MIN_PX) as i64;
    let maps: Vec<_> = pieces.iter().map(|&(s, e)| (big.bitmap(&line.text[s..e], px_h, aspect), s, e)).collect();
    let total: usize = maps.iter().map(|m| m.0.mask.h).sum();
    // Everything goes into one pixel canvas first: wrapped pieces can share a
    // terminal row, and it places the text in quarter-row steps.
    let y_px = pround((y_top + h_rows / 2.0) * 4.0 - total as f64 / 2.0);
    let oy = y_px.rem_euclid(4) as usize;
    let w_all = cv.cols * 2;
    let h_all = total + oy;
    let mut mask = Mask::new(h_all, w_all);
    let mut owner = vec![-1i32; h_all * w_all]; // char index per pixel
    let mut y = oy;
    for (bm, s, e) in &maps {
        let (s, e) = (*s, *e);
        let (hpx, wfull) = (bm.mask.h, bm.mask.w);
        let x0 = fdiv(w_all as i64 - wfull as i64, 2).max(0) as usize;
        let wpx = wfull.min(w_all.saturating_sub(x0));
        // the bounce edits a copy; the cached mask must stay intact
        let mut m = Mask::new(hpx, wpx);
        for yy in 0..hpx {
            for xx in 0..wpx {
                m.set(yy, xx, bm.mask.get(yy, xx));
            }
        }
        // which character each pixel column belongs to
        let edges = &bm.edges;
        let chars: Vec<i32> = (0..wpx)
            .map(|x| {
                let xv = x as f64 + 0.5;
                let idx = edges.partition_point(|&ed| ed <= xv) as i64 - 1;
                (idx.clamp(0, (e - s) as i64 - 1) + s as i64) as i32
            })
            .collect();
        if paint.active {
            // bounce: each letter pops up and drops back as it is sung, so a
            // little wave runs along the line with the singing
            for k in s..e {
                let ct = line.char_times[k];
                let since_sung = paint.pos - ct;
                // one up-and-down bounce, paced by the lyric timings: as long
                // as a few letters' worth of singing, so fast lines flick and
                // slow ones bounce softly
                let nxt = if k + 1 < e { line.char_times[k + 1] } else { line.word_ends[k] };
                let up = clamp_to((nxt - ct) * 3.0, HOP_MIN_SECS, HOP_MAX_SECS);
                if !(0.0..up).contains(&since_sung) || line.text[k] == ' ' {
                    continue;
                }
                let lift = pround(HOP_PX * (std::f64::consts::PI * since_sung / up).sin());
                let a = pround(edges[k - s]).max(0) as usize;
                let b = (pround(edges[k - s + 1]).max(0) as usize).min(wpx);
                if lift > 0 && b > a {
                    let lift = lift as usize;
                    for xx in a..b {
                        let col: Vec<bool> = (0..hpx).map(|yy| m.get(yy, xx)).collect();
                        for yy in 0..hpx {
                            m.set(yy, xx, if yy + lift < hpx { col[yy + lift] } else { false });
                        }
                    }
                }
            }
        }
        for yy in 0..hpx {
            for xx in 0..wpx {
                if m.get(yy, xx) {
                    mask.set(y + yy, x0 + xx, true);
                    owner[(y + yy) * w_all + x0 + xx] = chars[xx];
                }
            }
        }
        y += hpx;
    }
    let (rows_n, cols_n, pats) = patterns(&mask);
    let row0 = fdiv(y_px, 4);
    let mut palette: HashMap<i32, Rgb> = HashMap::new();
    for r in 0..rows_n {
        let row = row0 + r as i64;
        if row < top || row >= bottom {
            continue;
        }
        let prow = &pats[r * cols_n..(r + 1) * cols_n];
        let Some(c0) = prow.iter().position(|&p| p != 0) else { continue };
        let c1 = prow.iter().rposition(|&p| p != 0).unwrap() + 1;
        let mut chars = Vec::with_capacity(c1 - c0);
        let mut colors = Vec::with_capacity(c1 - c0);
        let mut last: Option<Rgb> = None;
        for c in c0..c1 {
            chars.push(OCTANTS[prow[c] as usize]);
            // the highest char index among the cell's pixels
            let mut k = -1i32;
            for dy in 0..4 {
                for dx in 0..2 {
                    let (yy, xx) = (r * 4 + dy, c * 2 + dx);
                    if yy < h_all && xx < w_all {
                        k = k.max(owner[yy * w_all + xx]);
                    }
                }
            }
            if k >= 0 {
                let col = *palette.entry(k).or_insert_with(|| paint.color(k as usize));
                last = Some(col);
            }
            colors.push(last.unwrap_or(bg));
        }
        cv.put(row, c0 as i64, &chars, Paint::Each(colors), false);
    }
}
