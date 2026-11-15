//! What each key does: KEYS_DEFAULT, changed by an mpv-style input.conf (`KEY action
//! [value] [action [value]]`, `KEY ignore`). Of two actions, the first that applies right
//! now wins. Keys can have Ctrl+, Shift+ and Alt+ before them.

use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    MenuUp,
    MenuDown,
    MenuLeft,
    MenuRight,
    MenuEnter,
    PopupMenu,
    TopMenu,
    Red,
    Green,
    Yellow,
    Blue,
    Pause,
    VolumeUp,
    VolumeDown,
    Mute,
    SkipBack,
    SkipForward,
    PrevChapter,
    NextChapter,
    NextAudio,
    NextSubtitles,
    Stop,
    Eject,
    Fullscreen,
    Info,
    Log,
    Keys,
    Screenshot,
    Quit,
}

use Action::*;

/// Each action's name in input.conf.
const ACTIONS: [(Action, &str); 29] = [
    (MenuUp, "menu_up"),
    (MenuDown, "menu_down"),
    (MenuLeft, "menu_left"),
    (MenuRight, "menu_right"),
    (MenuEnter, "menu_enter"),
    (PopupMenu, "popup_menu"),
    (TopMenu, "top_menu"),
    (Red, "red"),
    (Green, "green"),
    (Yellow, "yellow"),
    (Blue, "blue"),
    (Pause, "pause"),
    (VolumeUp, "volume_up"),
    (VolumeDown, "volume_down"),
    (Mute, "mute"),
    (SkipBack, "skip_back"),
    (SkipForward, "skip_forward"),
    (PrevChapter, "prev_chapter"),
    (NextChapter, "next_chapter"),
    (NextAudio, "next_audio"),
    (NextSubtitles, "next_subtitles"),
    (Stop, "stop"),
    (Eject, "eject"),
    (Fullscreen, "fullscreen"),
    (Info, "info"),
    (Log, "log"),
    (Keys, "keys"),
    (Screenshot, "screenshot"),
    (Quit, "quit"),
];

/// The keys out of the box, written as an input.conf would be.
pub const KEYS_DEFAULT: &str = "
UP         menu_up volume_up
DOWN       menu_down volume_down
LEFT       menu_left skip_back
RIGHT      menu_right skip_forward
ENTER      menu_enter
ESC        popup_menu
M          top_menu
F1         red
F2         green
F3         yellow
F4         blue
SPACE      pause
PLAYPAUSE  pause
STOP       stop
+          volume_up
-          volume_down
KP_ADD     volume_up
KP_SUBTRACT volume_down
0          mute
PGUP       prev_chapter
PREV       prev_chapter
PGDWN      next_chapter
NEXT       next_chapter
A          next_audio
S          next_subtitles
F          fullscreen
F11        fullscreen
I          info
L          log
K          keys
P          screenshot
Q          quit
E_DBL      eject
";

impl Action {
    /// Whether it does anything with a disc menu on screen (`menu`) or not.
    pub fn applies(self, menu: bool) -> bool {
        match self {
            MenuUp | MenuDown | MenuLeft | MenuRight => menu,
            Pause | SkipBack | SkipForward | PrevChapter | NextChapter => !menu,
            _ => true,
        }
    }

    pub fn name(self) -> &'static str {
        ACTIONS.iter().find(|(a, _)| *a == self).map_or("", |(_, n)| n)
    }
}

