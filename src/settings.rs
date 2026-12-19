//! Settings remembered between runs, in
//! $XDG_CONFIG_HOME/lyrics-term/settings.json (else ~/.config/...).
//! Every field is checked on load; anything missing, broken or of the wrong
//! type falls back to its default, so a hand-edited file can't break startup.

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::sources::{home, read_json, write_json_atomic};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colors {
    /// DankMaterialShell palette, else pywal, else the terminal's colours
    Auto,
    Dms,
    Wal,
    Terminal,
    Builtin,
}

impl Colors {
    fn parse(s: &str) -> Option<Colors> {
        Some(match s {
            "auto" => Colors::Auto,
            "dms" => Colors::Dms,
            "wal" | "pywal" => Colors::Wal,
            "terminal" => Colors::Terminal,
            "builtin" => Colors::Builtin,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Colors::Auto => "auto",
            Colors::Dms => "dms",
            Colors::Wal => "wal",
            Colors::Terminal => "terminal",
            Colors::Builtin => "builtin",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// big octant line; None = decide from the terminal
    pub big: Option<bool>,
    pub visualizer: bool,
    pub header: bool,
    /// look for a new release once a day (only asks GitHub for the version)
    pub update_check: bool,
    /// ask lyrics.ovh (plain lyrics) when lrclib has nothing
    pub extra_sources: bool,
    /// ask Genius (plain lyrics) when lrclib has nothing
    pub genius: bool,
    pub colors: Colors,
    pub path: PathBuf,
}

pub fn config_dir() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d).join("lyrics-term"),
        None => home().join(".config").join("lyrics-term"),
    }
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            big: None,
            visualizer: true,
            header: true,
            update_check: true,
            extra_sources: true,
            genius: true,
            colors: Colors::Auto,
            path: config_dir().join("settings.json"),
        }
    }
}

impl Settings {
    pub fn load() -> Settings {
        Settings::load_from(config_dir().join("settings.json"))
    }

    pub fn load_from(path: PathBuf) -> Settings {
        let mut s = Settings { path, ..Settings::default() };
        let Some(Value::Object(m)) = read_json(&s.path) else { return s };
        let flag = |k: &str| m.get(k).and_then(Value::as_bool);
        if let Some(v) = m.get("big") {
            s.big = v.as_bool(); // null or junk = auto
        }
        if let Some(v) = flag("visualizer") {
            s.visualizer = v;
        }
        if let Some(v) = flag("header") {
            s.header = v;
        }
        if let Some(v) = flag("update_check") {
            s.update_check = v;
        }
        if let Some(v) = flag("extra_sources") {
            s.extra_sources = v;
        }
        if let Some(v) = flag("genius") {
            s.genius = v;
        }
        if let Some(c) = m.get("colors").and_then(Value::as_str).and_then(Colors::parse) {
            s.colors = c;
        }
        s
    }

    pub fn save(&self) {
        write_json_atomic(
            &self.path,
            &json!({
                "big": self.big,
                "visualizer": self.visualizer,
                "header": self.header,
                "update_check": self.update_check,
                "extra_sources": self.extra_sources,
                "genius": self.genius,
                "colors": self.colors.name(),
            }),
        );
    }
}

impl Settings {
    pub fn sources(&self) -> crate::sources::Sources {
        crate::sources::Sources { ovh: self.extra_sources, genius: self.genius }
    }
}

/// Terminals known to draw Unicode 16 octants well. Elsewhere the big line
/// starts off (p turns it on), since unsupported ones show boxes.
pub fn terminal_draws_octants() -> bool {
    let term = std::env::var("TERM").unwrap_or_default();
    let prog = std::env::var("TERM_PROGRAM").unwrap_or_default();
    term.starts_with("foot")
        || term == "xterm-kitty"
        || term == "xterm-ghostty"
        || matches!(prog.as_str(), "ghostty" | "WezTerm")
        || std::env::var_os("KITTY_WINDOW_ID").is_some()
}
