//! lyrics — synced lyrics for whatever is playing, drawn in the terminal.

mod app;
mod big;
mod cava;
mod lrc;
mod octants;
mod palette;
mod player;
mod selftest;
mod sources;
mod term;
mod text;

const HELP: &str = "lyrics — synced lyrics for whatever is playing, drawn in the terminal.

Follows the active MPRIS player (Audacious, browsers, Spotify, ...). Lyrics
come from, in order: a sidecar .lrc next to the file, lyrics embedded in the
file's tags, then lrclib.net (cached in ~/.cache/lyrics-term). Word-timed
(\"enhanced\") LRC is sung word by word; plain LRC is swept at an estimated pace.
Colors follow the DankMaterialShell / matugen palette and update with it.

Keys:  q quit   space play/pause   ←/→ seek 5s   +/- (or ↑/↓) nudge sync 0.1s
       0 reset sync   r refetch lyrics   h hide/show header and progress bar
       p toggle big bouncy lyrics   c toggle the cava visualizer

Usage: lyrics [-p PLAYER]   (PLAYER as listed by `playerctl -l`, prefix ok)
       lyrics --selftest   (offline checks, no player or network needed)
       lyrics --version";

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
        Some("--selftest") => std::process::exit(if selftest::run() == 0 { 0 } else { 1 }),
        Some("-p") | Some("--player") => match args.get(1) {
            Some(p) => prefer = Some(p.clone()),
            None => {
                eprintln!("lyrics: -p needs a player name");
                std::process::exit(2);
            }
        },
        Some(other) => {
            eprintln!("lyrics: unknown option {other:?} (see --help)");
            std::process::exit(2);
        }
        None => {}
    }
    if !term::is_tty() {
        eprintln!("lyrics: needs a terminal");
        std::process::exit(1);
    }
    let watch = player::PlayerWatch::new(prefer);
    app::App::new(app::Source::Live(watch)).run();
}