/// Virtual-key code, name in input.conf (mpv's where it has one), label in the K overlay.
const KEY_NAMES: [(u32, &str, &str); 30] = [
    (0x26, "UP", "↑"),
    (0x28, "DOWN", "↓"),
    (0x25, "LEFT", "←"),
    (0x27, "RIGHT", "→"),
    (0x0D, "ENTER", "Enter"),
    (0x1B, "ESC", "Esc"),
    (0x20, "SPACE", "Space"),
    (0x09, "TAB", "Tab"),
    (0x08, "BS", "Backspace"),
    (0x21, "PGUP", "PgUp"),
    (0x22, "PGDWN", "PgDn"),
    (0x24, "HOME", "Home"),
    (0x23, "END", "End"),
    (0x2D, "INS", "Ins"),
    (0x2E, "DEL", "Del"),
    (0xB3, "PLAYPAUSE", "Play"),
    (0xB0, "NEXT", "Next"),
    (0xB1, "PREV", "Prev"),
    (0xB2, "STOP", "Stop"),
    (0xBB, "+", "+"),
    (0xBD, "-", "-"),
    (0xBC, ",", ","),
    (0xBE, ".", "."),
    (0x6B, "KP_ADD", "Num +"),
    (0x6D, "KP_SUBTRACT", "Num -"),
    (0x6A, "KP_MULTIPLY", "Num *"),
    (0x6F, "KP_DIVIDE", "Num /"),
    (0x6E, "KP_DEC", "Num ."),
    (0xBF, "/", "/"),
    (0xBA, ";", ";"),
];

/// Added to a key's code for pressing it twice quickly (`_DBL` after its name).
pub const DOUBLE: u32 = 0x1_0000;
/// Added for each modifier held with the key (`Ctrl+`, `Shift+`, `Alt+` before its name).
pub const CTRL: u32 = 0x2_0000;
pub const SHIFT: u32 = 0x4_0000;
pub const ALT: u32 = 0x8_0000;
const MODIFIERS: [(u32, &str, &str); 3] = [(CTRL, "CTRL+", "Ctrl+"), (SHIFT, "SHIFT+", "Shift+"), (ALT, "ALT+", "Alt+")];

/// The virtual-key code for a name in input.conf: KEY_NAMES, A-Z, 0-9, F1-F24, KP0-KP9,
/// each with `_DBL` for a double press and modifiers before it.
fn key_code(name: &str) -> Option<u32> {
    let up = name.to_ascii_uppercase();
    for (bit, prefix, _) in MODIFIERS {
        if let Some(key) = up.strip_prefix(prefix).filter(|k| !k.is_empty()) {
            return key_code(key).map(|vk| vk | bit);
        }
    }
    if let Some(key) = up.strip_suffix("_DBL") {
        return key_code(key).map(|vk| vk | DOUBLE);
    }
    if let Some(&(vk, ..)) = KEY_NAMES.iter().find(|(_, n, _)| *n == up) {
        return Some(vk);
    }
    let b = up.as_bytes();
    match b {
        [c] if c.is_ascii_alphanumeric() => Some(*c as u32), // 'A'.. and '0'.. are their own codes
        [b'F', ..] => up[1..].parse::<u32>().ok().filter(|n| (1..=24).contains(n)).map(|n| 0x6F + n),
        [b'K', b'P', d] if d.is_ascii_digit() => Some(0x60 + (d - b'0') as u32),
        _ => None,
    }
}

/// How the K overlay shows key `vk`.
fn key_label(vk: u32) -> String {
    if let Some((bit, _, label)) = MODIFIERS.iter().find(|(bit, ..)| vk & bit != 0) {
        return format!("{label}{}", key_label(vk & !bit));
    }
    if vk & DOUBLE != 0 {
        return format!("{} ×2", key_label(vk & !DOUBLE));
    }
    match KEY_NAMES.iter().find(|(k, ..)| *k == vk) {
        Some((_, _, label)) => label.to_string(),
        None if (0x70..=0x87).contains(&vk) => format!("F{}", vk - 0x6F),
        None if (0x60..=0x69).contains(&vk) => format!("Num {}", vk - 0x60),
        None => char::from_u32(vk).filter(char::is_ascii_alphanumeric).map_or(format!("#{vk:02X}"), String::from),
    }
}

/// Key code, then its actions in order, each with its value (seconds, percent) if any.
pub type Bindings = Vec<(u32, Vec<(Action, Option<u32>)>)>;

