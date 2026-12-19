//! The terminal: cbreak input, the alternate screen, full writes, size, and
//! restoring everything on exit, on signals and on panics.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub static QUIT: AtomicBool = AtomicBool::new(false);
pub static RESIZED: AtomicBool = AtomicBool::new(false);
/// Ctrl+Z was pressed: the main loop hands the terminal back, then stops.
pub static SUSPEND: AtomicBool = AtomicBool::new(false);
static SAVED: Mutex<Option<libc::termios>> = Mutex::new(None);

const ENTER: &str = "\x1b[?1049h\x1b[?25l\x1b[?7l\x1b]0;lyrics\x07\x1b[2J";
const LEAVE: &str = "\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l";

extern "C" fn on_quit(_: libc::c_int) {
    QUIT.store(true, Ordering::SeqCst);
}

extern "C" fn on_tstp(_: libc::c_int) {
    SUSPEND.store(true, Ordering::SeqCst);
}

extern "C" fn on_winch(_: libc::c_int) {
    RESIZED.store(true, Ordering::SeqCst);
}

pub fn is_tty() -> bool {
    unsafe { libc::isatty(0) == 1 && libc::isatty(1) == 1 }
}

/// Puts the terminal back the way it was. Safe to call more than once.
pub fn restore() {
    let saved = SAVED.lock().ok().and_then(|mut s| s.take());
    if let Some(t) = saved {
        let _ = write_all(LEAVE.as_bytes());
        unsafe {
            libc::tcsetattr(0, libc::TCSADRAIN, &t);
        }
    }
}

pub struct Terminal;

impl Terminal {
    pub fn enter() -> std::io::Result<Terminal> {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            *SAVED.lock().unwrap() = Some(t);
            let mut raw = t;
            // cbreak: keys arrive one by one, no echo; Ctrl+C still signals
            raw.c_lflag &= !(libc::ICANON | libc::ECHO);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(0, libc::TCSAFLUSH, &raw);
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                libc::signal(sig, on_quit as *const () as libc::sighandler_t);
            }
            libc::signal(libc::SIGWINCH, on_winch as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTSTP, on_tstp as *const () as libc::sighandler_t);
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // only the main thread owns the screen; worker panics are caught
            if std::thread::current().name() == Some("main") {
                restore();
                prev(info);
            }
        }));
        write_all(ENTER.as_bytes()).map_err(|_| std::io::Error::other("terminal closed"))?;
        Ok(Terminal)
    }

    /// Ctrl+Z: put the terminal back the way the shell expects it, really
    /// stop, and on `fg` take it over again (the caller redraws everything).
    pub fn suspend(&self) {
        let saved = *SAVED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(orig) = saved else { return };
        let _ = write_all(LEAVE.as_bytes());
        unsafe {
            let mut cur: libc::termios = std::mem::zeroed();
            let have_cur = libc::tcgetattr(0, &mut cur) == 0;
            libc::tcsetattr(0, libc::TCSADRAIN, &orig);
            libc::signal(libc::SIGTSTP, libc::SIG_DFL);
            libc::raise(libc::SIGTSTP); // stops here until fg
            libc::signal(libc::SIGTSTP, on_tstp as *const () as libc::sighandler_t);
            if have_cur {
                libc::tcsetattr(0, libc::TCSAFLUSH, &cur);
            }
        }
        let _ = write_all(ENTER.as_bytes());
        RESIZED.store(true, Ordering::SeqCst); // the size may have changed meanwhile
    }

    pub fn size() -> (usize, usize) {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            (ws.ws_col as usize, ws.ws_row as usize)
        } else {
            (80, 24)
        }
    }

    /// Pixel size of one cell, so big text keeps its proportions.
    pub fn cell_px() -> (f64, f64) {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0
            && ws.ws_xpixel > 0
            && ws.ws_ypixel > 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            (ws.ws_xpixel as f64 / ws.ws_col as f64, ws.ws_ypixel as f64 / ws.ws_row as f64)
        } else {
            (10.0, 22.0)
        }
    }

    /// Keys typed within `timeout` seconds: plain characters, or "\x1b[X"
    /// for arrow keys.
    pub fn keys(&self, timeout: f64) -> Vec<String> {
        let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        let ms = (timeout * 1000.0).round() as libc::c_int;
        let r = unsafe { libc::poll(&mut pfd, 1, ms) };
        if r <= 0 {
            return vec![];
        }
        if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 && pfd.revents & libc::POLLIN == 0 {
            QUIT.store(true, Ordering::SeqCst); // the terminal went away
            return vec![];
        }
        let mut buf = [0u8; 256];
        let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n == 0 {
            QUIT.store(true, Ordering::SeqCst);
            return vec![];
        }
        if n < 0 {
            return vec![];
        }
        let mut data = buf[..n as usize].to_vec();
        // an arrow key's bytes can arrive in two reads; a lone ESC at the end
        // waits a moment for the rest instead of counting as Esc (= quit)
        if data.last() == Some(&0x1b) || data.ends_with(b"\x1b[") || data.ends_with(b"\x1bO") {
            let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
            if unsafe { libc::poll(&mut pfd, 1, 30) } > 0 {
                let mut more = [0u8; 64];
                let m = unsafe { libc::read(0, more.as_mut_ptr() as *mut libc::c_void, more.len()) };
                if m > 0 {
                    data.extend_from_slice(&more[..m as usize]);
                }
            }
        }
        parse_keys(&String::from_utf8_lossy(&data))
    }

    pub fn write(&self, s: &str) {
        if write_all(s.as_bytes()).is_err() {
            QUIT.store(true, Ordering::SeqCst); // EIO / EPIPE: the terminal is gone
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        restore();
    }
}

