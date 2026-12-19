//! The terminal: cbreak input, the alternate screen, full writes, size, and
//! restoring everything on exit, on signals and on panics.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub static QUIT: AtomicBool = AtomicBool::new(false);
pub static RESIZED: AtomicBool = AtomicBool::new(false);
static SAVED: Mutex<Option<libc::termios>> = Mutex::new(None);

const ENTER: &str = "\x1b[?1049h\x1b[?25l\x1b[?7l\x1b]0;lyrics\x07\x1b[2J";
const LEAVE: &str = "\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l";

extern "C" fn on_quit(_: libc::c_int) {
    QUIT.store(true, Ordering::SeqCst);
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
        let mut buf = [0u8; 64];
        let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n == 0 {
            QUIT.store(true, Ordering::SeqCst);
            return vec![];
        }
        if n < 0 {
            return vec![];
        }
        let data: Vec<char> = String::from_utf8_lossy(&buf[..n as usize]).chars().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < data.len() {
            if data[i] == '\x1b' && data.get(i + 1) == Some(&'[') && i + 2 < data.len() {
                out.push(format!("\x1b[{}", data[i + 2]));
                i += 3;
            } else {
                out.push(data[i].to_string());
                i += 1;
            }
        }
        out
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
