//! Minimal runtime binding to libbluray.

use crate::discs::Tried;
use std::env;
use std::ffi::{CStr, CString, OsString, c_char, c_int, c_void};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct BdEvent {
    pub event: u32,
    pub param: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BdPaletteEntry {
    pub y: u8,
    pub cr: u8,
    pub cb: u8,
    pub t: u8,
}

#[repr(C)]
pub struct BdRleElem {
    pub len: u16,
    pub color: u16,
}

#[repr(C)]
pub struct BdOverlay {
    pub pts: i64,
    pub plane: u8,
    pub cmd: u8,
    pub palette_update_flag: u8,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub palette: *const BdPaletteEntry,
    pub img: *const BdRleElem,
}

pub type OverlayProc = unsafe extern "C" fn(handle: *mut c_void, overlay: *const BdOverlay);

/// BD-J (Java menu) graphics: 32-bit 0xAARRGGBB pixels, not premultiplied.
#[repr(C)]
pub struct BdArgbOverlay {
    pub pts: i64,
    pub plane: u8,
    pub cmd: u8,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub stride: u16, // pixels
    pub argb: *const u32,
}

pub type ArgbOverlayProc = unsafe extern "C" fn(handle: *mut c_void, overlay: *const BdArgbOverlay);

// bluray.h's BLURAY_TITLE_INFO / BLURAY_CLIP_INFO / BLURAY_STREAM_INFO, as far as read here.
#[repr(C)]
struct SoundEffect {
    channels: u8,
    frames: u32,
    samples: *const i16, // 48 kHz; interleaved if stereo
}

#[repr(C)]
struct TitleInfo {
    idx: u32,
    playlist: u32,
    duration: u64,
    clip_count: u32,
    angle_count: u8,
    chapter_count: u32,
    mark_count: u32,
    clips: *const ClipInfo,
    chapters: *const ChapterInfo,
}

#[repr(C)]
struct ChapterInfo {
    idx: u32,
    start: u64, // 90 kHz, in the title
    duration: u64,
    offset: u64,
    clip_ref: u32,
    name: *const c_char,
}

#[repr(C)]
struct ClipInfo {
    pkt_count: u32,
    still_mode: u8,
    still_time: u16,
    stream_counts: [u8; 7], // video, audio, pg, ig, secondary audio, secondary video, dv
    streams: [*const StreamInfo; 7],
    start_time: u64,
    in_time: u64,
    out_time: u64,
    clip_id: [u8; 6],
}

#[repr(C)]
struct StreamInfo {
    coding_type: u8,
    format: u8,
    rate: u8,
    char_code: u8,
    lang: [u8; 4],
    pid: u16,
    aspect: u8,
    subpath_id: u8,
    dynamic_range: u8, // video: 0 SDR, 1 HDR10, 2 Dolby Vision (UHD only)
    rest: [u8; 3],     // colour space, cr and HDR10+ flags
}

const VIDEO: usize = 0;
const AUDIO: usize = 1; // indexes into ClipInfo's stream lists
const SUBTITLES: usize = 2; // PG and text subtitles

// bluray.h's BLURAY_DISC_INFO, as far as read here.
#[repr(C)]
struct DiscInfo {
    bluray_detected: u8,
    disc_name: *const c_char,
    udf_volume_id: *const c_char,
    disc_id: [u8; 20],
    no_menu_support: u8,
    first_play_supported: u8,
    top_menu_supported: u8,
    num_titles: u32,
    titles: *const c_void,
    first_play: *const c_void,
    top_menu: *const c_void,
    num_hdmv_titles: u32,
    num_bdj_titles: u32,
    num_unsupported_titles: u32,
    bdj_detected: u8,
    bdj_supported: u8,
    libjvm_detected: u8,
    bdj_handled: u8,
    bdj_org_id: [c_char; 9],
    bdj_disc_id: [c_char; 33],
    video_format: u8,
    frame_rate: u8,
    content_exist_3d: u8,
    initial_output_mode_preference: u8,
    provider_data: [u8; 32],
    aacs_detected: u8,
    libaacs_detected: u8,
    aacs_handled: u8,
    aacs_error_code: c_int,
    aacs_mkbv: c_int,
    bdplus_detected: u8,
    libbdplus_detected: u8,
    bdplus_handled: u8,
}

const TITLES_RELEVANT: u8 = 3; // without duplicate titles or clips
const SETTING_DECODE_PG: u32 = 0x100;
const SETTING_REGION: u32 = 20;
const SETTING_REGION_FREE: u32 = 0x1f0; // KBluRay's libbluray patch (libbluray-region.patch)
const SETTING_AUDIO_LANG: u32 = 16;
const SETTING_PG_LANG: u32 = 17;
const SETTING_MENU_LANG: u32 = 18;
const SETTING_PERSISTENT_ROOT: u32 = 0x200; // BD-J discs' saved data (resume points, settings)
const SETTING_BUDA_ROOT: u32 = 0x201; // libbluray's CACHE_ROOT: the disc's binding unit data area
const SETTING_JAVA_HOME: u32 = 0x202;
const SETTING_UO_RESTRICTION: u32 = 0x102; // how strictly the disc's bans on user actions hold; 0 none

pub const EVENT_NONE: u32 = 0;
pub const EVENT_ERROR: u32 = 1;
pub const EVENT_READ_ERROR: u32 = 2;
pub const EVENT_ENCRYPTED: u32 = 3;
pub const EVENT_TITLE: u32 = 5;
pub const EVENT_PLAYLIST: u32 = 6;
pub const EVENT_PLAYITEM: u32 = 7;
pub const EVENT_END_OF_TITLE: u32 = 10;
pub const EVENT_AUDIO_STREAM: u32 = 11;
pub const EVENT_PG_TEXTST_STREAM: u32 = 13;
pub const EVENT_PG_TEXTST: u32 = 17;
pub const EVENT_STILL: u32 = 25;
pub const EVENT_STILL_TIME: u32 = 26;
pub const EVENT_SOUND_EFFECT: u32 = 27;
pub const EVENT_IDLE: u32 = 28;
pub const EVENT_POPUP: u32 = 29;
pub const EVENT_MENU: u32 = 30;

// Remote-control keys for bd_user_input (keys.h).
pub const KEY_ROOT_MENU: u32 = 10;
pub const KEY_POPUP: u32 = 11;
pub const KEY_UP: u32 = 12;
pub const KEY_DOWN: u32 = 13;
pub const KEY_LEFT: u32 = 14;
pub const KEY_RIGHT: u32 = 15;
pub const KEY_ENTER: u32 = 16;
pub const KEY_MOUSE_ACTIVATE: u32 = 17;
pub const KEY_RED: u32 = 403; // then green, yellow, blue

// libbluray 1.5, ABI 4: check the structs above against bluray.h before moving on.

/// Whether an AACS library was found, for what to tell the user when a disc is encrypted.
static AACS: OnceLock<bool> = OnceLock::new();

/// Picks the AACS library: kbluray.conf's aacs_library, else libaacs.dll or libmmbd.dll in
/// System32. libbluray always gets a full path, and loads that or none (build-deps.sh).
pub fn find_aacs() {
    let system32 = env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows\System32"), |root| PathBuf::from(root).join("System32"));
    let dll = match &crate::config::get().aacs_library {
        Some(path) => PathBuf::from(path),
        None => {
            let names = ["libaacs.dll", "libmmbd.dll", "libmmbd64.dll"].map(|name| system32.join(name));
            names.iter().find(|dll| dll.is_file()).unwrap_or(&names[0]).clone()
        }
    };
    let found = dll.is_file();
    eprintln!("[AACS] {}{}", dll.display(), if found { "" } else { ": not there, so encrypted discs won't open" });
    let lib = dll.with_extension("").to_string_lossy().into_owned(); // libbluray adds the .dll
    crate::dll::set_c_env("LIBAACS_PATH", &lib);
    // libmmbd handles BD+ as well; with libaacs, libbluray looks for libbdplus as usual.
    if dll.file_name().is_some_and(|name| name.to_string_lossy().to_ascii_lowercase().starts_with("libmmbd")) {
        crate::dll::set_c_env("LIBBDPLUS_PATH", &lib);
    }
    _ = AACS.set(found);
}

/// Newest Java libbluray 1.5.1 runs: Java 24 removed the SecurityManager it needs.
const JAVA_NEWEST: u32 = 23;

/// The Java for BD-J menus, picked once.
enum Java {
    /// One that works: JAVA_HOME's if it does, else the newest installed.
    Use(PathBuf, u32),
    /// Only ones newer than JAVA_NEWEST (the newest's version).
    TooNew(u32),
    /// None found: libbluray looks by itself (registry, PATH).
    Unknown,
}

static JAVA: OnceLock<Java> = OnceLock::new();

/// Looks at JAVA_HOME, the Javas in Program Files (`<vendor>\<jdk>`) and those in the registry.
fn find_java() -> Java {
    let from_env = env::var_os("JAVA_HOME").map(PathBuf::from);
    let installed = env::var_os("ProgramFiles")
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .filter_map(|vendor| std::fs::read_dir(vendor.ok()?.path()).ok())
        .flatten()
        .filter_map(|home| Some(home.ok()?.path()));
    let found: Vec<(u32, PathBuf)> = from_env.into_iter().chain(installed).chain(registered_javas()).filter_map(|home| Some((java_version(&home)?, home))).collect();
    let works = |(v, _): &&(u32, PathBuf)| (8..=JAVA_NEWEST).contains(v);
    // JAVA_HOME's comes first, and wins when it works.
    let pick = found.first().filter(works).or_else(|| found.iter().filter(works).max_by_key(|(v, _)| *v));
    match (pick, found.iter().map(|(v, _)| *v).max()) {
        (Some((v, home)), _) => Java::Use(home.clone(), *v),
        (None, Some(v)) => Java::TooNew(v),
        (None, None) => Java::Unknown,
    }
}

/// The Java homes installers registered: JavaSoft's keys, and Adoptium's and Microsoft's own.
fn registered_javas() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    for kind in ["JDK", "JRE", "Java Development Kit", "Java Runtime Environment"] {
        let key = format!(r"SOFTWARE\JavaSoft\{kind}");
        homes.extend(registry_subkeys(&key).iter().filter_map(|version| registry_string(&format!(r"{key}\{version}"), "JavaHome")));
    }
    for vendor in ["Eclipse Adoptium", "Microsoft"] {
        for kind in ["JDK", "JRE"] {
            let key = format!(r"SOFTWARE\{vendor}\{kind}");
            for version in registry_subkeys(&key) {
                let vms = registry_subkeys(&format!(r"{key}\{version}"));
                homes.extend(vms.iter().filter_map(|vm| registry_string(&format!(r"{key}\{version}\{vm}\MSI"), "Path")));
            }
        }
    }
    homes.into_iter().map(PathBuf::from).collect()
}