/// Writes every byte: write() may take only part of a big frame, and a
/// cut-off escape sequence would garble the screen.
pub fn write_all(mut data: &[u8]) -> Result<(), ()> {
    write_all_fd(1, &mut data)
}

pub fn write_all_fd(fd: libc::c_int, data: &mut &[u8]) -> Result<(), ()> {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if e == libc::EINTR {
                continue;
            }
            if e == libc::EAGAIN {
                let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                unsafe { libc::poll(&mut pfd, 1, 100) };
                continue;
            }
            return Err(());
        }
        *data = &data[n as usize..];
    }
    Ok(())
}

/// Splits terminal input into keys. Arrows (plain, with modifiers like
/// Ctrl+Right = ESC[1;5C, or the ESC O form) become "\x1b[A".."\x1b[D";
/// any other escape sequence (F-keys, Home, mouse, focus reports, pastes'
/// markers) is dropped whole, so its bytes can never act as letter keys.
pub fn parse_keys(s: &str) -> Vec<String> {
    let c: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] != '\x1b' {
            out.push(c[i].to_string());
            i += 1;
            continue;
        }
        match c.get(i + 1) {
            Some('[') => {
                // CSI: parameters/intermediates 0x20-0x3f, then a final 0x40-0x7e
                let mut j = i + 2;
                while j < c.len() && ('\x20'..='\x3f').contains(&c[j]) {
                    j += 1;
                }
                match c.get(j) {
                    Some(&f) if ('\x40'..='\x7e').contains(&f) => {
                        if matches!(f, 'A' | 'B' | 'C' | 'D') {
                            out.push(format!("\x1b[{f}"));
                        }
                        i = j + 1;
                    }
                    _ => i = c.len(), // cut off: drop the rest of this read
                }
            }
            Some('O') => {
                if let Some(&f) = c.get(i + 2) {
                    if matches!(f, 'A' | 'B' | 'C' | 'D') {
                        out.push(format!("\x1b[{f}"));
                    }
                }
                i += 3;
            }
            Some('\x1b') | None => {
                out.push("\x1b".to_string()); // Esc on its own
                i += 1;
            }
            Some(_) => i += 2, // Alt+key: ignored, not taken as the key
        }
    }
    out
}

/// Asks the terminal for its colours (OSC 10/11 and palette entries 4-6).
/// Call right after `Terminal::enter`. A device-attributes query goes last:
/// every terminal answers that, so we stop as soon as it arrives instead of
/// waiting out the timeout on terminals that ignore colour queries.
pub fn query_colors() -> crate::palette::TermColors {
    const Q: &str = "\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]4;4;?\x1b\\\x1b]4;5;?\x1b\\\x1b]4;6;?\x1b\\\x1b[c";
    if write_all(Q.as_bytes()).is_err() {
        return Default::default();
    }
    let mut got = Vec::new();
    let t0 = std::time::Instant::now();
    while got.len() < 4096 {
        let left = 400i64 - t0.elapsed().as_millis() as i64;
        if left <= 0 {
            break;
        }
        let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut pfd, 1, left as libc::c_int) } <= 0 {
            break;
        }
        let mut buf = [0u8; 512];
        let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
        got.extend_from_slice(&buf[..n as usize]);
        if da1_done(&got) {
            break;
        }
    }
    parse_color_replies(&String::from_utf8_lossy(&got))
}

fn da1_done(b: &[u8]) -> bool {
    // ESC [ ? digits/semicolons c
    let s = String::from_utf8_lossy(b);
    s.match_indices("\x1b[?").any(|(i, _)| {
        let rest = &s[i + 3..];
        let end = rest.find(|c: char| !(c.is_ascii_digit() || c == ';')).unwrap_or(rest.len());
        rest[end..].starts_with('c')
    })
}

/// "rgb:R/G/B" with 1-4 hex digits per channel, as terminals reply.
fn parse_rgb(v: &str) -> Option<crate::palette::Rgb> {
    let v = v.strip_prefix("rgb:")?;
    let parts: Vec<&str> = v.split('/').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut out = [0f64; 3];
    for (o, p) in out.iter_mut().zip(parts) {
        if p.is_empty() || p.len() > 4 || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let max = (16f64).powi(p.len() as i32) - 1.0;
        *o = (u32::from_str_radix(p, 16).ok()? as f64 / max * 255.0).round();
    }
    Some((out[0], out[1], out[2]))
}

pub fn parse_color_replies(s: &str) -> crate::palette::TermColors {
    let mut t = crate::palette::TermColors::default();
    for chunk in s.split("\x1b]").skip(1) {
        // a reply ends with BEL or ST (ESC \)
        let body = chunk.split(['\x07', '\x1b']).next().unwrap_or("");
        if body.len() > 64 {
            continue;
        }
        let mut f = body.splitn(3, ';');
        match (f.next(), f.next(), f.next()) {
            (Some("10"), Some(v), None) => t.fg = parse_rgb(v),
            (Some("11"), Some(v), None) => t.bg = parse_rgb(v),
            (Some("4"), Some(n), Some(v)) => {
                let c = parse_rgb(v);
                match n {
                    "4" => t.blue = c,
                    "5" => t.magenta = c,
                    "6" => t.cyan = c,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    t
}