/// The values an action takes: skip seconds, volume steps in percent.
fn value_range(action: Action) -> Option<std::ops::RangeInclusive<u32>> {
    match action {
        SkipBack | SkipForward => Some(1..=3600),
        VolumeUp | VolumeDown => Some(1..=100),
        _ => None,
    }
}

/// Reads input.conf text over `bindings`; a bad line is logged and skipped.
fn parse(text: &str, bindings: &mut Bindings, file: &str) {
    for (n, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let mut words = line.split('#').next().unwrap_or("").split_whitespace();
        let Some(key) = words.next() else { continue };
        let Some(vk) = key_code(key) else {
            eprintln!("[KEYS] {file} line {}: unknown key {key}, ignored", n + 1);
            continue;
        };
        let mut actions: Vec<(Action, Option<u32>)> = Vec::new();
        for word in words {
            match ACTIONS.iter().find(|(_, name)| name.eq_ignore_ascii_case(word)) {
                Some(&(a, _)) => actions.push((a, None)),
                None if word.eq_ignore_ascii_case("ignore") => {}
                // A number is the value of the action before it.
                None => match (word.parse::<u32>(), actions.last_mut()) {
                    (Ok(v), Some((a, value @ None))) if value_range(*a).is_some_and(|r| r.contains(&v)) => *value = Some(v),
                    (Ok(_), _) => eprintln!("[KEYS] {file} line {}: value {word} doesn't fit the action before it, ignored", n + 1),
                    _ => eprintln!("[KEYS] {file} line {}: unknown action {word}, ignored", n + 1),
                },
            }
        }
        bindings.retain(|(k, _)| *k != vk);
        bindings.push((vk, actions));
    }
}

fn load() -> Bindings {
    let mut bindings = Vec::new();
    parse(KEYS_DEFAULT, &mut bindings, "defaults");
    if let Some(path) = crate::config::find("input.conf") {
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                eprintln!("[KEYS] keys from {}", path.display());
                parse(&text, &mut bindings, "input.conf");
            }
            Err(e) => eprintln!("[KEYS] can't read {}: {e}", path.display()),
        }
    }
    bindings
}

fn bindings() -> &'static Bindings {
    static BINDINGS: OnceLock<Bindings> = OnceLock::new();
    BINDINGS.get_or_init(load)
}

/// The action key `vk` does now, with a disc menu on screen or not (`menu`).
pub fn action(vk: u32, menu: bool) -> Option<Action> {
    action_in(bindings(), vk, menu)
}

fn action_in(bindings: &Bindings, vk: u32, menu: bool) -> Option<Action> {
    bound(bindings, vk, menu).map(|(a, _)| a)
}

/// The value of the action key `vk` does now, if it has one (skip seconds, volume step).
pub fn value(vk: u32, menu: bool) -> Option<u32> {
    bound(bindings(), vk, menu).and_then(|(_, v)| v)
}

/// The key's actions, else as a single press, else without Shift (which some keyboard
/// layouts need for + and -); then the first that applies now.
fn bound(bindings: &Bindings, vk: u32, menu: bool) -> Option<(Action, Option<u32>)> {
    match bindings.iter().find(|(k, _)| *k == vk) {
        Some((_, actions)) => actions.iter().copied().find(|(a, _)| a.applies(menu)),
        None if vk & DOUBLE != 0 => bound(bindings, vk & !DOUBLE, menu),
        None if vk & SHIFT != 0 => bound(bindings, vk & !SHIFT, menu),
        None => None,
    }
}

/// What pressing key `vk` again would do, when only a double press of it does anything.
pub fn on_second_press(vk: u32, menu: bool) -> Option<Action> {
    let bindings = bindings();
    action_in(bindings, vk, menu).is_none().then(|| action_in(bindings, vk | DOUBLE, menu)).flatten()
}

/// How a key is written in the K overlay, for notes.
pub fn label(vk: u32) -> String {
    key_label(vk)
}

/// Whether key `vk` is bound to `action` at all, menu or not.
pub fn is(vk: u32, action: Action) -> bool {
    [false, true].into_iter().any(|menu| bound(bindings(), vk, menu).is_some_and(|(a, _)| a == action))
}

