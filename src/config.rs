//! Settings from kbluray.conf (`option=value`, mpv-style), next to the exe or in
//! %APPDATA%\KBluRay\. A bad line is logged and ignored: a typo never stops the player.

use std::path::PathBuf;
use std::sync::OnceLock;

const NAME: &str = "kbluray.conf";

static CONFIG: OnceLock<Config> = OnceLock::new();

#[derive(Debug, PartialEq)]
pub struct Config {
    pub drive: DriveChoice,
    /// A drive plays in one KBluRay window at a time; the others don't offer it.
    pub one_window_per_drive: bool,
    /// The folder the open dialog starts in; None: where it was last.
    pub open_folder: Option<String>,
    /// Where screenshots go; None: Pictures.
    pub screenshot_folder: Option<String>,
    /// Screenshots with the player's panels (info, notes...) on them.
    pub screenshot_ui: bool,
    /// Screenshots at the video's own size (4K for a 4K film); false: as big as shown.
    pub screenshot_video_size: bool,
    /// JPEG quality, 1-100.
    pub screenshot_quality: u32,
    /// Percent, 0 to audio::MAX_VOLUME.
    pub volume: u32,
    /// False: the main film plays straight away, without the disc's menus.
    pub menus: bool,
    /// True: M opens the top menu even where the disc forbids it (its intro clips).
    pub force_menu: bool,
    /// False: the mouse does nothing in menus, and the cursor hides there as over a film.
    pub mouse_menus: bool,
    /// As libbluray's PSR20: 1 A, 2 B, 4 C, 0 any; None: Windows' country's.
    pub region: Option<u32>,
    pub log: LogLevel,
    /// ISO 639-2 codes ("eng"): the tracks the disc picks; the menus follow the audio's.
    pub audio_language: Option<String>,
    pub subtitles_language: Option<String>,
    pub fullscreen: bool,
    /// Resizing the window by its edges keeps it 16:9, the shape of a Blu-ray picture.
    pub keep_aspect: bool,
    /// How far Left/Right skip.
    pub skip_seconds: i64,
    /// Seconds of the disc read ahead of what plays: rides out slow drive reads.
    pub cache_seconds: u64,
    /// Nits shown as the screen's white when tone-mapping HDR (reference white is 203).
    pub hdr_white: f32,
    /// Everything drawn in 16-235, for a TV that expects limited range from the PC.
    pub limited_range: bool,
    /// The window's first client size, in pixels at 100% display scaling.
    pub window_size: (i32, i32),
    pub window_position: WindowPosition,
    /// Positive: the sound later than the picture (for a receiver that adds its own delay).
    pub audio_delay_ms: i64,
    /// The sound output whose name holds this (any case); None: Windows' default.
    pub audio_device: Option<String>,
    /// The channels sound goes out in (2, 6 for 5.1, 8 for 7.1); None: the speaker setup's.
    pub audio_channels: Option<usize>,
    /// Decoding on the GPU when it can.
    pub hwdec: bool,
    /// Interlaced video (1080i, SD) made into whole pictures, a picture per field.
    pub deinterlace: bool,
    pub scaler: Scaler,
    /// The picture's 10 bits (or tone-mapped light) dithered down to the screen's 8.
    pub dither: bool,
    /// Fullscreen switches the screen to the film's frame rate (24 Hz for 23.976).
    pub match_refresh: bool,
    /// Fullscreen on this screen, counted from the left from 1; None: the window's.
    pub fullscreen_monitor: Option<usize>,
    pub always_on_top: bool,
    /// How long the cursor waits over a playing film before hiding; None: never.
    pub cursor_hide: Option<std::time::Duration>,
    /// The AACS library to load (a .dll's full path); None: libaacs.dll or libmmbd.dll in System32.
    pub aacs_library: Option<String>,
}

/// How the picture is scaled to the window.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Scaler {
    /// Sharp, few rings: Spline36 up, Hermite down.
    Spline36,
    /// Sharper, a little ringing: Catmull-Rom up, Hermite down.
    CatmullRom,
    /// Soft: plain linear both ways.
    Bilinear,
}

/// Where the window first opens.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum WindowPosition {
    /// Where Windows puts new windows.
    Auto,
    /// The middle of the main screen's work area.
    Center,
    /// Its top left corner (the frame's), in screen pixels.
    At(i32, i32),
}

