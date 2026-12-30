<p align="center"><img src="assets/banner.svg" width="800" alt="KBluRay"></p>

<p align="center">
  <a href="https://github.com/robertarnorsson/kbluray/releases/latest"><img src="https://img.shields.io/github/v/release/robertarnorsson/kbluray" alt="Latest release"></a>
  <a href="https://github.com/robertarnorsson/kbluray/actions/workflows/build.yml"><img src="https://img.shields.io/github/actions/workflow/status/robertarnorsson/kbluray/build.yml?branch=main" alt="Build"></a>
  <a href="https://github.com/robertarnorsson/kbluray/releases"><img src="https://img.shields.io/github/downloads/robertarnorsson/kbluray/total" alt="Downloads"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D6" alt="Windows 10 and 11">
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-MIT-blue" alt="MIT licence"></a>
</p>

KBluRay plays Blu-ray and UHD discs on Windows, straight from the drive, with the
disc's own menus. It's a single exe of about 8 MB, with the libraries it needs built
in. There's nothing to install and no settings screen; if you want to change
something, you write it in a text file.

It isn't a wrapper around VLC or mpv. It reads the disc with libbluray, decodes with
a trimmed FFmpeg, and draws and plays sound with plain Windows APIs. The K stands for
Kino, Norwegian for cinema.

![KBluRay playing Sintel from an .iso, with the info panel open](screenshots/info.jpg)

## What it plays

- Blu-ray and UHD discs, from a drive, an `.iso` file or a folder with `BDMV` in it.
- Both kinds of disc menu: HDMV (the built-in kind) and BD-J (written in Java),
  including pop-up menus during the film and their button sounds.
- HDR10 and HDR10+ films, tone-mapped for an ordinary SDR screen, scene by scene on
  HDR10+ discs. Dolby Vision discs play their HDR10 layer.
- The audio and subtitle tracks the disc's menus pick, or the ones you ask for, in
  stereo, 5.1 or 7.1 as Windows' speaker setup has it (TrueHD and DTS-HD in full).
- Fullscreen, chapters, skips, screenshots, an info panel and a live log.

## Getting started

You need Windows 10 or 11 (64-bit), a Blu-ray drive, and a graphics card with an
OpenGL 2.0 driver (any card from the last fifteen years with its driver installed).

1. Download `KBluRay-<version>-windows-x64.zip` from the releases and unzip it
   anywhere.
2. Run `kbluray.exe`. Windows may warn that it doesn't know the app, as it does for
   any new unsigned program; choose **More info**, then **Run anyway**.
3. Put a disc in, before or after starting. With one drive it starts playing; with
   two or more you get a list to pick from.

**Java 8 to 23** is only needed for discs whose menus are written in Java (BD-J).
Java 17 is a safe pick and can sit next to a newer Java you already have; Java 24
and later can't run these menus. Without it such discs still play their main film,
and the player says why the menus are missing.

**Encrypted (AACS) discs** need an AACS library: `libaacs.dll` or `libmmbd.dll` in
`C:\Windows\System32`, or another one named by `aacs_library=` in `kbluray.conf`.
KBluRay doesn't come with one. Without one, the window says the disc is encrypted.
The log's `[AACS]` line says which library was used.

The full manual, with every setting, key and fix for common problems, is
`kbluray.html` in the zip ([docs/kbluray.html](docs/kbluray.html) here). What each
release fixed or added is in [CHANGELOG.md](CHANGELOG.md).

## Keys

| Key | What it does |
|---|---|
| Arrows, Enter | The disc's menus. With no menu on screen: ↑ ↓ volume, ← → skip 10 s |
| + / - | Volume, also over a menu |
| 0 | Mute, and back |
| Space | Pause and carry on |
| Page Up / Page Down | Previous or next chapter |
| A / S | Next audio track / next subtitles (then off) |
| Esc / M | The disc's pop-up menu / top menu |
| F1-F4 | The remote's red, green, yellow and blue buttons |
| F or F11 | Fullscreen |
| I / L / K | Info panel / log / all keys, as bound now |
| P | Screenshot to your Pictures folder |
| E twice | Eject, or close the tray |
| Q | Quit |

The media keys work too, and the mouse works in HDMV menus. Keys can be changed in an
`input.conf`, written the way mpv's is: see the manual. K shows them all, as they're
bound now:

![The keys overlay (K)](screenshots/keybinds.jpg)

## Settings

Settings go in `kbluray.conf`, next to `kbluray.exe` (for a portable copy) or in
`%APPDATA%\KBluRay\`. You don't need one. Each line is `option=value`, and `#`
starts a comment:

```
volume=80
fullscreen=yes
audio_language=jpn
subtitles_language=eng
region=B          # auto (from Windows' country), A, B, C or any
audio_channels=5.1 # auto (Windows' speaker setup), stereo, 5.1 or 7.1
refresh_rate=match
```

Every option is in the manual. A line the player doesn't understand is skipped and
noted in the log (press L, look for `[CONF]`).

## Limits

- HDR is converted for an SDR screen; there's no true HDR output yet.
- Sound is decoded and sent to Windows as PCM, not passed through to a receiver;
  Atmos and DTS:X play their 7.1 bed.
- No 3D, picture-in-picture or secondary audio.
- Text subtitles (TextST, rare) can show a moment early.

More, with what real discs taught us, is in [docs/NOTES.md](docs/NOTES.md).

## Files it keeps

No installer and nothing in the registry. Settings are only where you put them.
The player writes to `%LOCALAPPDATA%\KBluRay`: the log of the last run
(`kbluray.log`), what each disc's menus saved (`disc_data`), the list of discs
tried, which opened and why any failed (`discs.txt`), and the two Java files BD-J
menus run on (`jars`).
All of it stays on your PC. Deleting the folder only loses the discs' saved places
and the list; the rest comes back on the next run.

