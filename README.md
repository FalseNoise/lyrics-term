# lyrics-term

Synced lyrics for whatever you're playing, right in your terminal.

- Follows the active player on Linux (Spotify, browsers, Audacious, mpv, anything that speaks MPRIS)
- Lyrics come from a `.lrc` file next to the song, lyrics in the file's tags, or [lrclib.net](https://lrclib.net) (cached)
- Word-timed lyrics are sung word by word, with a big bouncy current line
- Optional [cava](https://github.com/karlstav/cava) visualizer strip
- If you use DankMaterialShell, the colours follow your wallpaper palette

## Install

Copy this into a terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/FalseNoise/lyrics-term/main/install.sh | bash
```

It asks for your password once to install the few packages it needs (Arch, Debian/Ubuntu, Fedora and openSUSE are handled), then puts the `lyrics` command in `~/.local/bin`. Run the same line again to update.

Then play a song and run:

```sh
lyrics
```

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

Pick a player when several are open: `lyrics -p spotify` (names as in `playerctl -l`, a prefix is enough).

## Notes

- The big line is drawn with Unicode 16 "octant" block characters. [foot](https://codeberg.org/dnkl/foot) draws them perfectly. If your terminal shows boxes or gaps instead, press `p` to switch to normal text.
- What's needed: Python 3, PyGObject and playerctl. Optional: numpy + pillow (big lyrics), cava (visualizer), ffmpeg (lyrics stored in the file's tags), the Inter font (the big line's font).
- Other distros: install the packages above yourself, then run the installer with `LYRICS_NO_DEPS=1`.

## Safety

Lyrics on lrclib are user-submitted and any app can set its own track title, so lyrics-term treats both as untrusted:

- Terminal control codes are removed from lyrics and track info, so they can't change your terminal's title, write to your clipboard or mess up the screen
- Downloads, lyric files and lines are size-capped, and only `https` is followed
- A broken cache, palette or player can't crash it, and cache files are written atomically

Check it on your machine with `lyrics --selftest` (offline, about a second).

## Uninstall

```sh
curl -fsSL https://raw.githubusercontent.com/FalseNoise/lyrics-term/main/install.sh | bash -s -- --uninstall
```

## License

MIT