/// The major version of the Java at `home`, if it has a jvm.dll where libbluray looks.
fn java_version(home: &Path) -> Option<u32> {
    if !["bin", r"jre\bin"].iter().any(|dir| home.join(dir).join(r"server\jvm.dll").is_file()) {
        return None;
    }
    parse_java_version(&std::fs::read_to_string(home.join("release")).ok()?)
}

/// `JAVA_VERSION="17.0.21"` gives 17; Java 8's "1.8.0_392" gives 8.
fn parse_java_version(release: &str) -> Option<u32> {
    let line = release.lines().find_map(|l| l.strip_prefix("JAVA_VERSION="))?.trim_matches('"');
    let mut parts = line.split(['.', '_', '+', '-']).map(|p| p.parse::<u32>().ok());
    match parts.next()?? {
        1 => parts.next()?,
        major => Some(major),
    }
}

/// A string value under HKEY_LOCAL_MACHINE.
fn registry_string(key: &str, value: &str) -> Option<OsString> {
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let mut buf = [0u16; 1024];
    let mut size = size_of_val(&buf) as u32;
    let status = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, wide(key).as_ptr(), wide(value).as_ptr(), RRF_RT_REG_SZ, ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) };
    let len = buf.iter().position(|&c| c == 0)?;
    (status == 0).then(|| OsString::from_wide(&buf[..len]))
}

