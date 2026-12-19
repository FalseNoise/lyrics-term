//! Colours: the DankMaterialShell / matugen palette, a pywal palette (both
//! followed live), the terminal's own colours, or a built-in dark palette.

use std::path::PathBuf;
use std::time::SystemTime;

use serde_json::Value;

use crate::sources::{home, read_json};

pub type Rgb = (f64, f64, f64);

pub fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t)
}

/// "#rrggbb" (the # optional) as a colour; anything else is None.
pub fn hex_rgb(h: &str) -> Option<Rgb> {
    let h = h.trim();
    let h = h.strip_prefix('#').unwrap_or(h);
    if h.len() != 6 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let p = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).unwrap() as f64;
    Some((p(0), p(2), p(4)))
}

const FALLBACK: [(&str, &str); 8] = [
    ("background", "#11131a"),
    ("primary", "#a6c8ff"),
    ("tertiary", "#e3bada"),
    ("secondary", "#bec6dc"),
    ("on_surface", "#e2e2e9"),
    ("on_surface_variant", "#c4c6d0"),
    ("outline", "#8e9099"),
    ("outline_variant", "#44474e"),
];

pub fn palette_file() -> PathBuf {
    home().join(".cache/DankMaterialShell/dms-colors.json")
}

pub fn wal_file() -> PathBuf {
    home().join(".cache/wal/colors.json")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Dms,
    Wal,
    Fixed,
}

/// The terminal's answers to colour queries (see term::query_colors).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TermColors {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub blue: Option<Rgb>,
    pub magenta: Option<Rgb>,
    pub cyan: Option<Rgb>,
}

#[derive(Clone, Debug)]
pub struct Palette {
    pub file: PathBuf,
    kind: Kind,
    mtime: Option<SystemTime>,
    pub bg: Rgb,
    pub primary: Rgb,
    pub tertiary: Rgb,
    #[allow(dead_code)] // kept for themes that want it
    pub secondary: Rgb,
    pub text: Rgb,
    pub subtext: Rgb,
    #[allow(dead_code)]
    pub outline: Rgb,
    pub faint: Rgb,
    pub white: Rgb,
}

fn fallback(name: &str) -> Rgb {
    let v = FALLBACK.iter().find(|(k, _)| *k == name).map(|(_, v)| *v).unwrap();
    hex_rgb(v).unwrap()
}

/// A full palette from a few base colours (pywal, terminal): accents as
/// given, the greys mixed between text and background.
fn from_base(file: PathBuf, kind: Kind, mtime: Option<SystemTime>, bg: Rgb, fg: Rgb, blue: Rgb, magenta: Rgb, cyan: Rgb) -> Palette {
    // too little contrast (unset or broken values): the built-in look instead
    let lum = |c: Rgb| 0.2126 * c.0 + 0.7152 * c.1 + 0.0722 * c.2;
    let (bg, fg) = if (lum(fg) - lum(bg)).abs() < 60.0 { (fallback("background"), fallback("on_surface")) } else { (bg, fg) };
    Palette {
        file,
        kind,
        mtime,
        bg,
        primary: blue,
        tertiary: magenta,
        secondary: cyan,
        text: fg,
        subtext: mix(fg, bg, 0.22),
        outline: mix(fg, bg, 0.45),
        faint: mix(fg, bg, 0.68),
        white: mix(fg, (255.0, 255.0, 255.0), 0.6),
    }
}

impl Palette {
    pub fn builtin() -> Palette {
        let mut p = Palette::load(PathBuf::new());
        p.kind = Kind::Fixed;
        p
    }

    pub fn load(file: PathBuf) -> Palette {
        let mtime = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
        let data = if mtime.is_some() { read_json(&file) } else { None };
        let theme: Option<serde_json::Map<String, Value>> = data.as_ref().and_then(|d| {
            let colors = d.get("colors")?.as_object()?;
            let mode = d.get("mode").and_then(|m| m.as_str()).unwrap_or("dark");
            colors.get(mode)?.as_object().cloned()
        });
        // a broken or missing value falls back on its own
        let col = |name: &str| -> Rgb {
            theme.as_ref().and_then(|t| t.get(name)).and_then(|v| v.as_str()).and_then(hex_rgb).unwrap_or_else(|| fallback(name))
        };
        let text = col("on_surface");
        Palette {
            file,
            kind: Kind::Dms,
            mtime,
            bg: col("background"),
            primary: col("primary"),
            tertiary: col("tertiary"),
            secondary: col("secondary"),
            text,
            subtext: col("on_surface_variant"),
            outline: col("outline"),
            faint: col("outline_variant"),
            white: mix(text, (255.0, 255.0, 255.0), 0.6),
        }
    }

    /// pywal's colors.json: special.background/foreground, colors.color0-15.
    pub fn load_wal(file: PathBuf) -> Palette {
        let mtime = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
        let data = if mtime.is_some() { read_json(&file) } else { None };
        let get = |sect: &str, k: &str| -> Option<Rgb> { data.as_ref()?.get(sect)?.get(k)?.as_str().and_then(hex_rgb) };
        from_base(
            file.clone(),
            Kind::Wal,
            mtime,
            get("special", "background").unwrap_or_else(|| fallback("background")),
            get("special", "foreground").unwrap_or_else(|| fallback("on_surface")),
            get("colors", "color4").unwrap_or_else(|| fallback("primary")),
            get("colors", "color5").unwrap_or_else(|| fallback("tertiary")),
            get("colors", "color6").unwrap_or_else(|| fallback("secondary")),
        )
    }

    /// Material colours by name (matugen); missing ones fall back.
    pub fn from_material(get: &dyn Fn(&str) -> Option<Rgb>) -> Palette {
        let col = |name: &str| get(name).unwrap_or_else(|| fallback(name));
        let text = col("on_surface");
        Palette {
            file: PathBuf::new(),
            kind: Kind::Fixed,
            mtime: None,
            bg: col("background"),
            primary: col("primary"),
            tertiary: col("tertiary"),
            secondary: col("secondary"),
            text,
            subtext: col("on_surface_variant"),
            outline: col("outline"),
            faint: col("outline_variant"),
            white: mix(text, (255.0, 255.0, 255.0), 0.6),
        }
    }

    pub fn from_terminal(t: TermColors) -> Palette {
        from_base(
            PathBuf::new(),
            Kind::Fixed,
            None,
            t.bg.unwrap_or_else(|| fallback("background")),
            t.fg.unwrap_or_else(|| fallback("on_surface")),
            t.blue.unwrap_or_else(|| fallback("primary")),
            t.magenta.unwrap_or_else(|| fallback("tertiary")),
            t.cyan.unwrap_or_else(|| fallback("secondary")),
        )
    }

    /// Follows the palette file: a new wallpaper re-colours at once.
    pub fn refresh(&mut self) {
        if self.kind == Kind::Fixed {
            return;
        }
        let m = std::fs::metadata(&self.file).and_then(|m| m.modified()).ok();
        if m.is_some() && m != self.mtime {
            *self = match self.kind {
                Kind::Wal => Palette::load_wal(self.file.clone()),
                _ => Palette::load(self.file.clone()),
            };
        }
    }
}
