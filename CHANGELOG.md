# Changelog

What changed in each release, with its date: the problem, then the fix. Newest first.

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