/// The names of the keys under HKEY_LOCAL_MACHINE\`key`.
fn registry_subkeys(key: &str) -> Vec<String> {
    let wide: Vec<u16> = key.encode_utf16().chain([0]).collect();
    let mut handle = ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide.as_ptr(), 0, KEY_READ, &mut handle) } != 0 {
        return Vec::new();
    }
    let mut names = Vec::new();
    for index in 0.. {
        let mut name = [0u16; 256]; // the longest a key name can be, with its NUL
        let mut len = name.len() as u32;
        let status = unsafe { RegEnumKeyExW(handle, index, name.as_mut_ptr(), &mut len, ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut()) };
        if status != 0 {
            break;
        }
        names.push(String::from_utf16_lossy(&name[..len as usize]));
    }
    unsafe { RegCloseKey(handle) };
    names
}

const KEY_READ: u32 = 0x2_0019;
const HKEY_LOCAL_MACHINE: *mut c_void = 0x8000_0002_u32 as i32 as isize as *mut c_void; // sign-extended, as winreg.h has it
const RRF_RT_REG_SZ: u32 = 2;

/// The Blu-ray region (PSR20: 1 A, 2 B, 4 C) of Windows' country, logged.
fn windows_region() -> u32 {
    let mut name = [0u16; 16];
    let n = unsafe { GetUserDefaultGeoName(name.as_mut_ptr(), name.len() as c_int) };
    let country = String::from_utf16_lossy(&name[..(n.max(1) - 1) as usize]);
    let region = region_of(&country);
    let letter = match region {
        2 => "B",
        4 => "C",
        _ => "A",
    };
    eprintln!("[DISC] region {letter} (Windows' country: {})", if country.is_empty() { "unknown" } else { &country });
    region
}

