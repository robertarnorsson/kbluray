# Changelog

What changed in each release, with its date: the problem, then the fix. Newest first.

## 1.0.1 (2026-11-18)

### Fixed

- **Skipping fast could go backwards**
  - **Problem:** pressing ← or → faster than new pictures appeared made each skip
    shorter, until skipping forward went back.
  - **Fix:** while the picture on screen is still from before the last skip, the
    next skip counts from where the last one landed. Page Up / Page Down do the same.

## 1.0.0 (2026-11-15)

The first release.