## Building

`scripts\build-exe.cmd` builds the player as `kbluray.exe` in the project root:
`cargo build --release` (Rust 2024 edition, no crates), then a copy. The release
build links the C runtime statically, so the exe needs nothing beyond Windows.
Run `cargo fmt` before a pull request; `rustfmt.toml` keeps the long-line style.

The native libraries are prebuilt static libraries, checked in under `native/windows`
and linked into the exe by `build.rs`: FFmpeg (trimmed), libbluray with FreeType and
libudfread, `kbdec` (our C layer over FFmpeg), and libbluray's two BD-J jars, which
the exe carries and unpacks for Java. To rebuild them, close the player and run
`scripts\build-deps.cmd` (or `build-deps.cmd libbluray`, `kbdec` or `bdj` for one;
`kbdec` needs one full run first, for FFmpeg's headers). `build-deps.cmd sources` only
downloads and unpacks the sources into `deps\`, as the builds expect them.
It needs:

- Visual Studio's C++ build tools (MSVC),
- MSYS2 in `C:\msys64` with `make`, `nasm` and `diffutils`,
- `meson` and `ninja` from pip (`py -m pip install --user meson ninja`),
- a JDK 8 to 19 for the BD-J jars (javac 20 can't target Java 7): `JAVA_HOME`'s, or
  one installed in Program Files.

It downloads the FFmpeg and libbluray sources (and FreeType, through Meson's
WrapDB) into `deps\`. The top of `scripts/build-deps.sh` says what each library is
built with, and why.

`scripts\build-release.cmd` makes a release from scratch, with the same tools: it
unpacks the sources again (so only our patches are on them), builds every library,
runs the tests and builds the exe. It packs `dist\KBluRay-<version>-windows-x64.zip`
(the exe, this README, the changelog, the manual, the licences) and
`dist\KBluRay-<version>-source.zip` (the libraries' source archives and the
committed repository, which the LGPL asks to publish alongside). Commit first. The
rebuilt libraries differ from the checked-in ones only in their build timestamps.

`kbluray --help` lists the command line. A terminal waits until the player closes;
`start kbluray` gives the prompt back at once.
`kbluray DISC --dump FILE [--mb N] [--raw]` writes N MB (default 200) of the stream
the decoder would get to FILE instead of playing, to check timestamps with ffprobe;
`--raw` skips the timestamp rewriting. It stops early when the disc sends nothing for
30 s: its end, or a menu waiting for a key.

How it works is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md); debugging help and
what each log line means are in [docs/NOTES.md](docs/NOTES.md).

| Path | What's there |
|---|---|
| `src/main.rs` | Startup, the playback loop (frame timing, keys), shutdown |
| `src/window.rs` | The window and its message loop; OpenGL drawing, the video shader |
| `src/keys.rs` | What each key does: the defaults and `input.conf` |
| `src/config.rs` | `kbluray.conf` |
| `src/ui.rs` | The player's own graphics: panels, text, the spinner and window icon, drawn on the CPU |
| `src/bluray.rs` | The libbluray binding: opening, navigation, events |
| `src/feeder.rs` | The thread that reads the disc and feeds the decoder |
| `src/rewriter.rs` | Makes timestamps continuous across clip and playlist changes |
| `src/overlay.rs` | Menu and subtitle graphics, and when to show them |
| `src/pgs.rs` | PG subtitles: decoding their display sets from the stream |
| `src/decoder.rs` | Demuxing and decoding, through kbdec |
| `src/audio.rs` | The audio queue and output (waveOut); the master clock |
| `src/dll.rs` | The C libraries' declarations, and the BD-J jars inside the exe |
| `src/log.rs` | The log: stdout and stderr piped through, kept for the L view |
| `src/drive.rs` | The optical drives: finding them, their state, stopping the disc at closing |
| `src/discs.rs` | The list of discs tried (`discs.txt`) |
| `src/screenshot.rs` | Saving screenshots as JPEG |
| `kbdec/kbdec.c` | The small C layer over FFmpeg |
| `scripts/` | Building the native libraries and releases, and our libbluray patches |
| `build.rs` | Links the C libraries into the exe, with its icon and version info |
| `assets/` | The logo, the banner on this page, and the icon made from the logo (`scripts\make-icon.ps1`) |
| `screenshots/` | The pictures in this README, and in the manual (built in there) |
| `native/windows/` | The built static libraries and jars that go into the exe |
| `licenses/` | The libraries' licences, sources and our changes (`THIRD-PARTY.md`) |

## Credits

KBluRay was written with the help of Claude, directed and tested
on real discs by its author.

Thank you to the people behind libbluray and libudfread (VideoLAN), FFmpeg and
FreeType: KBluRay stands on years of their work.

Screenshots show Sintel © Blender Foundation, durian.blender.org, under CC BY 3.0.

## Licences

KBluRay's own code (the Rust and `kbdec/kbdec.c`) is under the MIT licence: see
`LICENSE`. Its exe carries FFmpeg, libbluray and libudfread (LGPL 2.1), FreeType and
ASM; `licenses/THIRD-PARTY.md` lists them. Each release
has a source zip with the libraries' sources, our changes to them and everything
needed to build the exe again with your own build of one of them.

Blu-ray, Blu-ray Disc and BD-J are trademarks of the Blu-ray Disc Association.
KBluRay isn't affiliated with or endorsed by it, or by the makers of the other
software and formats it names (see `licenses/THIRD-PARTY.md`).