/// The Blu-ray region of an ISO 3166 country ("SE"); B for any not listed, A if unknown.
fn region_of(country: &str) -> u32 {
    const A: &str = "AG AI AR AS AW BB BL BM BN BO BQ BR BS BZ CA CK CL CO CR CU CW DM DO EC FJ FK FM GD GF GL GP GT GU GY HK HN HT ID JM JP KH KI KN KP KR KY LA LC MF MH MM MO MP MQ MS MX MY NC NI NR NU PA PE PF PG PH PM PN PR PW PY SB SG SR SV SX TC TH TK TL TO TT TV TW UM US UY VC VE VG VI VN VU WF WS";
    const C: &str = "AF BD BT BY CN IN KG KZ LK MD MN MV NP PK RU TJ TM UA UZ";
    match country {
        c if c.len() != 2 || A.split(' ').any(|a| a == c) => 1,
        c if C.split(' ').any(|a| a == c) => 4,
        _ => 2,
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetUserDefaultGeoName(name: *mut u16, len: c_int) -> c_int;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(key: *mut c_void, subkey: *const u16, value: *const u16, flags: u32, kind: *mut u32, data: *mut c_void, size: *mut u32) -> i32;
    fn RegOpenKeyExW(key: *mut c_void, subkey: *const u16, options: u32, access: u32, opened: *mut *mut c_void) -> i32;
    fn RegEnumKeyExW(key: *mut c_void, index: u32, name: *mut u16, len: *mut u32, reserved: *mut u32, class: *mut u16, class_len: *mut u32, written: *mut c_void) -> i32;
    fn RegCloseKey(key: *mut c_void) -> i32;
}

type Bluray = c_void; // opaque BLURAY*

crate::dll::c_api! {
    bd_init: fn() -> *mut Bluray;
    bd_open_disc: fn(*mut Bluray, *const c_char, *const c_char) -> c_int;
    bd_close: fn(*mut Bluray);
    bd_play: fn(*mut Bluray) -> c_int;
    bd_read_ext: fn(*mut Bluray, *mut u8, c_int, *mut BdEvent) -> c_int;
    bd_get_event: fn(*mut Bluray, *mut BdEvent) -> c_int;
    bd_user_input: fn(*mut Bluray, i64, u32) -> c_int;
    bd_mouse_select: fn(*mut Bluray, i64, u16, u16) -> c_int;
    bd_read_skip_still: fn(*mut Bluray) -> c_int;
    bd_seek_time: fn(*mut Bluray, u64) -> i64;
    bd_tell_time: fn(*mut Bluray) -> u64;
    bd_set_presented_time: fn(*mut Bluray, u64); // scripts/libbluray-marks.patch
    bd_set_scr: fn(*mut Bluray, i64);
    bd_set_rate: fn(*mut Bluray, u32) -> c_int;
    bd_register_overlay_proc: fn(*mut Bluray, *mut c_void, Option<OverlayProc>);
    bd_register_argb_overlay_proc: fn(*mut Bluray, *mut c_void, Option<ArgbOverlayProc>, *mut c_void);
    bd_set_player_setting: fn(*mut Bluray, u32, u32) -> c_int;
    bd_set_player_setting_str: fn(*mut Bluray, u32, *const c_char) -> c_int;
    bd_get_playlist_info: fn(*mut Bluray, u32, u32) -> *mut TitleInfo;
    bd_free_title_info: fn(*mut TitleInfo);
    bd_get_disc_info: fn(*mut Bluray) -> *const DiscInfo;
    bd_get_titles: fn(*mut Bluray, u8, u32) -> u32;
    bd_get_title_info: fn(*mut Bluray, u32, u32) -> *mut TitleInfo;
    bd_select_title: fn(*mut Bluray, u32) -> c_int;
    bd_seek_chapter: fn(*mut Bluray, u32) -> i64;
    bd_select_stream: fn(*mut Bluray, u32, u32, u32) -> c_int;
    bd_get_sound_effect: fn(*mut Bluray, u32, *mut SoundEffect) -> c_int;
    bd_read_file: fn(*mut Bluray, *const c_char, *mut *mut c_void, *mut i64) -> c_int;
    free: fn(*mut c_void); // the C runtime's, for what bd_read_file allocated
}

/// An open disc, used by one thread at a time; dropping it closes the disc.
pub struct Disc {
    api: Api,
    bd: *mut Bluray,
    pub tried: Tried, // for the list of discs tried (discs.rs)
    /// Playing the main film alone, no menus: nothing follows its end.
    pub main_only: bool,
}

// Moved whole into the feeder thread, which is then its only user.
unsafe impl Send for Disc {}

impl Disc {
    /// Opens `path` and starts it, with its menus or at the main title if they can't run;
    /// also returns what the user should know about that. `handle` must outlive the Disc.
    pub fn open(path: &str, overlay: OverlayProc, argb: ArgbOverlayProc, handle: *mut c_void) -> Result<(Disc, Option<String>), String> {
        let api = API;
        let c_path = CString::new(path).map_err(|_| "disc path contains a NUL".to_string())?;
        let bd = unsafe { (api.bd_init)() };
        if bd.is_null() {
            return Err("libbluray wouldn't start (out of memory?).".into());
        }
        // Before opening: libbluray checks the Java as it opens the disc.
        let java = JAVA.get_or_init(|| {
            let java = find_java();
            match &java {
                Java::Use(home, v) => eprintln!("[JAVA] Java {v} at {}", home.display()),
                Java::TooNew(v) => eprintln!("[JAVA] only Java {v} found: BD-J menus need {JAVA_NEWEST} or older"),
                Java::Unknown => eprintln!("[JAVA] none found in JAVA_HOME or Program Files: libbluray looks by itself"),
            }
            java
        });
        // A Java too new is hidden behind a path that can't exist: the main film plays instead.
        let java_home = match java {
            Java::Use(home, _) => home.to_str().and_then(|h| CString::new(h).ok()),
            Java::TooNew(_) => Some(c"?".into()),
            Java::Unknown => None,
        };
        if let Some(home) = java_home {
            unsafe { (api.bd_set_player_setting_str)(bd, SETTING_JAVA_HOME, home.as_ptr()) };
        }
        if unsafe { (api.bd_open_disc)(bd, c_path.as_ptr(), ptr::null()) } == 0 {
            unsafe { (api.bd_close)(bd) };
            if !Path::new(path).exists() {
                return Err(format!("There's nothing at {path}."));
            }
            let why = "This disc isn't a Blu-ray, or it can't be read.";
            Tried::new(path.into(), &[0; 20], String::new()).failed(why);
            return Err(why.into());
        }
        unsafe {
            // Prime the event queue before any reads, as mpv's stream_bluray.c does.
            (api.bd_get_event)(bd, ptr::null_mut());
            (api.bd_register_overlay_proc)(bd, handle, Some(overlay));
            (api.bd_register_argb_overlay_proc)(bd, handle, Some(argb), ptr::null_mut());
            // libbluray then decodes the subtitle stream the disc's menus pick (PSR2).
            (api.bd_set_player_setting)(bd, SETTING_DECODE_PG, 1);
        }
        // The disc picks its tracks (and menu language) by these, when it starts.
        let config = crate::config::get();
        match config.region.unwrap_or_else(windows_region) {
            0 => unsafe { (api.bd_set_player_setting)(bd, SETTING_REGION_FREE, 1) },
            region => unsafe { (api.bd_set_player_setting)(bd, SETTING_REGION, region) },
        };
        if config.force_menu {
            // Past libbluray's default (5), only the menu call still obeys the disc.
            unsafe { (api.bd_set_player_setting)(bd, SETTING_UO_RESTRICTION, 0) };
        }
        let languages = [(SETTING_AUDIO_LANG, &config.audio_language), (SETTING_MENU_LANG, &config.audio_language), (SETTING_PG_LANG, &config.subtitles_language)];
        for (setting, language) in languages {
            if let Some(code) = language.as_deref().and_then(|l| CString::new(l).ok()) {
                unsafe { (api.bd_set_player_setting_str)(bd, setting, code.as_ptr()) };
            }
        }
        let tried = Tried::new(String::new(), &[0; 20], String::new());
        let mut disc = Disc { api, bd, tried, main_only: false }; // closes the disc on the error returns below
        let (name, id) = disc.name_and_id(path);
        let main = disc.main_title();
        disc.tried = Tried::new(name.clone().unwrap_or_else(|| "-".into()), &id, disc.kind());
        if let Some((_, playlist)) = main {
            eprintln!("[DISC] main title: playlist #{playlist}");
        }
        // Before bd_play: BD-J takes the folders as it starts.
        if let Some(dir) = data_dir(name.as_deref(), &id) {
            eprintln!("[DISC] its saved data in {}", dir.display());
            for (setting, sub) in [(SETTING_PERSISTENT_ROOT, "persistent"), (SETTING_BUDA_ROOT, "binding_unit")] {
                if let Some(path) = dir.join(sub).to_str().and_then(|p| CString::new(p).ok()) {
                    unsafe { (disc.api.bd_set_player_setting_str)(disc.bd, setting, path.as_ptr()) };
                }
            }
        }
        let start = |disc: &mut Disc| {
            disc.check_aacs()?;
            let notice = disc.menus_unplayable().map(|why| format!("{why}:\nplaying the main film, without the disc's menus."));
            if let Some(notice) = &notice {
                eprintln!("[DISC] {}", notice.replace('\n', " "));
                disc.select_main_title(main)?;
                disc.main_only = true;
            } else if !config.menus {
                eprintln!("[DISC] menus=no in kbluray.conf: playing the main film");
                disc.select_main_title(main)?;
                disc.main_only = true;
            } else if unsafe { (disc.api.bd_play)(disc.bd) } <= 0 {
                return Err("The disc's menus wouldn't start (bd_play failed).".to_string());
            }
            Ok(notice)
        };
        match start(&mut disc) {
            Ok(notice) => {
                if disc.main_only {
                    disc.tried.about += ", main film only";
                }
                Ok((disc, notice))
            }
            Err(why) => {
                disc.tried.failed(&why);
                Err(why)
            }
        }
    }

    /// The disc's name (its metadata title, else its volume label) and libbluray's ID for it.
    fn name_and_id(&self, path: &str) -> (Option<String>, [u8; 20]) {
        let Some(info) = (unsafe { (self.api.bd_get_disc_info)(self.bd).as_ref() }) else { return (None, [0; 20]) };
        let meta = std::fs::read_to_string(Path::new(path).join(r"BDMV\META\DL\bdmt_eng.xml")).ok();
        let title = meta.as_deref().and_then(|xml| Some(xml.split_once("<di:name>")?.1.split_once('<')?.0.replace("&amp;", "&")));
        // libbluray only reads the UDF label itself from images; a drive's comes from Windows.
        let label = (!info.udf_volume_id.is_null()).then(|| unsafe { CStr::from_ptr(info.udf_volume_id) }.to_string_lossy().into_owned());
        let label = label.filter(|l| !l.trim().is_empty()).or_else(|| crate::drive::drive_letter(path).and_then(crate::drive::label));
        (title.filter(|t| !t.trim().is_empty()).or(label), info.disc_id)
    }

    /// What the disc is, for discs.txt: "UHD, BD-J, AACS".
    fn kind(&self) -> String {
        let Some(info) = (unsafe { (self.api.bd_get_disc_info)(self.bd).as_ref() }) else { return "-".into() };
        // A UHD disc's index.bdmv is version 0300 ("INDX0300"), as libbluray tells them apart.
        let (mut data, mut size) = (ptr::null_mut(), 0i64);
        let uhd = unsafe { (self.api.bd_read_file)(self.bd, c"BDMV/index.bdmv".as_ptr(), &mut data, &mut size) } == 1 && {
            let version = unsafe { std::slice::from_raw_parts(data as *const u8, size.max(0) as usize) }.get(4..8).is_some_and(|v| v >= b"0300".as_slice());
            unsafe { (self.api.free)(data) };
            version
        };
        let mut kind = vec![if uhd { "UHD" } else { "BD" }, if info.bdj_detected != 0 { "BD-J" } else { "HDMV" }];
        if info.aacs_detected != 0 {
            kind.push("AACS");
        }
        if info.bdplus_detected != 0 {
            kind.push("BD+");
        }
        kind.join(", ")
    }

    /// Whether an encrypted disc could be opened.
    fn check_aacs(&self) -> Result<(), String> {
        let Some(info) = (unsafe { (self.api.bd_get_disc_info)(self.bd).as_ref() }) else { return Ok(()) };
        if info.aacs_detected != 0 && info.libaacs_detected == 0 {
            return Err(if AACS.get() == Some(&false) {
                "This disc is encrypted (AACS), and there's no AACS library\nin System32, or at aacs_library in kbluray.conf."
            } else {
                "This disc is encrypted (AACS),\nand the AACS library found wouldn't load."
            }
            .into());
        }
        if info.aacs_detected != 0 && info.aacs_handled == 0 {
            let why = match info.aacs_error_code {
                -6 => "the drive didn't answer",
                _ => "is the AACS library up to date?",
            };
            return Err(format!("This encrypted disc couldn't be opened (AACS error {}):\n{why}", info.aacs_error_code));
        }
        if info.bdplus_detected != 0 && info.bdplus_handled == 0 {
            return Err("This disc uses BD+, which couldn't be handled.".into());
        }
        Ok(())
    }

    /// Why the disc's menus can't run here (BD-J without Java), if they can't.
    fn menus_unplayable(&self) -> Option<String> {
        let info = unsafe { (self.api.bd_get_disc_info)(self.bd).as_ref() }?;
        if info.no_menu_support != 0 {
            return Some("The disc has no menus that can play".into());
        }
        let menus = info.first_play_supported != 0 && info.top_menu_supported != 0;
        if info.bdj_detected == 0 || info.bdj_handled != 0 || menus {
            return None;
        }
        Some(match (info.libjvm_detected, JAVA.get()) {
            (0, Some(Java::TooNew(v))) => format!("The disc's menus need Java {JAVA_NEWEST} or older, and only Java {v} is installed"),
            (0, _) => "The disc's menus need Java, which wasn't found (install it, or set JAVA_HOME)".into(),
            _ => "The disc's menus need Java, which was found but wouldn't start them".into(),
        })
    }

    /// The longest title (the main movie): its number and its playlist's.
    fn main_title(&self) -> Option<(u32, u32)> {
        let count = unsafe { (self.api.bd_get_titles)(self.bd, TITLES_RELEVANT, 0) };
        let about = |i| unsafe {
            let info = (self.api.bd_get_title_info)(self.bd, i, 0);
            let title = info.as_ref()?;
            let about = (title.duration, i, title.playlist);
            (self.api.bd_free_title_info)(info);
            Some(about)
        };
        (0..count).filter_map(about).max_by_key(|&(duration, ..)| duration).map(|(_, i, playlist)| (i, playlist))
    }

    /// Plays `main` (see main_title), with no menus.
    fn select_main_title(&self, main: Option<(u32, u32)>) -> Result<(), String> {
        let (main, _) = main.ok_or("no titles on the disc")?;
        if unsafe { (self.api.bd_select_title)(self.bd, main) } <= 0 {
            return Err(format!("could not play title {main}"));
        }
        Ok(())
    }

    /// Reads stream data; 0 means an event (in `ev`) or nothing to read right now.
    pub fn read_ext(&mut self, buf: &mut [u8], ev: &mut BdEvent) -> i32 {
        unsafe { (self.api.bd_read_ext)(self.bd, buf.as_mut_ptr(), buf.len() as c_int, ev) }
    }

    pub fn next_event(&mut self) -> Option<BdEvent> {
        let mut ev = BdEvent::default();
        (unsafe { (self.api.bd_get_event)(self.bd, &mut ev) } != 0).then_some(ev)
    }

    /// A menu's button sound from sound.bdmv, as 48 kHz stereo samples.
    pub fn sound_effect(&mut self, id: u32) -> Option<Vec<i16>> {
        let mut e = SoundEffect { channels: 0, frames: 0, samples: ptr::null() };
        if unsafe { (self.api.bd_get_sound_effect)(self.bd, id, &mut e) } != 1 || e.samples.is_null() {
            return None;
        }
        let samples = unsafe { std::slice::from_raw_parts(e.samples, e.frames as usize * e.channels as usize) };
        Some(if e.channels == 1 { samples.iter().flat_map(|&s| [s, s]).collect() } else { samples.to_vec() })
    }

    pub fn user_input(&mut self, key: u32) {
        unsafe { (self.api.bd_user_input)(self.bd, -1, key) };
    }

    pub fn mouse_select(&mut self, x: u16, y: u16) {
        unsafe { (self.api.bd_mouse_select)(self.bd, -1, x, y) };
    }

    pub fn skip_still(&mut self) {
        unsafe { (self.api.bd_read_skip_still)(self.bd) };
    }

    /// Where reading is in the current title, in 90 kHz ticks.
    pub fn tell_time(&mut self) -> u64 {
        unsafe { (self.api.bd_tell_time)(self.bd) }
    }

    /// Where the picture on screen is in the title (90 kHz): BD-J menus hear of marks as it gets there.
    pub fn set_presented_time(&mut self, ticks: u64) {
        unsafe { (self.api.bd_set_presented_time)(self.bd, ticks) }
    }

    /// The clip timestamp (90 kHz) of the picture on screen: the disc's presentation time
    /// (PSR 8) follows it instead of the read, seconds ahead.
    pub fn set_scr(&mut self, pts: u64) {
        unsafe { (self.api.bd_set_scr)(self.bd, pts as i64) }
    }

    /// Tells the disc the user paused or played on, as a player's pause does (a BD-J
    /// menu's clock stops); a disc that forbids pausing isn't told.
    pub fn set_paused(&mut self, paused: bool) {
        unsafe { (self.api.bd_set_rate)(self.bd, if paused { 0 } else { 90_000 }) };
    }

    /// Jumps to `tick` (90 kHz) in the current title, unless the disc forbids it there.
    pub fn seek_time(&mut self, tick: u64) {
        unsafe { (self.api.bd_seek_time)(self.bd, tick) };
    }

    /// Jumps to `chapter` (from 0) of the current title, unless the disc forbids it.
    pub fn seek_chapter(&mut self, chapter: u32) {
        unsafe { (self.api.bd_seek_chapter)(self.bd, chapter) };
    }

    /// Picks audio stream `number` (from 1), unless the disc forbids it now.
    pub fn select_audio(&mut self, number: u32) {
        unsafe { (self.api.bd_select_stream)(self.bd, STREAM_AUDIO, number, 1) };
    }

    /// Picks subtitle stream `number` (from 1) and shows it, or hides subtitles.
    pub fn select_subtitles(&mut self, number: u32, on: bool) {
        unsafe { (self.api.bd_select_stream)(self.bd, STREAM_SUBTITLES, number, on as u32) };
    }

    /// `playlist`'s length, chapters and streams. Reading it can make the drive seek.
    pub fn playlist(&mut self, playlist: u32) -> Playlist {
        let info = unsafe { (self.api.bd_get_playlist_info)(self.bd, playlist, 0) };
        let Some(title) = (unsafe { info.as_ref() }) else { return Playlist::default() };
        let clips = unsafe { list(title.clips, title.clip_count) };
        let streams = |clip: &ClipInfo, kind: usize| -> Vec<Stream> {
            let n = clip.stream_counts[kind] as usize;
            (0..n)
                .map(|i| unsafe {
                    let s = &*clip.streams[kind].add(i);
                    Stream { pid: s.pid, coding: s.coding_type, format: s.format, lang: [s.lang[0], s.lang[1], s.lang[2]] }
                })
                .collect()
        };
        let items =
            clips.iter().map(|c| Item { audio: streams(c, AUDIO), subtitles: streams(c, SUBTITLES), hdr: clip_hdr(c), start: c.start_time, in_time: c.in_time, out_time: c.out_time }).collect();
        let chapters = unsafe { list(title.chapters, title.chapter_count) };
        let chapters = chapters.iter().map(|c| c.start).collect();
        let playlist = Playlist { duration: title.duration, chapters, items };
        unsafe { (self.api.bd_free_title_info)(info) };
        playlist
    }
}

/// libbluray's `count` items at `items`, which it leaves NULL when there are none.
unsafe fn list<'a, T>(items: *const T, count: u32) -> &'a [T] {
    if items.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(items, count as usize) } }
}