impl Default for Config {
    fn default() -> Config {
        Config {
            drive: DriveChoice::Ask,
            one_window_per_drive: true,
            open_folder: None,
            screenshot_folder: None,
            screenshot_ui: false,
            screenshot_video_size: true,
            screenshot_quality: 90,
            volume: 100,
            menus: true,
            force_menu: false,
            mouse_menus: true,
            region: None,
            log: LogLevel::Normal,
            audio_language: None,
            subtitles_language: None,
            fullscreen: false,
            keep_aspect: true,
            skip_seconds: 10,
            cache_seconds: 2,
            hdr_white: 203.0,
            limited_range: false,
            window_size: (1280, 720),
            window_position: WindowPosition::Auto,
            audio_delay_ms: 0,
            audio_device: None,
            audio_channels: None,
            hwdec: true,
            deinterlace: true,
            scaler: Scaler::Spline36,
            dither: true,
            match_refresh: false,
            fullscreen_monitor: None,
            always_on_top: false,
            cursor_hide: Some(std::time::Duration::from_millis(1500)),
            aacs_library: None,
        }
    }
}

/// What to play when no disc is named on the command line.
#[derive(Debug, PartialEq)]
pub enum DriveChoice {
    /// With two or more drives, list them to pick from.
    Ask,
    /// The first Blu-ray found in any drive plays.
    Auto,
    /// Only this drive (its root, e.g. "E:\"), as if named on the command line.
    Only(String),
}

/// How much FFmpeg and libbluray write to the log.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum LogLevel {
    /// Only their errors.
    Quiet,
    Normal,
    /// FFmpeg's detail, and libbluray's trace of the player, menus and BD-J.
    Debug,
}

/// The settings, read on first use.
pub fn get() -> &'static Config {
    CONFIG.get_or_init(load)
}

/// A settings file called `name`: next to the exe, else in %APPDATA%\KBluRay\.
pub fn find(name: &str) -> Option<PathBuf> {
    let portable = std::env::current_exe().ok().map(|exe| exe.with_file_name(name));
    let appdata = std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("KBluRay").join(name));
    [portable, appdata].into_iter().flatten().find(|p| p.is_file())
}

fn load() -> Config {
    let Some(path) = find(NAME) else {
        return Config::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            eprintln!("[CONF] settings from {}", path.display());
            parse(&text)
        }
        Err(e) => {
            eprintln!("[CONF] can't read {}: {e}", path.display());
            Config::default()
        }
    }
}

