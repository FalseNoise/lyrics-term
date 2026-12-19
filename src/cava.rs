//! Runs cava in the background and reads its bar levels.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

pub const CAVA_ROWS: usize = 4; // height of the visualizer strip
pub const CAVA_BARS: usize = 64; // bars cava computes; spread across the strip

const CONFIG: &str = "[general]
bars = {bars}
framerate = {fps}
autosens = 1
sleep_timer = 0
[input]
method = pulse
source = auto
[output]
method = raw
raw_target = /dev/stdout
data_format = ascii
ascii_max_range = 1000
bar_delimiter = 59
frame_delimiter = 10
channels = mono
[smoothing]
noise_reduction = 70
";

pub struct Cava {
    pub levels: Arc<Mutex<Vec<f64>>>,
    proc: Option<Child>,
}

fn which(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
        .unwrap_or(false)
}

impl Cava {
    pub fn new() -> Cava {
        Cava { levels: Arc::new(Mutex::new(vec![0.0; CAVA_BARS])), proc: None }
    }

    pub fn start(&mut self, cache: &std::path::Path, fps: u32) -> bool {
        if CAVA_ROWS == 0 || !which("cava") {
            return false;
        }
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(cache);
        let cfg = cache.join("cava.ini");
        let text = CONFIG.replace("{bars}", &CAVA_BARS.to_string()).replace("{fps}", &fps.to_string());
        if std::fs::write(&cfg, text).is_err() {
            return false;
        }
        let Ok(mut child) = Command::new("cava")
            .arg("-p")
            .arg(&cfg)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let out = child.stdout.take().unwrap();
        let levels = self.levels.clone();
        std::thread::Builder::new()
            .name("cava".into())
            .spawn(move || {
                // lines are short; a runaway line is cut, not buffered forever
                let mut r = BufReader::new(out);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match (&mut r).take(4096).read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {}
                    }
                    let vals: Result<Vec<f64>, _> = line
                        .split(|&b| b == b';')
                        .map(|x| std::str::from_utf8(x).unwrap_or("").trim())
                        .filter(|x| !x.is_empty())
                        .map(|x| x.parse::<i64>().map(|v| v.clamp(0, 1000) as f64 / 1000.0))
                        .collect();
                    if let Ok(v) = vals {
                        if v.len() == CAVA_BARS {
                            if let Ok(mut l) = levels.lock() {
                                *l = v;
                            }
                        }
                    }
                }
            })
            .ok();
        self.proc = Some(child);
        true
    }

    pub fn running(&mut self) -> bool {
        matches!(self.proc.as_mut().map(|p| p.try_wait()), Some(Ok(None)))
    }

    pub fn stop(&mut self) {
        if let Some(mut p) = self.proc.take() {
            if let Ok(None) = p.try_wait() {
                unsafe {
                    libc::kill(p.id() as i32, libc::SIGTERM);
                }
                for _ in 0..20 {
                    if let Ok(Some(_)) = p.try_wait() {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                let _ = p.kill();
                let _ = p.wait();
            }
        }
    }
}

impl Drop for Cava {
    fn drop(&mut self) {
        self.stop();
    }
}