const STREAM_AUDIO: u32 = 0; // bd_select_stream's stream types
const STREAM_SUBTITLES: u32 = 1;

/// A playlist's length, chapter starts (90 kHz) and each play item's streams.
#[derive(Default)]
pub struct Playlist {
    pub duration: u64,
    pub chapters: Vec<u64>,
    pub items: Vec<Item>,
}

#[derive(Default)]
pub struct Item {
    pub audio: Vec<Stream>,
    pub subtitles: Vec<Stream>,
    pub hdr: bool,     // its video is HDR, and so its menus and subtitles (PQ, BT.2020)
    pub start: u64,    // where it starts in the title (90 kHz)
    pub in_time: u64,  // its clip's timestamps (PTS) it plays from...
    pub out_time: u64, // ...and up to
}

impl Item {
    /// Where the clip timestamp `pts` is in the title (90 kHz); None outside this item.
    pub fn title_time(&self, pts: u64) -> Option<u64> {
        let into = pts.wrapping_sub(self.in_time) & 0x1_FFFF_FFFF; // PTS are 33 bits
        (into <= self.out_time.saturating_sub(self.in_time)).then_some(self.start + into)
    }

    /// The clip timestamp at `title` (90 kHz), title_time's inverse; None outside this item.
    pub fn pts(&self, title: u64) -> Option<u64> {
        let into = title.checked_sub(self.start).filter(|&into| into <= self.out_time.saturating_sub(self.in_time))?;
        Some((self.in_time + into) & 0x1_FFFF_FFFF)
    }
}