fn parse(text: &str) -> Config {
    let mut c = Config::default();
    for (n, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((option, value)) = line.split_once('=').map(|(o, v)| (o.trim(), v.trim())) else {
            eprintln!("[CONF] line {}: not option=value, ignored: {line}", n + 1);
            continue;
        };
        let ok = match option {
            "drive" => set(&mut c.drive, drive(value)),
            "one_window_per_drive" => set(&mut c.one_window_per_drive, yes_no(value)),
            "open_folder" => set(&mut c.open_folder, Some((!value.is_empty() && !value.eq_ignore_ascii_case("last")).then(|| value.trim_matches('"').to_string()))),
            "screenshot_folder" => set(&mut c.screenshot_folder, Some((!value.is_empty() && !value.eq_ignore_ascii_case("pictures")).then(|| value.trim_matches('"').to_string()))),
            "screenshot_ui" => set(&mut c.screenshot_ui, yes_no(value)),
            "screenshot_size" => set(
                &mut c.screenshot_video_size,
                match value.to_ascii_lowercase().as_str() {
                    "video" => Some(true),
                    "window" => Some(false),
                    _ => None,
                },
            ),
            "screenshot_quality" => set(&mut c.screenshot_quality, value.parse().ok().filter(|q| (1..=100).contains(q))),
            "volume" => set(&mut c.volume, value.parse().ok().filter(|&v| v <= crate::audio::MAX_VOLUME)),
            "menus" => set(&mut c.menus, yes_no(value)),
            "force_menu" => set(&mut c.force_menu, yes_no(value)),
            "mouse_menus" => set(&mut c.mouse_menus, yes_no(value)),
            "region" => set(
                &mut c.region,
                match value.to_ascii_uppercase().as_str() {
                    "AUTO" => Some(None),
                    "A" => Some(Some(1)),
                    "B" => Some(Some(2)),
                    "C" => Some(Some(4)),
                    "ANY" => Some(Some(0)),
                    _ => None,
                },
            ),
            "log" => set(&mut c.log, log_level(value)),
            "audio_language" => set(&mut c.audio_language, language(value).map(Some)),
            "subtitles_language" => set(&mut c.subtitles_language, language(value).map(Some)),
            "fullscreen" => set(&mut c.fullscreen, yes_no(value)),
            "keep_aspect" => set(&mut c.keep_aspect, yes_no(value)),
            "skip" => set(&mut c.skip_seconds, value.parse().ok().filter(|s| (1..=600).contains(s))),
            "cache" => set(&mut c.cache_seconds, value.parse().ok().filter(|s| (1..=30).contains(s))),
            "hdr_white" => set(&mut c.hdr_white, value.parse().ok().filter(|n| (50.0..=1000.0).contains(n))),
            "output_range" => set(&mut c.limited_range, output_range(value)),
            "window_size" => set(&mut c.window_size, pair(value, 'x').filter(|&(w, h)| (320..=7680).contains(&w) && (180..=4320).contains(&h))),
            "window_position" => set(&mut c.window_position, window_position(value)),
            "audio_delay" => set(&mut c.audio_delay_ms, value.parse().ok().filter(|ms: &i64| ms.abs() <= 5000)),
            "audio_device" => set(&mut c.audio_device, Some((!value.is_empty() && !value.eq_ignore_ascii_case("default")).then(|| value.to_string()))),
            "audio_channels" => set(
                &mut c.audio_channels,
                match value.to_ascii_lowercase().as_str() {
                    "auto" => Some(None),
                    "stereo" | "2.0" => Some(Some(2)),
                    "5.1" => Some(Some(6)),
                    "7.1" => Some(Some(8)),
                    _ => None,
                },
            ),
            "hwdec" => set(&mut c.hwdec, yes_no(value)),
            "deinterlace" => set(&mut c.deinterlace, yes_no(value)),
            "scaler" => set(&mut c.scaler, scaler(value)),
            "dither" => set(&mut c.dither, yes_no(value)),
            "refresh_rate" => set(
                &mut c.match_refresh,
                match value.to_ascii_lowercase().as_str() {
                    "match" => Some(true),
                    "no" | "keep" => Some(false),
                    _ => None,
                },
            ),
            "fullscreen_monitor" => set(
                &mut c.fullscreen_monitor,
                match value.to_ascii_lowercase().as_str() {
                    "current" => Some(None),
                    v => v.parse().ok().filter(|&n| (1..=16).contains(&n)).map(Some),
                },
            ),
            "always_on_top" => set(&mut c.always_on_top, yes_no(value)),
            "aacs_library" => set(&mut c.aacs_library, Some((!value.is_empty() && !value.eq_ignore_ascii_case("system32")).then(|| value.trim_matches('"').to_string()))),
            "cursor_hide" => set(
                &mut c.cursor_hide,
                match value.to_ascii_lowercase().as_str() {
                    "no" | "never" => Some(None),
                    v => v.parse::<f64>().ok().filter(|s| (0.1..=60.0).contains(s)).map(|s| Some(std::time::Duration::from_secs_f64(s))),
                },
            ),
            _ => {
                eprintln!("[CONF] line {}: unknown option {option}, ignored", n + 1);
                continue;
            }
        };
        if !ok {
            eprintln!("[CONF] line {}: bad value for {option}, ignored: {value}", n + 1);
        }
    }
    c
}

fn set<T>(slot: &mut T, value: Option<T>) -> bool {
    value.map(|v| *slot = v).is_some()
}

/// ask, auto, or a drive letter (E, E: or E:\).
fn drive(value: &str) -> Option<DriveChoice> {
    match value.to_ascii_lowercase().as_str() {
        "ask" => Some(DriveChoice::Ask),
        "auto" => Some(DriveChoice::Auto),
        v => {
            let letter = crate::drive::drive_letter(v).or_else(|| crate::drive::drive_letter(&format!("{v}:")))?;
            Some(DriveChoice::Only(format!("{}:\\", letter.to_ascii_uppercase())))
        }
    }
}

fn yes_no(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "yes" | "true" => Some(true),
        "no" | "false" => Some(false),
        _ => None,
    }
}

