//! Colours from the wallpaper through matugen (the `m` key).
//!
//! matugen always runs with `--dry-run` and an empty config of our own, so
//! the user's matugen templates and hooks never run and nothing on the
//! system is re-themed: we only read the colours it prints.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::palette::{hex_rgb, Rgb};
use crate::sources::{cache_dir, home, read_json, write_atomic, write_json_atomic};

/// The colours the palette is made of.
pub const NAMES: [&str; 8] =
    ["background", "primary", "secondary", "tertiary", "on_surface", "on_surface_variant", "outline", "outline_variant"];

pub type Material = HashMap<String, Rgb>;

#[derive(Clone, Debug, PartialEq)]
pub enum Wallpaper {
    Image(PathBuf),
    /// a solid-colour "wallpaper" (DMS allows these)
    Color(Rgb),
}

const MAX_IMAGE_BYTES: u64 = 256 << 20;
const MAX_OUTPUT: usize = 4 << 20;
const MAX_PATH: usize = 4096;
/// matugen on a big image takes well under a second; this is only a guard
pub const RUN_TIMEOUT: Duration = Duration::from_secs(20);
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// how often a new wallpaper is looked for
const RECHECK: Duration = Duration::from_secs(4);

/// Runs a program with no stdin and stderr, keeping at most `cap` bytes of
/// its output; killed after `timeout`. Only a clean exit counts.
pub fn run_capped(cmd: &mut Command, timeout: Duration, cap: usize) -> Option<Vec<u8>> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let r = (&mut out).take(cap as u64 + 1).read_to_end(&mut buf);
        let _ = tx.send(r.map(|_| buf));
    });
    let got = rx.recv_timeout(timeout);
    let done_by = Instant::now() + Duration::from_secs(1);
    let ok = match &got {
        Ok(Ok(b)) if b.len() <= cap => loop {
            match child.try_wait() {
                Ok(Some(st)) => break st.success(),
                Ok(None) if Instant::now() < done_by => std::thread::sleep(Duration::from_millis(5)),
                _ => break false,
            }
        },
        _ => false,
    };
    if !ok {
        let _ = child.kill();
    }
    let _ = child.wait();
    match got {
        Ok(Ok(b)) if ok => Some(b),
        _ => None,
    }
}

/// An executable called `name` on PATH.
pub fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(name))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Turns what a source said ("/path", "~/x.png", "file:///a%20b.jpg",
/// "#1a2b3c") into a wallpaper we can use, or nothing.
pub fn parse_wallpaper(raw: &str) -> Option<Wallpaper> {
    let s = raw.trim().trim_matches('\'').trim_matches('"').trim();
    if s.is_empty() || s.len() > MAX_PATH || s.contains(['\n', '\r', '\0']) {
        return None;
    }
    if s.starts_with('#') {
        return hex_rgb(s).map(Wallpaper::Color);
    }
    let s = match s.strip_prefix("file://") {
        Some(rest) => percent_decode(rest)?,
        None => s.to_string(),
    };
    let p = match s.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(&s),
    };
    if !p.is_absolute() {
        return None;
    }
    let m = std::fs::metadata(&p).ok()?;
    (m.is_file() && m.len() > 0 && m.len() <= MAX_IMAGE_BYTES).then_some(Wallpaper::Image(p))
}

fn state_dir() -> PathBuf {
    match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => home().join(".local/state"),
    }
}

/// DankMaterialShell's session file (wallpaper and light/dark mode).
pub fn dms_session() -> PathBuf {
    state_dir().join("DankMaterialShell/session.json")
}

/// Light or dark, as DMS has it (dark when unknown).
pub fn mode_from_session(session: &Path) -> &'static str {
    match read_json(session).and_then(|v| v.get("isLightMode").and_then(Value::as_bool)) {
        Some(true) => "light",
        _ => "dark",
    }
}

fn first_line_after(out: &[u8], marker: &str) -> Option<String> {
    let text = String::from_utf8_lossy(out);
    text.lines().find_map(|l| l.split_once(marker).map(|(_, rest)| rest.trim().to_string()))
}

fn query(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let bin = which(program)?;
    run_capped(Command::new(bin).args(args), QUERY_TIMEOUT, 64 << 10)
}