fn clip_hdr(clip: &ClipInfo) -> bool {
    clip.stream_counts[VIDEO] > 0 && unsafe { (*clip.streams[VIDEO]).dynamic_range } != 0
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stream {
    pub pid: u16,
    pub coding: u8,
    pub format: u8,
    pub lang: [u8; 3], // ISO 639-2, e.g. "eng"
}

impl Stream {
    pub fn language(&self) -> String {
        String::from_utf8_lossy(&self.lang).into_owned()
    }

    /// "eng, Dolby TrueHD surround"
    pub fn describe_audio(&self) -> String {
        let codec = match self.coding {
            0x03 | 0x04 => "MPEG",
            0x80 => "PCM",
            0x81 => "Dolby Digital",
            0x82 => "DTS",
            0x83 => "Dolby TrueHD",
            0x84 | 0xA1 => "Dolby Digital Plus",
            0x85 | 0xA2 => "DTS-HD",
            0x86 => "DTS-HD Master Audio",
            _ => "",
        };
        let channels = match self.format {
            1 => " mono",
            3 => " stereo",
            6 | 12 => " surround",
            _ => "",
        };
        format!("{}, {codec}{channels}", self.language())
    }
}

impl Drop for Disc {
    fn drop(&mut self) {
        unsafe { (self.api.bd_close)(self.bd) };
    }
}

pub fn event_name(event: u32) -> &'static str {
    const NAMES: [&str; 34] = [
        "NONE", "ERROR", "READ_ERROR", "ENCRYPTED", "ANGLE", "TITLE", "PLAYLIST", "PLAYITEM", "CHAPTER", "PLAYMARK", "END_OF_TITLE", "AUDIO_STREAM", "IG_STREAM", "PG_TEXTST_STREAM",
        "PIP_PG_TEXTST_STREAM", "SECONDARY_AUDIO_STREAM", "SECONDARY_VIDEO_STREAM", "PG_TEXTST", "PIP_PG_TEXTST", "SECONDARY_AUDIO", "SECONDARY_VIDEO", "SECONDARY_VIDEO_SIZE", "PLAYLIST_STOP",
        "DISCONTINUITY", "SEEK", "STILL", "STILL_TIME", "SOUND_EFFECT", "IDLE", "POPUP", "MENU", "STEREOSCOPIC_STATUS", "KEY_INTEREST_TABLE", "UO_MASK_CHANGED",
    ];
    NAMES.get(event as usize).copied().unwrap_or("UNKNOWN")
}

