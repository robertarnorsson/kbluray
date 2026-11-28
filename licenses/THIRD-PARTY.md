# Third-party software in KBluRay

These libraries are linked into KBluRay's exe; libbluray's BD-J jars are carried
inside it and unpacked at start-up (`%LOCALAPPDATA%\KBluRay\jars\<version>`), as Java
loads them from files. They keep their own licences, whose texts are in this folder.

| Library | Version | Licence | Text | Source |
|---|---|---|---|---|
| FFmpeg (libavcodec, libavformat, libavfilter, libavutil, libswresample) | 9.0.2 | LGPL 2.1 or later | `LGPL-2.1.txt` | https://ffmpeg.org/releases/ffmpeg-9.0.2.tar.xz |
| libbluray, with its BD-J jars | 1.5.1 | LGPL 2.1 or later | `LGPL-2.1.txt` | https://code.videolan.org/videolan/libbluray/-/archive/1.5.1/libbluray-1.5.1.tar.gz |
| libudfread (built into libbluray) | 1.2.0, commit 139a2194 (the one libbluray 1.5.1 pins) | LGPL 2.1 or later | `LGPL-2.1.txt` | https://code.videolan.org/videolan/libudfread/-/archive/139a2194525f2745b98a98e4d8fa627d07440176/libudfread-139a2194525f2745b98a98e4d8fa627d07440176.tar.gz |
| FreeType (built into libbluray) | 2.15.0 | FreeType License (FTL) | `FreeType-FTL.txt` | https://download.savannah.gnu.org/releases/freetype/ |
| ASM (inside libbluray's jar) | 5.0.4 | BSD 3-clause | `ASM-BSD.txt` | shipped in libbluray's source, `contrib/asm` |
| Rust standard library | (the compiler's) | MIT or Apache 2.0 | `Rust-MIT.txt` | https://github.com/rust-lang/rust |

Portions of this software are copyright © 2026 The FreeType Project
(www.freetype.org). All rights reserved.

## How they're built

`scripts/build-deps.sh` builds all of them from the archives above, with MSVC:

- **FFmpeg** is configured with `--disable-everything` and only the parts a Blu-ray
  needs turned back on. Nothing under the GPL is enabled (no `--enable-gpl`), so the
  build stays LGPL. FFmpeg's source is not modified.
- **libbluray** first gets three fixes libbluray made after 1.5.1
  (`scripts/libbluray-upstream.patch`, each named by its commit), then these changes
  of ours, all in this repository:
  - `scripts/libbluray-uncached.patch`: disc files are read unbuffered on Windows.
  - `scripts/libbluray-region.patch`: a region-free setting (a disc's HDMV region
    check gets the region it asks for).
  - `scripts/libbluray-reread.patch`: a stream unit read back out of sync is read
    again, twice at most.
  - `scripts/libbluray-marks.patch`: disc apps hear of a playlist mark when the
    picture on screen reaches it, not when it's read.
  - `scripts/libbluray-clear-units.patch`: a stream unit with its copy permission bits
    clear isn't handed to the AACS library, as libaacs itself skips it.
  - In `build-deps.sh`, a missing `break` is added to `StreamInfo.getVideoSize()`
    in the BD-J Java, so UHD video reports its size, and `Libbluray.java` sets
    `bluray.network.connected` to `NO`, so disc apps get no network (no BD-Live).
  - In `build-deps.sh`, with `LIBAACS_PATH` set, `aacs.c` loads only that AACS
    library, not another one found by name, also when a BD+ disc asks for libmmbd.
  - `scripts/libbluray-bdj.patch` (BD-J Java): calls between disc apps no longer
    deadlock when one is shut down (and still end before the next title's apps
    start), and drawing to a hidden menu is logged as info.
  - `scripts/libbluray-rate.patch` (BD-J Java): the disc's media clock stops while
    paused and goes on from where it is when the rate changes.
- **kbdec** is KBluRay's own C code (`kbdec/kbdec.c`) over FFmpeg.

Each release has a source zip next to it (`KBluRay-<version>-source.zip`, made by
`scripts/build-release.cmd`): the FFmpeg, libbluray, libudfread and FreeType archives above, as
they were built, and this repository, with our changes and the build scripts.

## Using your own build of a library

The LGPL lets you run KBluRay with a modified build of FFmpeg or libbluray. They're
linked into the exe statically, so you build the exe again with yours: change the
library's source (from the source zip, or `deps\src` after a build), run
`scripts\build-deps.cmd` to build the static libraries into `native\windows`, then
`scripts\build-exe.cmd`. The README's Building section lists the tools it takes.

## Trademarks

Blu-ray, Blu-ray Disc and BD-J are trademarks of the Blu-ray Disc Association.
Java is a trademark of Oracle. Dolby, Dolby TrueHD and
Dolby Digital are trademarks of Dolby Laboratories; DTS and DTS-HD are DTS, Inc.'s.
FFmpeg is a trademark of Fabrice Bellard. KBluRay isn't affiliated with or endorsed
by any of them; the names are used only to say what it plays and works with.