fn scaler(value: &str) -> Option<Scaler> {
    match value.to_ascii_lowercase().as_str() {
        "spline36" => Some(Scaler::Spline36),
        "catmull_rom" | "catmull-rom" => Some(Scaler::CatmullRom),
        "bilinear" => Some(Scaler::Bilinear),
        _ => None,
    }
}

/// full or limited: true for limited.
fn output_range(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "full" => Some(false),
        "limited" => Some(true),
        _ => None,
    }
}

/// Two whole numbers split by `sep`: "1280x720", "100,50".
fn pair(value: &str, sep: char) -> Option<(i32, i32)> {
    let (a, b) = value.split_once(sep)?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// auto, center, or X,Y.
fn window_position(value: &str) -> Option<WindowPosition> {
    match value.to_ascii_lowercase().as_str() {
        "auto" => Some(WindowPosition::Auto),
        "center" | "centre" => Some(WindowPosition::Center),
        v => pair(v, ',').map(|(x, y)| WindowPosition::At(x, y)),
    }
}

fn log_level(value: &str) -> Option<LogLevel> {
    match value.to_ascii_lowercase().as_str() {
        "quiet" => Some(LogLevel::Quiet),
        "normal" => Some(LogLevel::Normal),
        "debug" => Some(LogLevel::Debug),
        _ => None,
    }
}

/// The ISO 639-2/T code discs use: "fra" from "fra", "fre" or "fr".
fn language(value: &str) -> Option<String> {
    let value = value.to_ascii_lowercase();
    if !value.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    match value.len() {
        3 => Some(BIBLIOGRAPHIC_CODES.iter().find(|(b, _)| *b == value).map_or(value, |(_, t)| t.to_string())),
        2 if value == "no" => Some("nor".into()), // discs say Norwegian, not Bokmål (Windows' "nob")
        2 => three_letter_code(&value),
        _ => None,
    }
}

/// ISO 639-2/B codes and the /T ones discs use instead.
const BIBLIOGRAPHIC_CODES: [(&str, &str); 20] = [
    ("alb", "sqi"),
    ("arm", "hye"),
    ("baq", "eus"),
    ("bur", "mya"),
    ("chi", "zho"),
    ("cze", "ces"),
    ("dut", "nld"),
    ("fre", "fra"),
    ("geo", "kat"),
    ("ger", "deu"),
    ("gre", "ell"),
    ("ice", "isl"),
    ("mac", "mkd"),
    ("mao", "mri"),
    ("may", "msa"),
    ("per", "fas"),
    ("rum", "ron"),
    ("slo", "slk"),
    ("tib", "bod"),
    ("wel", "cym"),
];

/// ISO 639-1 `code` ("de") as ISO 639-2/T ("deu"), from Windows' locale data.
fn three_letter_code(code: &str) -> Option<String> {
    let name: Vec<u16> = code.encode_utf16().chain([0]).collect();
    let mut out = [0u16; 9];
    let n = unsafe { GetLocaleInfoEx(name.as_ptr(), LOCALE_SISO639LANGNAME2, out.as_mut_ptr(), out.len() as i32) };
    let three = String::from_utf16_lossy(&out[..(n.max(1) - 1) as usize]);
    (three.len() == 3).then_some(three)
}

const LOCALE_SISO639LANGNAME2: u32 = 0x67;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLocaleInfoEx(locale: *const u16, kind: u32, data: *mut u16, len: i32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_comments_and_mistakes() {
        assert_eq!(parse(""), Config::default());
        assert_eq!(parse("\u{feff}# just a comment\n\n  drive = auto  # inline\n").drive, DriveChoice::Auto);
        assert_eq!(parse("drive=e:").drive, DriveChoice::Only("E:\\".into()));
        assert_eq!(parse("drive=F").drive, DriveChoice::Only("F:\\".into()));
        assert_eq!(parse("drive=G:\\").drive, DriveChoice::Only("G:\\".into()));
        assert_eq!(parse("drive=auto\ndrive=ASK").drive, DriveChoice::Ask, "the last one wins");
        // Ignored, with a log line each: the defaults stay.
        assert_eq!(parse("drive=atuo\ncolour=red\nfullscreen\ndrive=1"), Config::default());
    }

    #[test]
    fn languages_as_discs_code_them() {
        let codes = ["eng", "ENG", "en", "fre", "fr", "ger", "de", "no", "nor", "sv", "zz", "english", "e1g"].map(language);
        let want = [Some("eng"), Some("eng"), Some("eng"), Some("fra"), Some("fra"), Some("deu"), Some("deu"), Some("nor"), Some("nor"), Some("swe"), None, None, None];
        assert_eq!(codes, want.map(|c| c.map(String::from)));
    }

    #[test]
    fn every_option() {
        let c = parse(
            "volume=60\none_window_per_drive=no\nopen_folder=\"D:\\Films\"\nscreenshot_folder=D:\\Shots\nscreenshot_ui=yes\nscreenshot_size=window\nscreenshot_quality=100\nmenus=no\nforce_menu=yes\nmouse_menus=no\nregion=b\nlog=Debug\naudio_language=ENG\nsubtitles_language=swe\nfullscreen=yes\nkeep_aspect=no\nskip=30\ncache=8\nhdr_white=150\noutput_range=Limited\nwindow_size=1920 x 1080\nwindow_position=-1910, 40\naudio_delay=-120\naudio_device=Realtek\naudio_channels=5.1\nhwdec=no\ndeinterlace=no\nscaler=Catmull_Rom\ndither=no\nrefresh_rate=match\nfullscreen_monitor=2\nalways_on_top=yes\ncursor_hide=3\naacs_library=\"D:\\AACS\\libaacs.dll\"",
        );
        let expected = Config {
            volume: 60,
            one_window_per_drive: false,
            open_folder: Some(r"D:\Films".into()),
            screenshot_folder: Some(r"D:\Shots".into()),
            screenshot_ui: true,
            screenshot_video_size: false,
            screenshot_quality: 100,
            menus: false,
            force_menu: true,
            mouse_menus: false,
            region: Some(2),
            log: LogLevel::Debug,
            audio_language: Some("eng".into()),
            subtitles_language: Some("swe".into()),
            fullscreen: true,
            keep_aspect: false,
            skip_seconds: 30,
            cache_seconds: 8,
            hdr_white: 150.0,
            limited_range: true,
            window_size: (1920, 1080),
            window_position: WindowPosition::At(-1910, 40),
            audio_delay_ms: -120,
            audio_device: Some("Realtek".into()),
            audio_channels: Some(6),
            hwdec: false,
            deinterlace: false,
            scaler: Scaler::CatmullRom,
            dither: false,
            match_refresh: true,
            fullscreen_monitor: Some(2),
            always_on_top: true,
            cursor_hide: Some(std::time::Duration::from_secs(3)),
            aacs_library: Some(r"D:\AACS\libaacs.dll".into()),
            ..Config::default()
        };
        assert_eq!(c, expected);
        let bad = "volume=151\nvolume=-1\nmenus=maybe\nforce_menu=1\nmouse_menus=off\nregion=D\none_window_per_drive=0\nlog=loud\naudio_language=zz\nsubtitles_language=sw3\nskip=0\nskip=601\ncache=0\ncache=31\nhdr_white=20\noutput_range=tv\nwindow_size=100x100\nwindow_size=1280\nwindow_position=middle\naudio_delay=9000\nscaler=lanczos\nrefresh_rate=60\nfullscreen_monitor=0\ncursor_hide=0\nscreenshot_size=4k\nscreenshot_quality=0\nscreenshot_quality=101\nscreenshot_ui=maybe\naudio_channels=6";
        assert_eq!(parse(bad), Config::default());
        assert_eq!(parse("window_position=Center").window_position, WindowPosition::Center);
        assert_eq!(parse("cursor_hide=never").cursor_hide, None);
        assert_eq!(parse("region=c\nregion=Any").region, Some(0));
        assert_eq!(parse("region=b\nregion=auto").region, None);
        assert_eq!(parse("audio_device=default").audio_device, None);
        assert_eq!(parse("audio_channels=Stereo").audio_channels, Some(2));
        assert_eq!(parse("audio_channels=7.1\naudio_channels=auto").audio_channels, None);
        assert_eq!(parse("open_folder=D:\\Films\nopen_folder=last").open_folder, None);
        assert_eq!(parse("aacs_library=D:\\x.dll\naacs_library=System32").aacs_library, None);
    }
}
