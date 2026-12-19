//! lyrics — synced lyrics for whatever is playing, drawn in the terminal.

mod app;
mod big;
mod cava;
mod genius;
mod line;
mod lrc;
mod octants;
mod palette;
mod player;
mod selftest;
mod settings;
mod sources;
mod sync;
mod term;
mod text;
mod update;

const HELP: &str = "lyrics — synced lyrics for whatever is playing, drawn in the terminal.

Follows the active MPRIS player (Audacious, browsers, Spotify, ...). Lyrics
come from, in order: a sidecar .lrc next to the file, lyrics embedded in the
file's tags, then lrclib.net (cached in ~/.cache/lyrics-term). Word-timed
(\"enhanced\") LRC is sung word by word; plain LRC is swept at an estimated pace.
Colors follow the DankMaterialShell / matugen palette and update with it.

Keys:  q quit   space play/pause   ←/→ seek 5s   +/- (or ↑/↓) nudge sync 0.1s
       0 reset sync   r refetch lyrics   h hide/show header and progress bar
       p toggle big bouncy lyrics   c toggle the cava visualizer
       s sync mode: tap space as each line starts to time lyrics yourself
         (saved for you; u u shares them on lrclib.net)

Usage: lyrics [-p PLAYER]   (PLAYER as listed by `playerctl -l`, prefix ok)
       lyrics --line [--json] [-p PLAYER]
                           (just the current line on stdout, for status bars)
       lyrics --selftest   (offline checks, no player or network needed)
       lyrics --update     (install the newest release; signature-checked)
       lyrics --version

Settings: ~/.config/lyrics-term/settings.json (p, c and h are remembered).
Set LYRICS_NO_UPDATE_CHECK=1 or \"update_check\": false to stop the daily
look for a new version.";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut prefer = None;
    match args.first().map(String::as_str) {
        Some("-h") | Some("--help") => {
            println!("{HELP}");
            return;
        }
        Some("-V") | Some("--version") => {
            println!("lyrics-term {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        // dev aid: prints a big-text bitmap as ASCII, to compare renderers
        Some("--dump-big") => {
            let text: Vec<char> = args.get(1).map(|s| s.chars().collect()).unwrap_or_default();
            let px: i64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(13).clamp(1, 200);
            let aspect: f64 = args.get(3).and_then(|s| s.parse().ok()).filter(|a: &f64| a.is_finite()).unwrap_or(1.111).clamp(0.2, 5.0);
            let Some(mut big) = big::BigText::load() else { std::process::exit(1) };
            let bm = big.bitmap(&text[..text.len().min(200)], px, aspect);
            for y in 0..bm.mask.h {
                println!("{}", (0..bm.mask.w).map(|x| if bm.mask.get(y, x) { '#' } else { '.' }).collect::<String>());
            }
            return;
        }
        Some("--update") => match update::self_update(args.get(1).map(String::as_str) == Some("--force")) {
            Ok(msg) => {
                println!("{msg}");
                return;
            }
            Err(e) => {
                eprintln!("lyrics: {e}");
                std::process::exit(1);
            }
        },
        Some("--selftest") => std::process::exit(if selftest::run() == 0 { 0 } else { 1 }),
        _ => {}
    }
    // the rest: -p PLAYER, --line, --json, in any order
    let (mut line, mut json) = (false, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-p" | "--player" => match it.next() {
                Some(p) if !p.is_empty() && p.len() <= 200 => prefer = Some(p.clone()),
                _ => {
                    eprintln!("lyrics: -p needs a player name");
                    std::process::exit(2);
                }
            },
            "--line" => line = true,
            "--json" => json = true,
            other => {
                eprintln!("lyrics: unknown option {:?} (see --help)", text::clean_text(other, 60));
                std::process::exit(2);
            }
        }
    }
    if json && !line {
        eprintln!("lyrics: --json goes with --line");
        std::process::exit(2);
    }
    if line {
        line::run(prefer, json);
        return;
    }
    if !term::is_tty() {
        eprintln!("lyrics: needs a terminal");
        std::process::exit(1);
    }
    let watch = player::PlayerWatch::new(prefer);
    app::App::new(app::Source::Live(watch)).run();
}