/// Where the wallpaper is: the "wallpaper" setting, DankMaterialShell,
/// swww/awww, hyprpaper, pywal, then GNOME. The first usable answer wins.
pub fn find_wallpaper(setting: Option<&str>, session: &Path) -> Result<Wallpaper, String> {
    if let Some(s) = setting {
        return parse_wallpaper(s).ok_or_else(|| "the \"wallpaper\" setting isn't a readable image".into());
    }
    let dms = || read_json(session)?.get("wallpaperPath")?.as_str().map(str::to_string);
    let swww = |p: &str| query(p, &["query"]).and_then(|o| first_line_after(&o, "image: "));
    let hyprpaper = || {
        std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
        query("hyprctl", &["hyprpaper", "listactive"]).and_then(|o| first_line_after(&o, " = "))
    };
    let wal = || std::fs::read_to_string(home().join(".cache/wal/wal")).ok().filter(|s| s.len() <= MAX_PATH);
    let gnome = || {
        let de = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        if !de.to_ascii_uppercase().contains("GNOME") {
            return None;
        }
        ["picture-uri-dark", "picture-uri"].iter().find_map(|k| {
            query("gsettings", &["get", "org.gnome.desktop.background", k]).and_then(|o| String::from_utf8(o).ok())
        })
    };
    let finders: [&dyn Fn() -> Option<String>; 6] =
        [&dms, &|| swww("swww"), &|| swww("awww"), &hyprpaper, &wal, &gnome];
    finders
        .iter()
        .find_map(|f| f().and_then(|raw| parse_wallpaper(&raw)))
        .ok_or_else(|| "couldn't find your wallpaper (set \"wallpaper\" in settings.json)".into())
}

fn hex_of(v: &Value) -> Option<Rgb> {
    v.as_str().or_else(|| v.get("color")?.as_str()).and_then(hex_rgb)
}

/// Reads matugen's JSON: `colors.<name>.<mode>.color` (matugen 3/4) or
/// `colors.<mode>.<name>` (matugen 2). Needs at least the main colours.
pub fn parse_output(v: &Value, mode: &str) -> Option<Material> {
    let colors = v.get("colors")?.as_object()?;
    let mut out = Material::new();
    for n in NAMES {
        let c = colors.get(n).and_then(|c| c.get(mode)).and_then(hex_of).or_else(|| colors.get(mode)?.get(n).and_then(hex_of));
        if let Some(c) = c {
            out.insert(n.to_string(), c);
        }
    }
    ["background", "on_surface", "primary"].iter().all(|n| out.contains_key(*n)).then_some(out)
}

/// A config with no templates, so matugen only prints colours.
fn empty_config() -> Option<PathBuf> {
    const BODY: &[u8] = b"[config]\n\n[templates]\n";
    let p = cache_dir().join("matugen-empty.toml");
    if std::fs::read(&p).ok().as_deref() != Some(BODY) && !write_atomic(&p, BODY) {
        return None;
    }
    Some(p)
}

/// Runs matugen (dry run, our empty config) for one wallpaper.
pub fn generate(bin: &Path, wp: &Wallpaper, mode: &str, config: &Path) -> Result<Material, String> {
    let run = |index: bool| {
        let mut c = Command::new(bin);
        match wp {
            Wallpaper::Image(p) => c.arg("image").arg(p),
            Wallpaper::Color(rgb) => {
                c.args(["color", "hex", &format!("#{:02x}{:02x}{:02x}", rgb.0 as u8, rgb.1 as u8, rgb.2 as u8)])
            }
        };
        c.arg("--dry-run").arg("-c").arg(config).args(["-j", "hex", "-m", mode]);
        if index {
            // without it matugen asks which colour to use and fails
            c.args(["--source-color-index", "0"]);
        }
        run_capped(&mut c, RUN_TIMEOUT, MAX_OUTPUT)
            .and_then(|o| serde_json::from_slice::<Value>(&o).ok())
            .and_then(|v| parse_output(&v, mode))
    };
    let image = matches!(wp, Wallpaper::Image(_));
    // older matugen doesn't know --source-color-index: try without it too
    run(image).or_else(|| image.then(|| run(false)).flatten()).ok_or_else(|| "matugen couldn't read your wallpaper".into())
}