/// The event's param in words, per the meanings documented in bluray.h.
pub fn describe(ev: BdEvent) -> String {
    let p = ev.param;
    let on_off = |on: &str, off: &str| if p != 0 { on.to_string() } else { off.to_string() };
    match ev.event {
        4 => format!("angle #{p}"),
        5 => match p {
            0 => "Top Menu".into(),
            0xffff => "First Play".into(),
            _ => format!("title #{p}"),
        },
        6 => format!("playlist #{p} (.mpls)"),
        7 => format!("play item #{p}"),
        8 => format!("chapter #{p}"),
        9 => format!("playmark #{p} reached"),
        10 | 22 => String::new(),
        11 | 15 | 16 if p == 0xff => "none".into(),
        13 | 14 if p == 0xfff => "none".into(),
        11..=16 => format!("stream #{p}"),
        17..=20 => on_off("enabled", "disabled"),
        21 => {
            if p == 0xf {
                "fullscreen".into()
            } else {
                "PIP".into()
            }
        }
        23 => format!("new timestamp: {}s (45kHz)", p as f64 / 45000.0),
        24 => format!("new media time: {}s (45kHz)", p as f64 / 45000.0),
        25 => on_off("on (paused)", "off"),
        26 => {
            if p == 0 {
                "infinite".into()
            } else {
                format!("{p} seconds")
            }
        }
        27 => format!("effect ID {p}"),
        29 => on_off("available", "not available"),
        30 => on_off("visible", "not visible"),
        31 => on_off("3D", "2D"),
        32 | 33 => format!("bitmask 0x{p:x}"),
        _ => p.to_string(),
    }
}

