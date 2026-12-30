# Changelog

What changed in each release, with its date: the problem, then the fix. Newest first.

## 1.0.4 (2026-12-30)

### Added

- **`kbluray --help`**
  - **What:** lists the command line in the terminal. An unknown option now gives
    an error instead of being opened as a disc.

- **More in the log**
  - **What:** `log=debug` also shows menu pages, button choices and keys. A disc's
    button sounds are logged as they play, not only when one is missing.

### Fixed

- **Menu presses ran late or got lost**
  - **Problem:** in menus of discs without Java, a button's action waited until the
    player next read from the disc. A second press before that replaced it, and
    while paused nothing happened until playback went on.
  - **Fix:** the action runs right at the press. While paused, the menu or title
    chosen shows its first picture.

- **`--dump` never ended on some discs**
  - **Problem:** with less on the disc than `--mb` asks for, or at a menu waiting
    for a key, it ran on for ever and filled the log.
  - **Fix:** it stops once the disc has sent nothing for 30 s, and keeps what it
    has. At a title's end with nothing after it, the player no longer reads
    without pause, which also kept a processor core busy.

### Changed

- **A terminal waits for the player**
  - **What:** `kbluray` in a terminal gives the prompt back when the player closes,
    as other programs do. Closing the terminal doesn't close the player. Before
    Windows 11 24H2, a console window flashes up when KBluRay starts from Explorer.

## 1.0.3 (2026-11-28)

### Fixed

- **Some disc menus stayed black after a title change**
  - **Problem:** on The Odyssey the top menu after the intro stayed black. The
    intro's disc app, as it closed, told the menu "title ended" after the next
    title had already told it "title started", so the menu stopped its new video.
  - **Fix:** a closing disc app's last messages arrive before the next title's
    apps start.

- **Discs with BD+ said the AACS library wouldn't load**
  - **Problem:** on a disc with BD+ as well as AACS, the player stopped at once with
    "the AACS library found wouldn't load", though it loads for other discs.
  - **Fix:** the AACS library found is used for these discs too.

- **Some disc menus never came up after the opening logo**
  - **Problem:** on Deadpool the screen stayed black after the logo. The disc app
    waits to hear that the logo's last part has started, a single picture held on
    screen, and the player told it only once that picture was shown, which it
    never quite was.
  - **Fix:** when the disc holds still and everything read has been shown, the
    disc app hears of the rest at once.

## 1.0.2 (2026-11-27)

### Fixed

- **Some discs closed the player at their menu**
  - **Problem:** on discs whose menu clips aren't encrypted, as on The Odyssey, some
    AACS libraries garbled those clips and overwrote the player's memory: the menu's
    loading screen, then the player closed without a message.
  - **Fix:** parts of a clip that aren't encrypted no longer go through the AACS
    library at all.

### Changed

- **`build-deps.cmd sources`** downloads and unpacks the libraries' sources into
  `deps\` without building, and a build of one library replaces only its own files.

## 1.0.1 (2026-11-18)

### Fixed

- **Skipping fast could go backwards**
  - **Problem:** pressing ← or → faster than new pictures appeared made each skip
    shorter, until skipping forward went back.
  - **Fix:** while the picture on screen is still from before the last skip, the
    next skip counts from where the last one landed. Page Up / Page Down do the same.

## 1.0.0 (2026-11-15)

The first release.
