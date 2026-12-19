//! Colours: the DankMaterialShell / matugen palette when there is one (and
//! it's followed live), else a built-in dark palette.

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

#[derive(Clone, Debug)]
pub struct Palette {
    pub file: PathBuf,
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

impl Palette {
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
            let fallback = FALLBACK.iter().find(|(k, _)| *k == name).map(|(_, v)| *v).unwrap();
            theme
                .as_ref()
                .and_then(|t| t.get(name))
                .and_then(|v| v.as_str())
                .and_then(hex_rgb)
                .unwrap_or_else(|| hex_rgb(fallback).unwrap())
        };
        let text = col("on_surface");
        Palette {
            file,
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

    pub fn refresh(&mut self) {
        let m = std::fs::metadata(&self.file).and_then(|m| m.modified()).ok();
        if m.is_some() && m != self.mtime {
            *self = Palette::load(self.file.clone());
        }
    }
}
