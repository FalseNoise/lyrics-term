//! Updates: a once-a-day "is there a newer release?" check, and
//! `lyrics --update`, which installs it.
//!
//! Releases carry SHA256SUMS and SHA256SUMS.sig, an Ed25519 signature made
//! offline with a key that never touches GitHub. The public half is built in
//! here, so a hijacked repo or release page still can't push an update: a
//! binary is only installed if the signature checks out against this key and
//! its SHA-256 matches the signed list.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::sources::{cache_dir, http_get, http_json, now_secs, read_json, write_json_atomic, HttpError};

const API_LATEST: &str = "https://api.github.com/repos/FalseNoise/lyrics-term/releases/latest";
const DOWNLOAD_PREFIX: &str = "https://github.com/FalseNoise/lyrics-term/releases/download/";
/// Ed25519 public key (raw 32 bytes) that release checksums are signed with.
pub const RELEASE_KEY: [u8; 32] = [
    0x80, 0x21, 0x3b, 0xc4, 0x8b, 0x0d, 0x80, 0xbf, 0x87, 0xd5, 0xa9, 0x31, 0x5b, 0xbc, 0x33, 0x13, 0x3c, 0xc2, 0xf7,
    0x32, 0xab, 0xbc, 0x3b, 0x8c, 0x01, 0x85, 0xfe, 0x15, 0x32, 0xcd, 0x84, 0x91,
];
const CHECK_EVERY_SECS: f64 = 24.0 * 3600.0;
const MAX_BINARY: usize = 40 * 1024 * 1024;

/// "v2.1.0" / "2.1.0" -> (2, 1, 0). Anything else (pre-releases, junk) is None.
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim();
    let s = s.strip_prefix('v').unwrap_or(s);
    if s.len() > 32 {
        return None;
    }
    let mut it = s.split('.');
    let mut n = || -> Option<u32> {
        let p = it.next()?;
        if p.is_empty() || p.len() > 6 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        p.parse().ok()
    };
    let v = (n()?, n()?, n()?);
    it.next().is_none().then_some(v)
}

pub fn current() -> (u32, u32, u32) {
    parse_version(env!("CARGO_PKG_VERSION")).unwrap_or((0, 0, 0))
}

fn update_cache() -> PathBuf {
    cache_dir().join("update.json")
}

/// The newer version, if the last check found one (no network).
pub fn known_newer() -> Option<String> {
    let v = read_json(&update_cache())?;
    let tag = v.get("latest")?.as_str()?;
    let ver = parse_version(tag)?;
    (ver > current()).then(|| format!("v{}.{}.{}", ver.0, ver.1, ver.2))
}

/// Asks GitHub for the latest version if the last check is over a day old.
/// Run on a background thread; only the version number is asked for.
pub fn check_now_if_due() {
    if std::env::var_os("LYRICS_NO_UPDATE_CHECK").is_some() {
        return;
    }
    let cached = read_json(&update_cache());
    let last = cached.as_ref().and_then(|v| v.get("checked_at")).and_then(Value::as_f64).unwrap_or(0.0);
    let now = now_secs();
    if (0.0..CHECK_EVERY_SECS).contains(&(now - last)) {
        return;
    }
    // remember the attempt even if it fails, so a dead network isn't retried every launch
    let mut latest = cached.as_ref().and_then(|v| v.get("latest")).cloned().unwrap_or(Value::Null);
    if let Ok(Some(v)) = http_json(API_LATEST, 1) {
        if let Some(tag) = v.get("tag_name").and_then(Value::as_str).filter(|t| parse_version(t).is_some()) {
            latest = json!(tag);
        }
    }
    write_json_atomic(&update_cache(), &json!({"checked_at": now, "latest": latest}));
}

