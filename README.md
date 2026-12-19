# lyrics-term

Synced lyrics for whatever you're playing, right in your terminal. One small Rust program, nothing else to install.

- Follows the active player on Linux (Spotify, browsers, Audacious, mpv, anything that speaks MPRIS)
- Lyrics come from, in order: a `.lrc` file next to the song, lyrics you synced yourself, lyrics in the file's tags, [lrclib.net](https://lrclib.net) (several kinds of search), then plain lyrics from [Genius](https://genius.com) or [lyrics.ovh](https://lyrics.ovh). Everything is cached
- Steady even when a player's position reports wobble (Audacious's do): lines never flip back and forth
- Word-timed lyrics are sung word by word, with a big bouncy current line
- **Sync mode**: no timed lyrics for a song? Tap along once and they're timed, and you can share them on lrclib for everyone
- Colours follow DankMaterialShell or pywal (live, as your wallpaper changes), otherwise your terminal's own colours
- Optional [cava](https://github.com/karlstav/cava) visualizer strip
- `lyrics --line` for status bars

## Install

Copy this into a terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/FalseNoise/lyrics-term/main/install.sh | bash
```

It puts the `lyrics` command in `~/.local/bin`. No password and no packages needed: on x86_64 and ARM64 it downloads a ready-made binary, checks its signature and checksum, and runs its selftest before installing. Elsewhere it builds from source if you have [Rust](https://rustup.rs).

Then play a song and run:

```sh
lyrics
```

## Updating

```sh
lyrics --update
```

lyrics never checks for updates on its own; it only updates when you run that. Running the install line again works too.

## Keys

| key | does |
| --- | --- |
| `q` | quit |
| `space` | play / pause |
| `←` `→` | seek 5 s |
| `+` `-` (or `↑` `↓`) | nudge the sync by 0.1 s (remembered per song) |
| `0` | reset the sync |
| `r` | fetch the lyrics again |
| `h` | hide / show the header and progress bar |
| `p` | big bouncy lyrics on / off |
| `c` | visualizer on / off |
| `m` | colours from your wallpaper (matugen) on / off |
| `s` | sync mode (see below) |

`h`, `p`, `c` and `m` are remembered for next time.

Pick a player when several are open: `lyrics -p spotify` (the player's MPRIS name, as in `playerctl -l`; a prefix is enough).

## Sync mode

When a song only has plain lyrics (or the timing is off), press `s`, play the song from the start and tap `space` as each line begins. `⌫` takes back the last tap and jumps back a bit, `←` `→` seek, `esc` cancels.

After the last line your timing is saved (in `~/.local/share/lyrics-term/lrc/`) and used from then on. You can then press `u` twice to publish it on lrclib.net so everyone gets it. That's public, so it always asks first.

## Status bars

```sh
lyrics --line            # prints the current line each time it changes
lyrics --line --json     # {"text", "tooltip", "class"} per line, Waybar style
```

Waybar example:

```json
"custom/lyrics": { "exec": "lyrics --line --json", "return-type": "json", "max-length": 60 }
```

## Settings

`~/.config/lyrics-term/settings.json` (written when you toggle something; every field is optional):

```json
{
  "big": true,
  "visualizer": true,
  "header": true,
  "colors": "auto",
  "extra_sources": true,
  "genius": true
}
```

- `colors`: `auto` (DankMaterialShell, then pywal, then your terminal's colours), `dms`, `wal`, `terminal`, `builtin` or `matugen`
- `matugen` (the `m` key) makes the colours from your wallpaper with [matugen](https://github.com/InioX/matugen), which needs to be installed. The wallpaper is found through DankMaterialShell, swww/awww, hyprpaper, pywal or GNOME, and the colours follow it when it changes. matugen only runs as a dry run with an empty config, so your own matugen templates never run. If your wallpaper isn't found, set `"wallpaper": "~/path/to/image.png"` (or a colour like `"#336699"`).
- `big`: leave it out to decide by terminal. It starts on in foot, kitty, ghostty and WezTerm, which draw the octant characters it's made of; elsewhere press `p` to try it
- `genius` / `extra_sources`: ask Genius / lyrics.ovh for plain lyrics when lrclib has nothing (Genius is read from its song pages, so if Genius changes them it may stop finding things until lyrics-term is updated)

## Notes

- Optional: cava for the visualizer. Everything else is built in, including the big line's font (Inter Bold, SIL Open Font License, see `assets/Inter-LICENSE.txt`).
- Build it yourself: `cargo build --release --locked`, or `bash install.sh` from a clone.
- Version 2 is a Rust rewrite of the original Python script: same keys, same cache (`~/.cache/lyrics-term`), about a tenth of the memory and CPU.

## Safety

Lyrics on lrclib are user-submitted and any app can set its own track title, so lyrics-term treats both as untrusted:

- Terminal control codes are removed from lyrics and track info, so they can't change your terminal's title, write to your clipboard or mess up the screen
- Downloads, lyric files and lines are size-capped, and only `https` is followed
- A broken cache, settings file, palette or player can't crash it, and files are written atomically
- A frozen player can't freeze the screen, and a lost D-Bus connection reconnects by itself
- Releases are built by GitHub Actions and then signed offline with a key that never touches GitHub. `lyrics --update` and the installer refuse anything that isn't signed with it, so even a hijacked repo couldn't push a bad update
- Genius pages are read by a small, size-capped scanner that keeps only the lyrics, and search hits must match the artist and title, so a translation or another song is never shown

Check it on your machine with `lyrics --selftest`: 96 offline checks in a few seconds, no player or internet needed.

## Uninstall

```sh
curl -fsSL https://raw.githubusercontent.com/FalseNoise/lyrics-term/main/install.sh | bash -s -- --uninstall
```

## License

MIT