/// What makes a wallpaper "the same" for caching: path, size and mtime.
fn stamp(wp: &Wallpaper) -> String {
    match wp {
        Wallpaper::Color(c) => format!("color {c:?}"),
        Wallpaper::Image(p) => {
            let m = std::fs::metadata(p).ok();
            let t = m.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
            format!("{}\n{}\n{}", p.display(), m.map_or(0, |m| m.len()), t.as_nanos())
        }
    }
}

fn cache_file(stamp: &str, mode: &str) -> PathBuf {
    let key = sha1_smol::Sha1::from(format!("{stamp}\n{mode}").as_bytes()).digest().to_string();
    cache_dir().join(format!("matugen-{}.json", &key[..20]))
}

fn load_cached(p: &Path) -> Option<Material> {
    let v = read_json(p)?;
    let m = v.get("colors")?.as_object()?;
    let out: Material = NAMES.iter().filter_map(|n| Some((n.to_string(), m.get(*n).and_then(hex_of)?))).collect();
    ["background", "on_surface", "primary"].iter().all(|n| out.contains_key(*n)).then_some(out)
}

fn save_cached(p: &Path, m: &Material) {
    let hex = |c: &Rgb| format!("#{:02x}{:02x}{:02x}", c.0 as u8, c.1 as u8, c.2 as u8);
    let colors: Map<String, Value> = m.iter().map(|(k, v)| (k.clone(), json!(hex(v)))).collect();
    write_json_atomic(p, &json!({ "colors": colors }));
}

pub enum Msg {
    Colors(Material),
    Failed(String),
}

/// Follows the wallpaper on a background thread and sends fresh colours
/// whenever it changes. Stops when dropped.
pub struct Watch {
    pub rx: Receiver<Msg>,
    stop: Arc<AtomicBool>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Watch {
    pub fn start(setting: Option<String>) -> Watch {
        let (tx, rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let _ = std::thread::Builder::new().name("matugen".into()).spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(bin) = which("matugen") else {
                    let _ = tx.send(Msg::Failed("wallpaper colours need matugen installed".into()));
                    return;
                };
                let session = dms_session();
                let mut last: Option<String> = None;
                let mut first = true;
                while !st.load(Ordering::SeqCst) {
                    let mode = mode_from_session(&session);
                    match find_wallpaper(setting.as_deref(), &session) {
                        Err(e) if first => {
                            let _ = tx.send(Msg::Failed(e));
                            return;
                        }
                        Err(_) => {} // a wallpaper mid-change: keep the colours we have
                        Ok(wp) => {
                            let key = format!("{}\n{mode}", stamp(&wp));
                            if last.as_ref() != Some(&key) {
                                last = Some(key);
                                let cf = cache_file(&stamp(&wp), mode);
                                let got = match load_cached(&cf) {
                                    Some(m) => Ok(m),
                                    None => empty_config()
                                        .ok_or_else(|| "couldn't write matugen's config".to_string())
                                        .and_then(|c| generate(&bin, &wp, mode, &c))
                                        .inspect(|m| save_cached(&cf, m)),
                                };
                                let msg = match got {
                                    Ok(m) => Msg::Colors(m),
                                    Err(e) => Msg::Failed(e),
                                };
                                let failed = matches!(msg, Msg::Failed(_));
                                if tx.send(msg).is_err() || (failed && first) {
                                    return;
                                }
                            }
                        }
                    }
                    first = false;
                    let until = Instant::now() + RECHECK;
                    while Instant::now() < until && !st.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }));
        });
        Watch { rx, stop }
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Real matugen on the real wallpaper. LYRICS_LIVE_MATUGEN=1 to run.
    #[test]
    fn real_wallpaper() {
        if std::env::var_os("LYRICS_LIVE_MATUGEN").is_none() {
            return;
        }
        let t0 = Instant::now();
        let w = Watch::start(None);
        match w.rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Msg::Colors(m)) => {
                let mut names: Vec<_> = m.iter().map(|(k, v)| format!("{k}=#{:02x}{:02x}{:02x}", v.0 as u8, v.1 as u8, v.2 as u8)).collect();
                names.sort();
                eprintln!("{:?} in {:.2} s\n{}", find_wallpaper(None, &dms_session()), t0.elapsed().as_secs_f64(), names.join(" "));
            }
            Ok(Msg::Failed(e)) => panic!("failed: {e}"),
            Err(_) => panic!("no answer"),
        }
    }
}