/// One line of the K overlay: what it does, its key caps (each with its colour for the
/// remote's coloured buttons), and whether it does anything right now (menu or not).
pub struct HelpRow {
    pub what: String,
    pub keys: Vec<(String, Option<[f32; 4]>)>,
    pub now: bool,
}

/// The K overlay: groups of rows, under their headings.
pub struct Help {
    pub groups: Vec<(&'static str, Vec<HelpRow>)>,
}

/// The K overlay for the keys as bound, with a disc menu on screen or not.
pub fn help(skip_seconds: i64, menu: bool) -> Help {
    help_in(bindings(), skip_seconds, menu)
}

/// The colour of the remote's button an action stands for.
fn color(action: Action) -> Option<[f32; 4]> {
    match action {
        Red => Some([0.90, 0.22, 0.21, 1.0]),
        Green => Some([0.26, 0.70, 0.31, 1.0]),
        Yellow => Some([0.98, 0.80, 0.18, 1.0]),
        Blue => Some([0.20, 0.45, 0.90, 1.0]),
        _ => None,
    }
}

/// Media keys and the number pad: last in their rows.
fn is_alternate(vk: u32) -> bool {
    (0xB0..=0xB3).contains(&vk) || (0x60..=0x6F).contains(&vk)
}

/// A row's text for its keys with a value: "Skip 60 s", "Volume 1%".
fn with_value(action: Action, value: u32) -> String {
    match action {
        SkipBack | SkipForward => format!("Skip {value} s"),
        _ => format!("Volume {value}%"),
    }
}

fn help_in(bindings: &Bindings, skip_seconds: i64, menu: bool) -> Help {
    let skip = format!("Skip {skip_seconds} s");
    #[allow(clippy::type_complexity)] // a table: page title, then each row's actions and words
    let spec: [(&str, Vec<(&[Action], &str)>); 3] = [
        (
            "Watching",
            vec![
                (&[Pause], "Pause"),
                (&[VolumeUp, VolumeDown], "Volume"),
                (&[Mute], "Mute"),
                (&[SkipBack, SkipForward], &skip),
                (&[PrevChapter, NextChapter], "Chapter"),
                (&[NextAudio], "Audio track"),
                (&[NextSubtitles], "Subtitles, then off"),
            ],
        ),
        (
            "Disc",
            vec![
                (&[MenuUp, MenuDown, MenuLeft, MenuRight], "Move in a menu"),
                (&[MenuEnter], "Choose"),
                (&[PopupMenu, TopMenu], "Pop-up / top menu"),
                (&[Red, Green, Yellow, Blue], "Coloured buttons"),
                (&[Stop], "Stop"),
                (&[Eject], "Eject / close tray"),
            ],
        ),
        ("Window", vec![(&[Fullscreen], "Fullscreen"), (&[Info], "Info"), (&[Log], "Log"), (&[Keys], "These keys"), (&[Screenshot], "Screenshot"), (&[Quit], "Quit")]),
    ];
    // The keys bound to `actions` with `value`: per action, then taken in turn (up, down,
    // then the next pair), media and number-pad keys last.
    let keys_for = |actions: &[Action], value: Option<u32>| {
        let per: Vec<Vec<(u32, Action)>> = actions.iter().map(|&a| bindings.iter().filter(|(_, bound)| bound.contains(&(a, value))).map(|&(vk, _)| (vk, a)).collect()).collect();
        let mut keys: Vec<(u32, Action)> = Vec::new();
        for i in 0..per.iter().map(Vec::len).max().unwrap_or(0) {
            keys.extend(per.iter().filter_map(|k| k.get(i)).filter(|(vk, _)| !keys.iter().any(|(k, _)| k == vk)).collect::<Vec<_>>());
        }
        keys.sort_by_key(|(vk, _)| is_alternate(*vk)); // stable: the order above stays
        keys.into_iter().map(|(vk, a)| (key_label(vk), color(a))).collect::<Vec<_>>()
    };
    let groups = spec
        .into_iter()
        .map(|(title, rows)| {
            let mut out = Vec::new();
            for (actions, what) in rows {
                let now = actions.iter().any(|a| a.applies(menu));
                let keys = keys_for(actions, None);
                if !keys.is_empty() {
                    out.push(HelpRow { what: what.to_string(), keys, now });
                }
                // Keys with a value get a row each value, under the plain one.
                let mut values: Vec<u32> = bindings.iter().flat_map(|(_, bound)| bound.iter().filter(|(a, _)| actions.contains(a)).filter_map(|&(_, v)| v)).collect();
                values.sort_unstable();
                values.dedup();
                for v in values {
                    out.push(HelpRow { what: with_value(actions[0], v), keys: keys_for(actions, Some(v)), now });
                }
            }
            (title, out)
        })
        .collect();
    Help { groups }
}

/// The bindings as input.conf lines, for the log at debug level.
pub fn describe() -> String {
    let action = |&(a, v): &(Action, Option<u32>)| v.map_or(a.name().to_string(), |v| format!("{} {v}", a.name()));
    bindings().iter().map(|(vk, actions)| format!("{} {}", key_label(*vk), actions.iter().map(action).collect::<Vec<_>>().join(" "))).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> Bindings {
        let mut b = Vec::new();
        parse(KEYS_DEFAULT, &mut b, "defaults");
        b
    }

    #[test]
    fn arrows_work_menus_or_playback() {
        let b = defaults();
        assert_eq!(action_in(&b, 0x26, true), Some(MenuUp));
        assert_eq!(action_in(&b, 0x26, false), Some(VolumeUp));
        assert_eq!(action_in(&b, 0x25, false), Some(SkipBack));
        assert_eq!(action_in(&b, 0x20, true), None, "no pausing under a menu");
        assert_eq!(action_in(&b, 0x0D, false), Some(MenuEnter));
        assert_eq!(action_in(&b, 0x72, false), Some(Yellow), "F3");
        assert_eq!(action_in(&b, 0x7A, false), Some(Fullscreen), "F11");
        assert_eq!(action_in(&b, 0x51, false), Some(Quit), "Q");
        assert_eq!(action_in(&b, 0xBB, true), Some(VolumeUp), "+ works in menus too");
        assert_eq!(action_in(&b, 0x28, true), Some(MenuDown), "the arrows still steer menus");
        assert_eq!(action_in(&b, 0x30, true), Some(Mute), "0");
        assert_eq!(action_in(&b, 0x45, false), None, "E once: nothing");
        assert_eq!(action_in(&b, 0x45 | DOUBLE, true), Some(Eject), "E twice");
        assert_eq!(action_in(&b, 0x41 | DOUBLE, false), Some(NextAudio), "A twice: A again");
    }

    #[test]
    fn input_conf_rebinds_and_unbinds() {
        let mut b = defaults();
        parse("q pause\nSPACE ignore  # not this\nkp5 red green\nUP volume_up\nnope pause\nx explode", &mut b, "input.conf");
        assert_eq!(action_in(&b, 0x51, false), Some(Pause));
        assert_eq!(action_in(&b, 0x20, false), None);
        assert_eq!(action_in(&b, 0x65, false), Some(Red));
        assert_eq!(action_in(&b, 0x26, true), Some(VolumeUp), "no longer works menus: volume there too");
        assert_eq!(action_in(&b, 0x26, false), Some(VolumeUp));
        assert_eq!(action_in(&b, 0x58, false), None, "x: its action unknown, so nothing");
    }

    #[test]
    fn modifiers_and_values() {
        let mut b = defaults();
        parse("Ctrl+RIGHT skip_forward 60\nshift+UP menu_up volume_up 1\nCtrl+Alt+P pause 5\nCtrl+F volume_up 900\nCtrl+E_DBL eject", &mut b, "input.conf");
        let value = |vk, menu| bound(&b, vk, menu).and_then(|(_, v)| v);
        assert_eq!(action_in(&b, 0x27 | CTRL, false), Some(SkipForward));
        assert_eq!(value(0x27 | CTRL, false), Some(60));
        assert_eq!(value(0x27, false), None, "Right alone: the skip setting");
        assert_eq!(action_in(&b, 0x26 | SHIFT, true), Some(MenuUp), "menus first");
        assert_eq!(value(0x26 | SHIFT, false), Some(1));
        assert_eq!(action_in(&b, 0x50 | CTRL | ALT, false), Some(Pause), "a value pause can't take is dropped");
        assert_eq!(value(0x46 | CTRL, false), None, "out of range");
        assert_eq!(action_in(&b, 0x45 | CTRL | DOUBLE, false), Some(Eject));
        assert_eq!(action_in(&b, 0xBB | SHIFT, false), Some(VolumeUp), "Shift+ unbound: the key alone");
        assert_eq!(action_in(&b, 0x25 | CTRL, false), None, "Ctrl+ unbound: nothing");
        assert_eq!(action_in(&b, 0x73 | ALT, false), None, "Alt+F4 is Windows'");
        assert_eq!(key_label(0x27 | CTRL), "Ctrl+→");
        assert_eq!(key_label(0x45 | CTRL | SHIFT | DOUBLE), "Ctrl+Shift+E ×2");
        assert_eq!(key_code("ctrl++"), Some(0xBB | CTRL));
        assert_eq!(key_code("Ctrl+"), None);
    }

    #[test]
    fn every_name_reads_back() {
        for (vk, name, _) in KEY_NAMES {
            assert_eq!(key_code(name), Some(vk), "{name}");
        }
        assert_eq!(key_code("f12"), Some(0x7B));
        assert_eq!(key_code("7"), Some(0x37));
        assert_eq!(key_label(0x72), "F3");
        assert_eq!(key_label(0x4B), "K");
        assert_eq!(key_code("e_dbl"), Some(0x45 | DOUBLE));
        assert_eq!(key_code("KP5_DBL"), Some(0x65 | DOUBLE));
        assert_eq!(key_code("_DBL"), None);
        assert_eq!(key_label(0x45 | DOUBLE), "E ×2");
    }

    #[test]
    fn help_follows_the_bindings() {
        let mut b = defaults();
        parse("F2 ignore\nG green\nCtrl+RIGHT skip_forward 60\nCtrl+LEFT skip_back 60\nShift+UP volume_up 1", &mut b, "input.conf");
        let help = help_in(&b, 10, false);
        let row = |group: usize, what: &str| help.groups[group].1.iter().find(|r| r.what == what).unwrap();
        let caps = |group: usize, what: &str| row(group, what).keys.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>();
        assert_eq!(caps(0, "Volume"), ["↑", "↓", "+", "-", "Num +", "Num -"], "pairs together; the number pad last");
        assert_eq!(caps(0, "Pause"), ["Space", "Play"]);
        assert_eq!(caps(1, "Stop"), ["Stop"]);
        assert_eq!(caps(1, "Coloured buttons"), ["F1", "G", "F3", "F4"]);
        assert_eq!(row(1, "Coloured buttons").keys[1].1, color(Green));
        assert_eq!(caps(0, "Skip 10 s"), ["←", "→"]);
        assert_eq!(caps(0, "Skip 60 s"), ["Ctrl+←", "Ctrl+→"]);
        assert_eq!(caps(0, "Volume 1%"), ["Shift+↑"]);
        let watching: Vec<&str> = help.groups[0].1.iter().map(|r| r.what.as_str()).collect();
        assert_eq!(&watching[..6], ["Pause", "Volume", "Volume 1%", "Mute", "Skip 10 s", "Skip 60 s"], "each value under its plain row");
        assert!(!row(1, "Move in a menu").now, "no menu up");
        assert!(row(0, "Pause").now);
        assert!(!help_in(&b, 10, true).groups[0].1[0].now, "no pausing under a menu");
    }
}