/// The signed checksum list's entry for `name`, if the signature is good.
pub fn verified_sum(sums: &[u8], sig: &[u8], key: &[u8], name: &str) -> Result<[u8; 32], String> {
    use ring::signature::{UnparsedPublicKey, ED25519};
    if sig.len() != 64 {
        return Err("the release's signature is malformed".into());
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(sums, sig)
        .map_err(|_| "the release's signature doesn't match the lyrics-term key: NOT installing".to_string())?;
    let text = std::str::from_utf8(sums).map_err(|_| "checksum list isn't text".to_string())?;
    for line in text.lines().take(64) {
        let mut f = line.split_whitespace();
        let (Some(hex), Some(file), None) = (f.next(), f.next(), f.next()) else { continue };
        if file.trim_start_matches('*') != name || hex.len() != 64 {
            continue;
        }
        let mut out = [0u8; 32];
        for (i, o) in out.iter_mut().enumerate() {
            *o = u8::from_str_radix(hex.get(i * 2..i * 2 + 2).ok_or("bad checksum")?, 16).map_err(|_| "bad checksum".to_string())?;
        }
        return Ok(out);
    }
    Err(format!("the release has no checksum for {name}"))
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

fn get(url: &str, cap: usize) -> Result<Vec<u8>, String> {
    match http_get(url, 3, cap, "application/octet-stream") {
        Ok(Some(b)) => Ok(b),
        Ok(None) => Err(format!("not found: {url}")),
        Err(HttpError::TooBig) => Err("download too big, refused".into()),
        Err(e) => Err(format!("download failed ({})", e.name())),
    }
}

/// Puts `data` in place of `target` atomically: a temp file in the same
/// folder, checked to run, then renamed over the old one.
pub fn replace_binary(target: &Path, data: &[u8]) -> Result<(), String> {
    let dir = target.parent().ok_or("odd install path")?;
    let tmp = dir.join(format!(".lyrics-update-{}", std::process::id()));
    let res = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&tmp)
            .map_err(|e| format!("can't write to {} ({e})", dir.display()))?;
        f.write_all(data).and_then(|_| f.sync_all()).map_err(|e| format!("write failed ({e})"))?;
        drop(f);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        let out = std::process::Command::new(&tmp)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("the new version doesn't run here ({e})"))?;
        if !out.status.success() || !out.stdout.starts_with(b"lyrics-term ") {
            return Err("the new version doesn't run here".to_string());
        }
        std::fs::rename(&tmp, target).map_err(|e| format!("couldn't swap it in ({e})"))
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// `lyrics --update`. Returns a message for the user, Err on failure.
pub fn self_update(force: bool) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("can't find myself ({e})"))?;
    let exe = exe.canonicalize().unwrap_or(exe);
    if exe.starts_with("/usr") || exe.starts_with("/nix") || exe.starts_with("/opt") {
        return Err(format!("{} belongs to a package manager; update it there", exe.display()));
    }
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => return Err(format!("no ready-made build for {other}; run the installer to build from source")),
    };
    let rel = match http_json(API_LATEST, 3) {
        Ok(Some(v)) => v,
        Ok(None) => return Err("no release found".into()),
        Err(e) => return Err(format!("couldn't reach GitHub ({})", e.name())),
    };
    let tag = rel.get("tag_name").and_then(Value::as_str).unwrap_or("");
    let ver = parse_version(tag).ok_or("the latest release has an odd version")?;
    if ver <= current() && !force {
        return Ok(format!("already up to date (v{})", env!("CARGO_PKG_VERSION")));
    }
    let tag = format!("v{}.{}.{}", ver.0, ver.1, ver.2);
    // only ever this repo's own release downloads, built from the checked tag
    let url = |name: &str| format!("{DOWNLOAD_PREFIX}{tag}/{name}");
    let name = format!("lyrics-{arch}-linux");
    eprintln!("downloading {tag}…");
    let sums = get(&url("SHA256SUMS"), 64 * 1024)?;
    let sig = get(&url("SHA256SUMS.sig"), 1024)?;
    let want = verified_sum(&sums, &sig, &RELEASE_KEY, &name)?;
    let bin = get(&url(&name), MAX_BINARY)?;
    if sha256(&bin) != want {
        return Err("the download doesn't match its signed checksum: NOT installing".into());
    }
    replace_binary(&exe, &bin)?;
    Ok(format!("updated to {tag} ({})", exe.display()))
}

#[cfg(test)]
mod interop {
    /// LYRICS_SIG_DIR=dir (with SHA256SUMS + SHA256SUMS.sig made by openssl)
    #[test]
    fn openssl_signature_verifies() {
        let Some(d) = std::env::var_os("LYRICS_SIG_DIR") else { return };
        let d = std::path::PathBuf::from(d);
        let sums = std::fs::read(d.join("SHA256SUMS")).unwrap();
        let sig = std::fs::read(d.join("SHA256SUMS.sig")).unwrap();
        assert!(super::verified_sum(&sums, &sig, &super::RELEASE_KEY, "lyrics-x86_64-linux").is_ok());
        let bad = std::fs::read(d.join("TAMPERED")).unwrap();
        assert!(super::verified_sum(&bad, &sig, &super::RELEASE_KEY, "lyrics-x86_64-linux").is_err());
        println!("openssl signature accepted by lyrics, tampered list refused");
    }
}