/// %LOCALAPPDATA%\KBluRay\disc_data\<disc>: where its BD-J menus save.
fn data_dir(name: Option<&str>, disc_id: &[u8; 20]) -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("KBluRay").join("disc_data");
    Some(base.join(disc_folder(name, disc_id)))
}

/// A disc's folder name: its title, made safe, and the start of its ID ("DISC1" twice).
fn disc_folder(label: Option<&str>, disc_id: &[u8; 20]) -> String {
    let label: String = label.unwrap_or("").chars().filter(|c| c.is_alphanumeric() || " _-.".contains(*c)).take(40).collect();
    let label = label.trim_matches(|c| c == '.' || c == ' '); // Windows drops them from a name's end
    let id: String = disc_id[..4].iter().map(|b| format!("{b:02x}")).collect();
    match (label.is_empty(), disc_id.iter().all(|&b| b == 0)) {
        (false, false) => format!("{label}_{id}"),
        (false, true) => label.into(),
        (true, false) => id,
        (true, true) => "unknown".into(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn regions_by_country() {
        for (country, region) in [("US", 1), ("JP", 1), ("TW", 1), ("FJ", 1), ("SE", 2), ("GB", 2), ("AU", 2), ("ZA", 2), ("IL", 2), ("RU", 4), ("UA", 4), ("IN", 4), ("CN", 4), ("001", 1), ("", 1)] {
            assert_eq!(super::region_of(country), region, "{country}");
        }
    }

    use super::*;

    #[test]
    fn each_disc_gets_a_folder_of_its_own() {
        let id = [0x1a, 0x2b, 0x3c, 0x4d, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20];
        assert_eq!(disc_folder(Some("BULLET_TRAIN"), &id), "BULLET_TRAIN_1a2b3c4d");
        assert_eq!(disc_folder(Some("BULLET_TRAIN"), &[0; 20]), "BULLET_TRAIN");
        assert_eq!(disc_folder(Some(r"A:\..\B/C D"), &id), "A..BC D_1a2b3c4d"); // no way out of disc_data
        assert_eq!(disc_folder(Some(" Fjällbacka. "), &id), "Fjällbacka_1a2b3c4d");
        assert_eq!(disc_folder(Some(".."), &[0; 20]), "unknown");
        assert_eq!(disc_folder(None, &id), "1a2b3c4d");
    }

    #[test]
    fn java_versions_from_release_files() {
        let release = |v: &str| format!("IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_VERSION=\"{v}\"\nOS_NAME=\"Windows\"\n");
        assert_eq!(parse_java_version(&release("17.0.21")), Some(17));
        assert_eq!(parse_java_version(&release("25")), Some(25));
        assert_eq!(parse_java_version(&release("1.8.0_392")), Some(8));
        assert_eq!(parse_java_version("JAVA_RUNTIME_VERSION=\"17\""), None, "not JAVA_VERSION");
    }

    #[test]
    fn reads_registry_strings() {
        let windows = registry_string(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "ProductName").expect("every Windows has it");
        assert!(windows.to_string_lossy().starts_with("Windows"), "{windows:?}");
        assert_eq!(registry_string(r"SOFTWARE\KBluRay\no such key", "x"), None);
        assert!(registry_subkeys(r"SOFTWARE\Microsoft").iter().any(|k| k == "Windows NT"));
        assert!(registry_subkeys(r"SOFTWARE\KBluRay\no such key").is_empty());
    }

    #[test]
    fn info_structs_match_bluray_h() {
        assert_eq!(size_of::<StreamInfo>(), 16);
        assert_eq!(size_of::<ClipInfo>(), 104); // indexed as an array, so the size must match
        assert_eq!(std::mem::offset_of!(ClipInfo, streams), 16);
        assert_eq!(std::mem::offset_of!(TitleInfo, clips), 32);
        assert_eq!(std::mem::offset_of!(DiscInfo, first_play), 64);
        assert_eq!(std::mem::offset_of!(DiscInfo, bdj_handled), 95);
        assert_eq!(std::mem::offset_of!(DiscInfo, aacs_error_code), 180);
        assert_eq!(std::mem::offset_of!(DiscInfo, bdplus_handled), 190);
        assert_eq!(std::mem::offset_of!(BdArgbOverlay, argb), 24);
    }
}
