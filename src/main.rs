//! KBluRay: a Blu-ray player with disc menus. libbluray navigates and draws the menus,
//! FFmpeg (through kbdec) decodes, and a Win32 window shows it, timed by the audio.
//!
//! Usage: see USAGE (kbluray --help).

mod audio;
mod bluray;
mod config;
mod decoder;
mod discs;
mod dll;
mod drive;
mod feeder;
mod keys;
mod log;
mod overlay;
mod pgs;
mod rewriter;
mod screenshot;
mod ui;
mod window;

use audio::Audio;
use bluray::*;
use decoder::{Decoder, Frame, Matrix};
use dll::Dll;
use feeder::{Feeder, StreamReader};
use keys::Action;
use overlay::Overlay;
use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};
use window::{Event, Renderer, Window};

/// A frame this late is dropped (unless nothing has been shown for a while)...
const DROP_LATE_US: i64 = 100_000;
/// ...and this far behind the clock re-anchors, rather than catch up.
const RESYNC_US: i64 = 1_000_000;
/// Pictures this far apart, with no sound, are a jump in the timestamps rather than stills.
const STILLS_APART_US: i64 = 30_000_000;
/// No new frame for this long counts as a still: waiting menu changes show.
const STILL_AFTER: Duration = Duration::from_millis(500);
/// A turn of the playback loop this long is logged: keys and the picture waited on it.
const STALL_LOGGED: Duration = Duration::from_millis(300);
/// The next picture this overdue during a read or a decoder restart: playback waits for it (`starved`).
const STARVED_LATE_US: i64 = 20_000;
/// Until two pictures have been seen: 24 fps.
const DEFAULT_FRAME_US: i64 = 41_708;
/// The screen may sleep again once the picture has stood still this long.
const AWAKE_AFTER_LAST_FRAME: Duration = Duration::from_secs(10);
/// New log lines alone redraw at most this often: each redraw is a whole frame.
const LOG_REDRAW: Duration = Duration::from_millis(100);
const VOLUME_STEP: u32 = 10; // percent
/// How long a note on how the disc plays (e.g. without menus) stays up.
const NOTICE_FOR: Duration = Duration::from_secs(8);
/// How long a note (volume, track, position) stays up.
const NOTE_FOR: Duration = Duration::from_secs(2);
/// The info panel marks A/V sync further off than this (seconds): about a frame and a half.
const AV_OFF: f64 = 0.040;
/// The info panel (I) is remade this often while it shows.
const INFO_EVERY: Duration = Duration::from_secs(1);
/// A held disc's line in the drive list when it failed.
const UNREADABLE: &str = "Couldn't be read";
/// The last row under the drives, and the line under "no drive" or an empty drive.
const OPEN_ROW: &str = "Open a disc folder or ISO file...";
const OPEN_HINT: &str = "\nOr click to open a disc folder or ISO file.";
/// While waiting for a disc, the drives are asked this often.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// After a skip, audio waits at most this long for the first new picture.
const AUDIO_HOLD_LIMIT: Duration = Duration::from_secs(3);
/// --dump stops once the disc has sent nothing for this long. Not at a title's end: that may be the intro's.
const DUMP_GIVE_UP: Duration = Duration::from_secs(30);
const USAGE: &str = r"Usage: kbluray [DISC] [OPTIONS]

  DISC           a drive (E:), a disc folder (with BDMV in it) or an .iso file.
                 Without one, the drive's disc plays; with two or more drives,
                 a list comes up.

Options:
  --dump FILE    write the stream the decoder would get to FILE instead of
                 playing, to check it with ffprobe
  --mb N         how much --dump writes, in MB (default 200)
  --raw          --dump without the timestamp rewriting
  -h, --help     show this help

Settings go in kbluray.conf, next to the exe or in %APPDATA%\KBluRay\.
The manual (kbluray.html) lists them.";

fn main() {
    dll::quiet_errors();
    // Before the log starts: it would replace the last run's kbluray.log.
    if let Some(asked) = help_asked(std::env::args().skip(1)) {
        match asked {
            Ok(()) => println!("{USAGE}"),
            Err(option) => {
                eprintln!("Unknown option: {option}\n\n{USAGE}");
                std::process::exit(2);
            }
        }
        return;
    }
    leave_console();
    log::capture();
    eprintln!("[KBLURAY] version {}", env!("CARGO_PKG_VERSION"));
    // A panic on any thread would otherwise freeze the picture without a word.
    std::panic::set_hook(Box::new(|info| {
        let log = log::path().map_or(String::new(), |p| format!("\n\nThe log, for a bug report: {}", p.display()));
        fail(&format!("KBluRay ran into a bug and has to close.\n\n{info}{log}"));
    }));
    let mut disc_path: Option<String> = None;
    let mut dump: Option<PathBuf> = None;
    let mut limit_mb: u64 = 200;
    let mut rewrite = true;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dump" => dump = args.next().map(PathBuf::from),
            "--mb" => limit_mb = args.next().and_then(|v| v.parse().ok()).unwrap_or(limit_mb),
            "--raw" => rewrite = false,
            _ => disc_path = Some(arg),
        }
    }
    let config = config::get();
    if let (None, config::DriveChoice::Only(root)) = (&disc_path, &config.drive) {
        disc_path = Some(root.clone()); // a disc named on the command line wins
    }
    let auto = config.drive == config::DriveChoice::Auto;

    // BD-J's Java: one GC thread and only the quick JIT, unless the user set options
    // (a second collector would make Java exit). Set in ucrtbase.dll's environment,
    // which Java reads and std::env::set_var doesn't reach.
    if std::env::var_os("JAVA_TOOL_OPTIONS").is_none() {
        let set = Dll::system("ucrtbase.dll").and_then(|ucrt| {
            let putenv: unsafe extern "C" fn(*const c_char, *const c_char) -> c_int = unsafe { ucrt.sym("_putenv_s")? };
            unsafe { putenv(c"JAVA_TOOL_OPTIONS".as_ptr(), c"-XX:+UseSerialGC -XX:TieredStopAtLevel=1".as_ptr()) };
            std::mem::forget(ucrt); // unloading it would drop the variable again
            Ok(())
        });
        if let Err(e) = set {
            eprintln!("[JAVA] default options not set: {e}");
        }
    }

    // libbluray finds its BD-J jars by this; trailing \: a folder.
    let jars = dll::unpack().unwrap_or_else(|e| fail(&e));
    dll::set_c_env("LIBBLURAY_CP", &format!("{}\\", jars.display()));
    bluray::find_aacs();
    set_library_log_level(config.log);
    if config.log == config::LogLevel::Debug {
        eprintln!("[KEYS] {}", keys::describe());
    }

    if let Some(path) = dump {
        let disc = disc_path.or_else(|| drive::optical_drives().first().map(|l| format!("{l}:\\"))).unwrap_or_else(|| fail("No Blu-ray drive found"));
        let (_overlay, feeder, reader, _) = open_disc(&disc, rewrite).unwrap_or_else(|e| fail(&e));
        dump_stream(reader, &path, limit_mb);
        feeder.stop();
        log::finish();
        return;
    }

    // This thread only pumps window messages, so playback goes on while it's dragged.
    let (window, surface, events) = Window::open("KBluRay", config.window_size, config.window_position);
    if config.fullscreen {
        window.toggle_fullscreen();
    }
    let chosen = disc_path.as_deref();
    thread::scope(|s| {
        thread::Builder::new()
            .name("play".into())
            .spawn_scoped(s, || {
                let renderer = Renderer::new(surface).unwrap_or_else(|e| fail(&format!("Can't show video: {e}")));
                player(renderer, events, chosen, auto, rewrite)
            })
            .expect("spawn play");
        window.run();
    });
    log::finish();
}

/// log= for FFmpeg's and libbluray's messages.
fn set_library_log_level(level: config::LogLevel) {
    let (ffmpeg, bluray_mask) = match level {
        config::LogLevel::Normal => return,
        config::LogLevel::Quiet => (16, None),          // AV_LOG_ERROR; libbluray only logs errors already
        config::LogLevel::Debug => (40, Some(0x2B840)), // AV_LOG_VERBOSE; DBG_CRIT, BLURAY, HDMV, BDJ, GC (menu pages, buttons and keys) and JNI
    };
    unsafe { av_log_set_level(ffmpeg) };
    // BD_DEBUG_MASK, set by hand, wins.
    if let (Some(mask), None) = (bluray_mask, std::env::var_os("BD_DEBUG_MASK")) {
        unsafe {
            bd_set_debug_mask(mask);
            bd_set_debug_handler(bluray_log);
        }
    }
}

unsafe extern "C" {
    fn av_log_set_level(level: c_int);
    fn bd_set_debug_mask(mask: u32);
    fn bd_set_debug_handler(handler: unsafe extern "C" fn(*const c_char));
}

/// libbluray's debug lines, but those about PSR8: it changes with every picture, which
/// was 80% of a debug log.
unsafe extern "C" fn bluray_log(msg: *const c_char) {
    let msg = unsafe { std::ffi::CStr::from_ptr(msg) }.to_string_lossy();
    if !(msg.contains("psr8 ") || msg.contains("PSR8 ")) {
        eprint!("{msg}");
    }
}

/// Opens the disc and starts reading it; also returns a note on how it plays, if any.
fn open_disc(disc_path: &str, rewrite: bool) -> Result<(Arc<Overlay>, Feeder, StreamReader, Option<String>), String> {
    overlay::set_hdr_white(config::get().hdr_white);
    let overlay = Arc::new(Overlay::with_cache(config::get().cache_seconds));
    let handle = Arc::as_ptr(&overlay) as *mut c_void;
    let (disc, notice) = Disc::open(disc_path, overlay::overlay_proc, overlay::argb_overlay_proc, handle)?;
    let mut log = EventLog::default();
    let (feeder, reader) = feeder::start(disc, rewrite, overlay.clone(), move |ev| log.print(ev));
    Ok((overlay, feeder, reader, notice))
}

/// Plays discs until the window closes: waits for one, plays it, and after a failure waits again.
fn player(mut renderer: Renderer, events: Receiver<Event>, chosen: Option<&str>, auto: bool, rewrite: bool) {
    let mut held: Option<(String, &'static str)> = None; // a disc not played again by itself while it stays in, and why
    let mut chosen = chosen.map(str::to_string);
    loop {
        let Some(path) = wait_for_disc(&mut renderer, &events, chosen.as_deref(), auto, &mut held) else { return };
        if drive::drive_letter(&path).is_none() {
            chosen = Some(path.clone()); // a folder or image picked: Enter plays it again after a stop
        }
        // The drive is this window's while it opens and plays (one_window_per_drive).
        let _claim = match drive::drive_letter(&path).filter(|_| config::get().one_window_per_drive) {
            Some(letter) => match drive::claim(letter) {
                Some(claim) => Some(claim),
                None => continue, // another window took it just now
            },
            None => None,
        };
        // Opening takes a while, so it gets its own thread; the window keeps reacting.
        renderer.set_status("Opening the disc...", true);
        let opening = {
            let path = path.clone();
            thread::Builder::new().name("open".into()).spawn(move || open_disc(&path, rewrite))
        }
        .expect("spawn open");
        let mut open = true;
        while !opening.is_finished() {
            if open {
                let events = idle(&mut renderer, &events, false);
                if events.iter().flatten().any(|e| matches!(e, Event::Key(vk) if keys::action(*vk, false) == Some(Action::Eject))) {
                    eprintln!("[DRIVE] eject ignored: the disc is opening, and libbluray and its AACS library can't be stopped until it has");
                }
                open = events.is_some();
            } else {
                thread::sleep(Duration::from_millis(15)); // closed: hidden, waiting for the open to finish
            }
        }
        let opened = opening.join().unwrap_or_else(|_| fail("opening the disc failed"));
        if !open {
            drop(renderer);
            if let Ok((_overlay, feeder, reader, _)) = opened {
                drop(reader); // unblocks the feeder
                feeder.stop();
                drive::spin_down(&path);
            }
            return;
        }
        let (overlay, feeder, reader, notice) = match opened {
            Ok(opened) => opened,
            Err(e) => {
                eprintln!("[DISC] {}", e.replace('\n', " "));
                renderer.set_status(&e, false);
                held = Some((path, UNREADABLE));
                continue;
            }
        };
        renderer.set_status(notice.as_deref().unwrap_or(""), true);
        let audio = Audio::with_cache(config::get().cache_seconds, audio::output());
        audio.set_volume(config::get().volume);
        let audio_out = audio::start(audio.clone());
        let starting = Instant::now();
        let decoder = decoder::start(reader, audio.clone(), overlay.clone(), config::get().cache_seconds).unwrap_or_else(|e| fail(&e));
        if starting.elapsed() >= STALL_LOGGED {
            eprintln!("[PLAYER] stalled {:.1} s starting the decoder", starting.elapsed().as_secs_f32());
        }
        let ended = play(&mut renderer, &events, &decoder, &feeder, &overlay, &audio, drive::drive_letter(&path).is_some());
        renderer.surface().match_refresh(None); // a screen switched to the film's rate goes back
        // Shut down back to front: decoder threads first, then the feeder closes the disc.
        let shut_down = || {
            audio.close();
            let Decoder { frames, recycle, thread, .. } = decoder;
            drop((frames, recycle));
            feeder.stop();
            let _ = thread.join();
            let _ = audio_out.join();
        };
        if ended == Ended::Closed {
            drop(renderer); // the window goes now; the rest can take a moment
            shut_down();
            // The disc is closed by now; otherwise the drive spins on for its idle timer.
            drive::spin_down(&path);
            return;
        }
        shut_down();
        window::set_cursor_autohide(false);
        window::keep_awake(false);
        renderer.clear();
        // Either stays up while the disc stays in, until Enter or play.
        if ended == Ended::Ejected {
            drive::eject(drive::drive_letter(&path).expect("play only ejects from a drive"));
            held = None; // what the drive says next is what shows
            continue;
        }
        if ended == Ended::Stopped {
            drive::spin_down(&path);
            renderer.set_status("Stopped.\nPress Enter to play the disc again.", false);
            held = Some((path, "Stopped"));
        } else {
            renderer.set_status("The disc stopped playing: it couldn't be read.\nPress L for the log.", false);
            held = Some((path, UNREADABLE));
        }
    }
}

/// Waits for a disc to play: lists two or more drives to pick from (unless drive=auto),
/// or waits for the one. None: the window closed.
fn wait_for_disc(renderer: &mut Renderer, events: &Receiver<Event>, chosen: Option<&str>, auto: bool, held: &mut Option<(String, &'static str)>) -> Option<String> {
    let mut next_look = Instant::now();
    let mut changed = true;
    let mut seen: Vec<Seen> = Vec::new();
    let mut selected = 0;
    let mut touched = false; // the user moved the selection: it stays where they put it
    let mut mouse = None; // Windows also sends moves when only the window changed
    renderer.draw(); // before the first look at the drives, which can take a moment
    loop {
        if Instant::now() >= next_look {
            next_look = Instant::now() + LOOK_EVERY;
            let drives = match chosen.map(|path| (path, drive::drive_letter(path))) {
                None => drive::optical_drives(),
                Some((_, Some(letter))) => vec![letter],
                Some((_, None)) if held.is_some() => vec![], // a folder won't change: why it's held stays up
                Some((path, None)) => return Some(path.to_string()),
            };
            // Drives another KBluRay window plays from aren't offered (one_window_per_drive).
            let all = drives.len();
            let drives: Vec<char> = drives.into_iter().filter(|&l| !config::get().one_window_per_drive || !drive::claimed(l)).collect();
            let taken = all - drives.len();
            seen = drives.into_iter().map(|letter| Seen::look(letter, held)).collect();
            changed = true;
            if seen.is_empty() && taken > 0 {
                renderer.set_choices(None);
                renderer.set_status(&format!("No drives available:\nevery drive is playing in another KBluRay window.{OPEN_HINT}"), false);
            } else if let [one] = seen.as_slice() {
                renderer.set_choices(None);
                if one.playable() {
                    return Some(one.root());
                }
                if let Some((text, busy)) = one.sentence() {
                    renderer.set_status(&format!("{text}{OPEN_HINT}"), busy);
                } // else the failure's message stays up
            } else if seen.is_empty() && chosen.is_none() {
                renderer.set_status("No Blu-ray drive found.\nClick to open a disc folder or ISO file.", false);
            } else if seen.len() >= 2 {
                if let Some(first) = seen.iter().find(|s| auto && s.playable()) {
                    renderer.set_choices(None);
                    return Some(first.root());
                }
                if !touched || selected > seen.len() {
                    selected = seen.iter().position(Seen::playable).unwrap_or(0);
                }
                // Why the held disc is held stays up under the list, until it's out.
                let keep = if held.is_some() { renderer.status().to_string() } else { String::new() };
                renderer.set_status(&keep, false);
                renderer.set_choices(Some(("Choose a drive", drive_rows(&seen), selected)));
            }
        }
        let events = idle(renderer, events, std::mem::take(&mut changed))?;
        if events.iter().any(|e| matches!(e, Event::Key(vk) if keys::action(*vk, false) == Some(Action::Eject))) {
            match seen.get(if seen.len() < 2 { 0 } else { selected }) {
                Some(drive) => drive::eject(drive.letter),
                None => eprintln!("[DRIVE] eject: no drive to eject"),
            }
            next_look = Instant::now();
        }
        let enter = events.iter().any(|e| matches!(e, Event::Key(vk) if keys::is(*vk, Action::MenuEnter) || keys::is(*vk, Action::Pause)));
        if seen.len() < 2 {
            // Enter or play tries the held disc again (one drive, or a folder or image).
            if held.is_some() && enter {
                *held = None;
                next_look = Instant::now();
            } else if enter || events.iter().any(|e| matches!(e, Event::Click(..))) {
                if let Some(path) = pick_disc(renderer) {
                    *held = None;
                    return Some(path);
                }
                changed = true;
            }
            continue;
        }
        let mut pick = false;
        let before = selected;
        for event in events {
            match event {
                Event::Key(vk) => match keys::action(vk, true) {
                    Some(Action::MenuUp) => selected = selected.saturating_sub(1),
                    Some(Action::MenuDown) => selected = (selected + 1).min(seen.len()), // the open row last
                    Some(Action::MenuEnter) => pick = true,
                    _ => {}
                },
                Event::MouseMove(x, y) => {
                    if mouse.replace((x, y)).is_some_and(|was| was != (x, y)) {
                        selected = renderer.choice_at(x, y).unwrap_or(selected);
                    }
                }
                Event::Click(x, y) => {
                    if let Some(row) = renderer.choice_at(x, y) {
                        selected = row;
                        pick = true;
                    }
                }
                _ => {}
            }
        }
        if selected != before {
            touched = true;
            changed = true;
            renderer.set_choices(Some(("Choose a drive", drive_rows(&seen), selected)));
        }
        if pick && selected == seen.len() {
            if let Some(path) = pick_disc(renderer) {
                renderer.set_choices(None);
                return Some(path);
            }
            changed = true;
        } else if pick && seen[selected].blu_ray {
            if seen[selected].held.is_some() {
                *held = None; // chosen again
            }
            renderer.set_choices(None);
            return Some(seen[selected].root());
        }
    }
}

/// The list of two or more drives, and the open row under them.
fn drive_rows(seen: &[Seen]) -> Vec<String> {
    seen.iter().map(Seen::row).chain([OPEN_ROW.to_string()]).collect()
}

/// Asks for an ISO file or a disc folder's index.bdmv; the path to play, None if cancelled.
fn pick_disc(renderer: &Renderer) -> Option<String> {
    let picked = renderer.surface().pick_disc()?;
    eprintln!("[DISC] picked {picked}");
    Some(disc_root(&picked))
}

/// The path to play for a picked file: an ISO as it is, for index.bdmv the folder that
/// holds BDMV.
fn disc_root(picked: &str) -> String {
    let path = Path::new(picked);
    if !path.file_name().is_some_and(|n| n.eq_ignore_ascii_case("index.bdmv")) {
        return picked.to_string();
    }
    let folder = path.parent().unwrap_or(path);
    let root = if folder.file_name().is_some_and(|n| n.eq_ignore_ascii_case("BDMV")) { folder.parent().unwrap_or(folder) } else { folder };
    root.to_string_lossy().into_owned()
}

/// A drive as it is now.
struct Seen {
    letter: char,
    state: drive::State,
    blu_ray: bool,
    held: Option<&'static str>, // why the held disc isn't played again, while it's in
    label: Option<String>,
}

impl Seen {
    /// Asks the drive; forgets `held` once that disc is out.
    fn look(letter: char, held: &mut Option<(String, &'static str)>) -> Seen {
        let root = format!("{letter}:\\");
        let state = drive::state(letter);
        let ready = state == drive::State::Ready;
        let blu_ray = ready && Path::new(&root).join("BDMV").join("index.bdmv").exists();
        let why = held.as_ref().filter(|(path, _)| *path == root).map(|&(_, why)| why);
        if why.is_some() && !blu_ray {
            *held = None;
        }
        Seen { letter, state, blu_ray, held: why.filter(|_| blu_ray), label: ready.then(|| drive::label(letter)).flatten() }
    }

    fn root(&self) -> String {
        format!("{}:\\", self.letter)
    }

    fn playable(&self) -> bool {
        self.blu_ray && self.held.is_none()
    }

    /// What to say about the only drive, and whether something's under way (None: held).
    fn sentence(&self) -> Option<(String, bool)> {
        Some(match &self.state {
            _ if self.held.is_some() => return None,
            drive::State::Ready => ("This disc isn't a Blu-ray.".into(), false),
            drive::State::NoDisc => ("Insert a Blu-ray.".into(), false),
            drive::State::TrayOpen => ("Insert a Blu-ray and close the tray.".into(), false),
            drive::State::Loading => ("Loading the disc...".into(), true),
            drive::State::Other(_) if !Path::new(&self.root()).exists() => (format!("Drive {}: doesn't exist.", self.letter), false),
            drive::State::Other(e) => (format!("The drive isn't ready ({e})."), false),
        })
    }

    /// Its line in the list of drives.
    fn row(&self) -> String {
        let what = match &self.state {
            _ if let Some(why) = self.held => why.to_string(),
            _ if self.blu_ray => "Blu-ray".into(),
            drive::State::Ready => "Not a Blu-ray".into(),
            drive::State::NoDisc => "Empty".into(),
            drive::State::TrayOpen => "Tray open".into(),
            drive::State::Loading => "Loading...".into(),
            drive::State::Other(e) => format!("Not ready ({e})"),
        };
        match &self.label {
            Some(label) => format!("{}:  {label} - {what}", self.letter),
            None => format!("{}:  {what}", self.letter),
        }
    }
}

/// One step with no disc playing; returns the events not handled here, None once closed.
fn idle(renderer: &mut Renderer, events: &Receiver<Event>, mut redraw: bool) -> Option<Vec<Event>> {
    let first = match events.recv_timeout(Duration::from_millis(15)) {
        Ok(event) => Some(event),
        Err(RecvTimeoutError::Timeout) => None,
        Err(RecvTimeoutError::Disconnected) => return None,
    };
    let mut rest = Vec::new();
    for event in first.into_iter().chain(events.try_iter()) {
        match event {
            Event::Close => return None,
            Event::Key(vk) if keys::action(vk, false) == Some(Action::Quit) => return None,
            Event::Key(vk) if keys::action(vk, false) == Some(Action::Log) => renderer.toggle_log(),
            Event::Key(vk) if keys::action(vk, false) == Some(Action::Keys) => renderer.keys_key(vk & keys::DOUBLE != 0),
            Event::Wheel(delta) if renderer.log_shown() => renderer.scroll_log(delta),
            Event::Paint => {}
            event => rest.push(event),
        }
        redraw = true;
    }
    if redraw || renderer.busy() || renderer.log_shown() {
        renderer.draw();
    }
    Some(rest)
}

/// `Some(Ok)` for --help (-h, /?), `Some(Err(option))` for an option we don't know.
fn help_asked(mut args: impl Iterator<Item = String>) -> Option<Result<(), String>> {
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dump" | "--mb" => _ = args.next(), // their value may start with '-'
            "--raw" => {}
            "--help" | "-h" | "/?" => return Some(Ok(())),
            _ if arg.starts_with('-') => return Some(Err(arg)),
            _ => {}
        }
    }
    None
}

/// Lets go of the terminal kbluray was run from, so that closing it doesn't close the player.
/// Before Windows 11 24H2, it also closes the console Windows opens for a start from Explorer.
fn leave_console() {
    const FILE_TYPE_CHAR: u32 = 2;
    unsafe extern "system" {
        fn GetStdHandle(id: u32) -> *mut c_void;
        fn SetStdHandle(id: u32, handle: *mut c_void) -> i32;
        fn GetFileType(file: *mut c_void) -> u32;
        fn FreeConsole() -> i32;
    }
    unsafe {
        // The console's handles go with it: the log mustn't write to them. Redirects stay.
        for id in [-10i32, -11, -12].map(|id| id as u32) {
            if GetFileType(GetStdHandle(id)) == FILE_TYPE_CHAR {
                SetStdHandle(id, std::ptr::null_mut());
            }
        }
        FreeConsole();
    }
}

/// Reports a fatal error (in a message box: there's no console) and exits.
fn fail(message: &str) -> ! {
    eprintln!("{message}");
    window::error_box("KBluRay", message);
    log::finish();
    std::process::exit(1);
}

/// How playing a disc ended.
#[derive(PartialEq)]
enum Ended {
    Closed,
    Stopped,    // the stop key
    Ejected,    // the eject key
    Unreadable, // ejected, or reads failed
}

/// Shows frames as their time comes, until the window closes, the user stops or the disc does.
fn play(renderer: &mut Renderer, events: &Receiver<Event>, decoder: &Decoder, feeder: &Feeder, overlay: &Overlay, audio: &Audio, from_drive: bool) -> Ended {
    let mut current: Option<Frame> = None;
    let mut pending: Option<Frame> = None;
    let mut clock: Option<(Instant, i64)> = None; // without audio: a wall time and the pts shown then
    let mut overlay_revision = overlay.revision();
    let mut last_shown = Instant::now();
    let mut stats = Stats::new();
    let mut redraw = true;
    let notice_until = Instant::now() + NOTICE_FOR;
    let mut next_event = None;
    let mut awake = false;
    let mut audio_released_generation = 0;
    let mut skip: Option<(u64, Instant)> = None; // generation, seen at
    let mut paused = false;
    let mut paused_skip: Option<u64> = None; // the generation before it, until its first picture shows
    let mut note_until = None; // when the note goes (back to "Paused" while paused)
    let mut film_ended = false; // "The film has ended." is up (see Feeder::film_ended)
    let mut log_revision = log::revision();
    let mut last_draw = Instant::now();
    let mut info_made: Option<Instant> = None; // None: the info panel is off
    // Since when picture and sound wait for a slow read, as a player rebuffers.
    let mut starved: Option<Instant> = None;
    let mut frame_us = DEFAULT_FRAME_US; // between the last two pictures
    let mut audio_from: Option<i64> = None; // after a wait: the held sound's time, when it carries on
    let mut last_read_seen = Instant::now();
    let audio_delay_us = config::get().audio_delay_ms * 1000;
    let mut matched_rates: Option<&[u32]> = None;
    let mut muted: Option<u32> = None; // the volume to go back to

    loop {
        let turn = Instant::now();
        let (mut uploading, mut drawing) = (Duration::ZERO, Duration::ZERO);
        // refresh_rate=match: the screen at the film's rate while fullscreen.
        let want = (config::get().match_refresh && window::fullscreen() && current.is_some()).then(|| window::refresh_rates(frame_us));
        if want != matched_rates {
            renderer.surface().match_refresh(want.map(|_| frame_us));
            matched_rates = want;
        }
        let mut wait = Duration::from_millis(10);
        let mut pause_to = None;
        let mut note = None;
        for event in next_event.take().into_iter().chain(events.try_iter()) {
            let on_video = |x, y| {
                let f = current.as_ref()?;
                let (menu_w, menu_h) = overlay.menu_size();
                renderer.surface().to_video(x, y, f.display_width, f.height, menu_w, menu_h)
            };
            match event {
                Event::Close => {
                    eprintln!("[INPUT] window closed");
                    return Ended::Closed;
                }
                Event::Paint => redraw = true,
                Event::Wheel(delta) => {
                    if renderer.log_shown() {
                        renderer.scroll_log(delta);
                        redraw = true;
                    }
                }
                // Paused, the disc may put up its own playback bar: the pause key still plays on.
                Event::Key(vk) => match keys::action(vk, overlay.menu_shown())
                    .or_else(|| (paused && keys::action(vk, false) == Some(Action::Pause)).then_some(Action::Pause))
                    .inspect(|a| eprintln!("[INPUT] {}", a.name()))
                {
                    Some(Action::Log) => {
                        renderer.toggle_log();
                        redraw = true;
                    }
                    Some(Action::Keys) => {
                        renderer.keys_key(vk & keys::DOUBLE != 0);
                        redraw = true;
                    }
                    Some(Action::Info) => {
                        info_made = if info_made.is_some() { None } else { Some(Instant::now() - INFO_EVERY) };
                        renderer.set_info("");
                        redraw = true;
                    }
                    Some(Action::Screenshot) => {
                        let shot = renderer.screenshot().ok_or("no picture yet".to_string()).and_then(|shot| Ok((screenshot::next_path()?, shot)));
                        note = Some(match shot {
                            Ok((path, (pixels, w, h))) => {
                                let name = path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
                                // Encoding a 4K JPEG takes a moment: not on this thread, which shows the film.
                                thread::spawn(move || match screenshot::save(&path, &pixels, w, h) {
                                    Ok(()) => eprintln!("[SHOT] {} ({w}x{h})", path.display()),
                                    Err(e) => eprintln!("[SHOT] {} not saved: {e}", path.display()),
                                });
                                format!("Screenshot {name}")
                            }
                            Err(e) => {
                                eprintln!("[SHOT] not taken: {e}");
                                "Screenshot not taken: see the log (L)".into()
                            }
                        });
                    }
                    Some(up @ (Action::VolumeUp | Action::VolumeDown)) => {
                        let volume = muted.take().unwrap_or_else(|| audio.volume());
                        let step = keys::value(vk, overlay.menu_shown()).unwrap_or(VOLUME_STEP);
                        let volume = if up == Action::VolumeUp { volume + step } else { volume.saturating_sub(step) };
                        audio.set_volume(volume);
                        note = Some(format!("Volume {}%", audio.volume()));
                    }
                    Some(back @ (Action::SkipBack | Action::SkipForward)) => {
                        let seconds = keys::value(vk, overlay.menu_shown()).map_or(config::get().skip_seconds, i64::from);
                        feeder.skip(if back == Action::SkipBack { -seconds } else { seconds }, shown_after_skip(&current, decoder));
                        if paused {
                            paused_skip.get_or_insert(decoder.generation.load(Relaxed));
                        }
                    }
                    Some(prev @ (Action::PrevChapter | Action::NextChapter)) => {
                        feeder.chapter(if prev == Action::PrevChapter { -1 } else { 1 }, shown_after_skip(&current, decoder));
                        if paused {
                            paused_skip.get_or_insert(decoder.generation.load(Relaxed));
                        }
                    }
                    Some(Action::Mute) => {
                        match muted.take() {
                            Some(volume) => audio.set_volume(volume),
                            None => {
                                muted = Some(audio.volume());
                                audio.set_volume(0);
                            }
                        }
                        note = Some(if muted.is_some() { "Muted".into() } else { format!("Volume {}%", audio.volume()) });
                    }
                    Some(Action::Stop) => return Ended::Stopped,
                    Some(Action::Eject) if from_drive => return Ended::Ejected,
                    Some(Action::Eject) => eprintln!("[DRIVE] eject: playing an image or a folder, not a drive"),
                    Some(Action::Quit) => return Ended::Closed,
                    Some(Action::Pause) => pause_to = Some(!paused),
                    Some(Action::NextAudio) => feeder.next_audio(),
                    Some(Action::NextSubtitles) => feeder.next_subtitles(),
                    Some(action) => {
                        if let Some(key) = disc_key(action) {
                            feeder.send_key(key);
                            if paused {
                                paused_skip.get_or_insert(decoder.generation.load(Relaxed)); // it may jump, as a skip does
                            }
                        }
                    }
                    None => match keys::on_second_press(vk, overlay.menu_shown()) {
                        Some(action) => note = Some(format!("Press {} again to {}", keys::label(vk), action.name().replace('_', " "))),
                        None => eprintln!("[INPUT] key 0x{vk:02X}: nothing to do {}", if overlay.menu_shown() { "in a menu" } else { "here" }),
                    },
                },
                Event::MouseMove(x, y) if config::get().mouse_menus && !overlay.bdj() => {
                    if let Some((dx, dy)) = on_video(x, y) {
                        feeder.mouse_move(dx, dy);
                    }
                }
                Event::Click(x, y) if config::get().mouse_menus && !overlay.bdj() => {
                    if let Some((dx, dy)) = on_video(x, y) {
                        eprintln!("[INPUT] click at {dx},{dy}");
                        feeder.send_key(KEY_MOUSE_ACTIVATE);
                        if paused {
                            paused_skip.get_or_insert(decoder.generation.load(Relaxed));
                        }
                    }
                }
                Event::MouseMove(..) | Event::Click(..) => {}
            }
        }

        while let Some(samples) = feeder.sound_effect() {
            audio.play_effect(samples);
        }
        let disc_pause = feeder.disc_pause();
        if let Some(on) = disc_pause.or(pause_to).filter(|&on| on != paused) {
            eprintln!("[PLAYER] {}{}", if on { "paused" } else { "playing" }, if disc_pause.is_some() { " (the disc asked)" } else { "" });
            if disc_pause.is_none() {
                feeder.set_paused(on);
            }
            paused = on;
            paused_skip = None;
            audio.set_paused(on || starved.is_some() || audio_from.is_some()); // reading stops once the queues are full
            clock = None; // the wall clock picks up from the next frame
            renderer.set_note(if on { "Paused" } else { "" });
            note_until = None;
            redraw = true;
        }
        if let Some(text) = note.or_else(|| feeder.note()) {
            eprintln!("[NOTE] {text}");
            renderer.set_note(&text);
            note_until = Some(Instant::now() + NOTE_FOR);
            redraw = true;
        }
        if note_until.is_some_and(|t| Instant::now() >= t) {
            renderer.set_note(if paused { "Paused" } else { "" });
            note_until = None;
            redraw = true;
        }

        // Frames from before a skip are dropped, not shown.
        let generation = decoder.generation.load(Relaxed);
        if let Some(stale) = pending.take_if(|f| f.generation < generation) {
            let _ = decoder.recycle.send(stale.data);
        }
        if pending.is_none() {
            match decoder.frames.try_recv() {
                Ok(frame) if frame.generation < generation => {
                    let _ = decoder.recycle.send(frame.data);
                    wait = Duration::ZERO;
                }
                Ok(frame) => pending = Some(frame),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    eprintln!("[VIDEO] decoder stopped");
                    return Ended::Unreadable;
                }
            }
        }

        // After a skip the audio waits for the first new picture (see Audio::flush).
        if generation > audio_released_generation {
            if audio_from.take().is_some() {
                audio.set_paused(paused); // the held sound is gone with the skip
            }
            let since = match skip {
                Some((g, since)) if g == generation => since,
                _ => {
                    // The feeder just jumped: what's queued goes, which frees a waiting demux thread.
                    audio.flush_before(generation);
                    skip.insert((generation, Instant::now())).1
                }
            };
            let first = pending.as_ref().filter(|f| f.generation == generation);
            if first.is_some() || since.elapsed() >= AUDIO_HOLD_LIMIT {
                audio.start_at(first.and_then(|f| f.pts_us)); // None: no picture coming, play it all
                audio_released_generation = generation;
            }
        }

        // A track change: its sound starts at the picture on screen, as after a skip.
        if audio.take_switched() {
            if audio_from.take().is_some() {
                audio.set_paused(paused); // the held sound is gone with the old track
            }
            audio.start_at(current.as_ref().and_then(|f| f.pts_us));
            skip = Some((audio_released_generation, Instant::now()));
        }

        // The next picture is due and the feeder is waiting on the disc, or the decoder is
        // starting over after a jump (what a read hides on a disc shows from an SSD): hold everything.
        if !paused && starved.is_none() && pending.is_none() && (feeder.reading() || decoder.picture_coming()) {
            let now_us = audio.clock_for(current.as_ref().map_or(0, |f| f.segment)).map(|c| c + audio_delay_us).or_else(|| clock.map(|(at, pts)| pts + at.elapsed().as_micros() as i64));
            let due_us = current.as_ref().and_then(|f| f.pts_us).map(|pts| pts + frame_us);
            if let (Some(now_us), Some(due_us)) = (now_us, due_us)
                && now_us > due_us + STARVED_LATE_US
            {
                starved = Some(Instant::now());
                last_read_seen = Instant::now();
                audio.set_paused(true);
            }
        }
        if starved.is_some() && feeder.reading() {
            last_read_seen = Instant::now();
        }
        // The read ended and still no picture: a still or the end, not the disc.
        if starved.is_some() && pending.is_none() && last_read_seen.elapsed() >= STILL_AFTER {
            starved = None;
            audio.set_paused(paused);
        }
        if let Some(since) = starved.filter(|_| pending.is_some()) {
            starved = None;
            clock = None; // the wall clock picks up from this frame
            // The sound ran on a little before it was held: it resumes when the pictures catch up.
            audio_from = audio.clock();
            if audio_from.is_none() {
                audio.set_paused(paused);
            }
            if since.elapsed() >= Duration::from_millis(200) {
                eprintln!("[VIDEO] waited {:.1} s for the disc", since.elapsed().as_secs_f32());
            }
        }
        if let (Some(from), Some((at, pts))) = (audio_from, clock)
            && pts + at.elapsed().as_micros() as i64 >= from
        {
            audio_from = None;
            audio.set_paused(paused);
        }

        let now = Instant::now();
        if !renderer.status().is_empty() && now >= notice_until && !film_ended {
            renderer.set_status("", true);
            redraw = true;
        }
        if feeder.film_ended() != film_ended {
            film_ended = !film_ended;
            renderer.set_status(if film_ended { "The film has ended." } else { "" }, false);
            redraw = true;
        }
        // Paused, a skip still shows where it went, as a standalone player does, and stays paused.
        if let Some(frame) = pending.as_ref().filter(|f| !paused || paused_skip.is_some_and(|g| f.generation > g)) {
            // A new playlist starts a timeline of its own: its first frames aren't late for the seek.
            if current.as_ref().is_some_and(|c| c.segment != frame.segment) {
                clock = None;
                if audio_from.take().is_some() {
                    audio.set_paused(paused); // a new playlist's audio starts with its picture
                }
            }
            let late = match (frame.pts_us, audio.clock_for(frame.segment).map(|c| c + audio_delay_us).filter(|_| audio_from.is_none())) {
                _ if paused => 0, // a skip's first picture (see paused_skip): now
                (None, _) => 0,   // no timestamp: show it right away
                (Some(pts), Some(audio_pts)) => {
                    clock = None; // re-anchor the wall clock if audio stops
                    stats.audio_clock = true;
                    stats.on_audio = true;
                    audio_pts - pts
                }
                (Some(pts), None) => {
                    stats.on_audio = false;
                    let (start, start_pts) = *clock.get_or_insert((now, pts));
                    let late = now.duration_since(start).as_micros() as i64 - (pts - start_pts);
                    // Far behind, or far ahead: a jump in the timestamps. Ahead by less is
                    // stills spaced out in time (with no sound to time them): they wait.
                    if !(-STILLS_APART_US..=RESYNC_US).contains(&late) {
                        clock = Some((now, pts));
                        0
                    } else {
                        late
                    }
                }
            };
            if late >= 0 {
                let frame = pending.take().unwrap();
                if late > DROP_LATE_US && last_shown.elapsed() < Duration::from_millis(250) {
                    stats.dropped += 1;
                    let _ = decoder.recycle.send(frame.data);
                } else {
                    let upload = Instant::now();
                    renderer.set_frame(&frame);
                    uploading = upload.elapsed();
                    paused_skip = None;
                    audio.release(frame.segment, frame.pts_us); // a new playlist's first picture
                    // Just after a skip the audio comes later: the wall clock until it does.
                    if let Some((g, since)) = skip {
                        if g == audio_released_generation && since.elapsed() < AUDIO_HOLD_LIMIT && audio.clock().is_none() {
                            audio.start_at(frame.pts_us);
                        } else {
                            skip = None;
                        }
                    }
                    if let (Some(new), Some(old)) = (frame.pts_us, current.as_ref().and_then(|c| c.pts_us)) {
                        frame_us = Some(new - old).filter(|d| (1..200_000).contains(d)).unwrap_or(frame_us);
                    }
                    if let Some(old) = current.replace(frame) {
                        let _ = decoder.recycle.send(old.data);
                    }
                    stats.shown += 1;
                    stats.late_us.push(late);
                    if stats.recent_us.len() == 24 {
                        stats.recent_us.pop_front();
                    }
                    stats.recent_us.push_back(late);
                    last_shown = now;
                    redraw = true;
                }
                wait = Duration::ZERO;
            } else {
                wait = wait.min(Duration::from_micros(-late as u64));
            }
        }

        // A new playlist's audio waits for its first picture, unless none is coming.
        if !paused && starved.is_none() && pending.is_none() && last_shown.elapsed() >= STILL_AFTER && !decoder.picture_coming() {
            audio.release_all();
            clock = None; // a still: the stream's timestamps ran on without its time
        }

        // Waiting on the disc, or for a paused jump's first picture, isn't a still: menu changes wait for their pictures.
        let jumping = paused_skip.is_some_and(|g| decoder.generation.load(Relaxed) > g);
        let shown_pts = current.as_ref().and_then(|f| f.pts_us).filter(|_| starved.is_some() || jumping || last_shown.elapsed() < STILL_AFTER);
        overlay.set_picture(current.as_ref().and_then(|f| f.pts_us));
        overlay.advance(shown_pts);
        overlay.advance_subtitles(current.as_ref().and_then(|f| f.pts_us), current.as_ref().is_some_and(|f| f.pq));
        if overlay.revision() != overlay_revision {
            overlay_revision = overlay.revision();
            for plane in [overlay::PLANE_PG, overlay::PLANE_IG] {
                overlay.with_shown(plane, |pixels| renderer.set_overlay(plane, pixels));
            }
            redraw = true; // menu changed, e.g. during a still with no new frames
        }
        redraw |= current.is_none(); // the spinner turns until there's a picture
        // New log lines, e.g. during a still.
        redraw |= renderer.log_shown() && log::revision() != log_revision && last_draw.elapsed() >= LOG_REDRAW;
        let mouse_menu = overlay.menu_shown() && config::get().mouse_menus && !overlay.bdj();
        window::set_cursor_autohide(current.is_some() && !mouse_menu);
        // Watching: no screen saver or sleep while frames are coming (menus' loops too).
        let playing = current.is_some() && last_shown.elapsed() < AWAKE_AFTER_LAST_FRAME;
        if playing != awake {
            window::keep_awake(playing);
            awake = playing;
        }
        if redraw {
            log_revision = log::revision();
            let draw = Instant::now();
            renderer.draw();
            drawing = draw.elapsed();
            last_draw = Instant::now();
            redraw = false;
        }
        if turn.elapsed() >= STALL_LOGGED {
            let s = |d: Duration| d.as_secs_f32();
            eprintln!("[PLAYER] stalled {:.1} s (uploading the frame {:.1} s, drawing {:.1} s)", s(turn.elapsed()), s(uploading), s(drawing));
        }
        stats.report(current.as_ref());
        if info_made.is_some_and(|t| t.elapsed() >= INFO_EVERY) {
            let position = feeder.position(current.as_ref().and_then(|f| f.pts_us));
            renderer.set_info(&info_text(&position, &decoder.info.lock().unwrap(), &feeder.track(), current.as_ref(), &stats, &renderer.scaling()));
            info_made = Some(Instant::now());
            redraw = true;
        }
        if !wait.is_zero() {
            match events.recv_timeout(wait) {
                Ok(event) => next_event = Some(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ended::Closed, // the window is gone
            }
        }
    }
}

/// An action's Blu-ray remote key, for those the disc gets.
/// The picture on screen for a skip or chapter key, unless it's from before the last skip
/// (the feeder then counts from that skip's target, see feeder::skip_from).
fn shown_after_skip(current: &Option<Frame>, decoder: &Decoder) -> Option<i64> {
    current.as_ref().filter(|f| f.generation == decoder.generation.load(Relaxed)).and_then(|f| f.pts_us)
}

fn disc_key(action: Action) -> Option<u32> {
    Some(match action {
        Action::MenuUp => KEY_UP,
        Action::MenuDown => KEY_DOWN,
        Action::MenuLeft => KEY_LEFT,
        Action::MenuRight => KEY_RIGHT,
        Action::MenuEnter => KEY_ENTER,
        Action::PopupMenu => KEY_POPUP,
        Action::TopMenu => KEY_ROOT_MENU,
        Action::Red => KEY_RED,
        Action::Green => KEY_RED + 1,
        Action::Yellow => KEY_RED + 2,
        Action::Blue => KEY_RED + 3,
        _ => return None,
    })
}

/// The info panel's text for ui::info: "# " the time, "! " the health line (tab between
/// its parts, "*" before one that's off), then "Label  value" rows (no label: same again).
fn info_text(position: &str, info: &decoder::Info, track: &str, frame: Option<&Frame>, stats: &Stats, scaling: &str) -> String {
    let rate = |kbps: u32| if kbps >= 1000 { format!("{:.1} Mb/s", kbps as f32 / 1000.0) } else { format!("{kbps} kb/s") };
    let mut lines = Vec::new();
    if !position.is_empty() {
        lines.push(format!("# {position}"));
    }
    let mut health = Vec::new();
    if let (Some(_), Some((fps, dropped))) = (frame, stats.last) {
        health.push(format!("{fps:.2} fps"));
        health.push(format!("{}{dropped} dropped", if dropped > 0 { "*" } else { "" }));
    }
    if frame.is_some() && !stats.recent_us.is_empty() {
        let mut recent: Vec<i64> = stats.recent_us.iter().copied().collect();
        recent.sort_unstable();
        let late = recent[recent.len() / 2] as f64 / 1e6; // seconds, + when video is after audio
        health.push(match stats.on_audio {
            true => format!("{}A/V {late:+.3} s", if late.abs() > AV_OFF { "*" } else { "" }),
            false => "A/V: no audio".into(),
        });
    }
    if !health.is_empty() {
        lines.push(format!("! {}", health.join("\t")));
    }
    if let Some(f) = frame {
        let shape = if f.display_width != f.width { format!(" (shown {}x{})", f.display_width, f.height) } else { String::new() };
        lines.push(format!("Video  {} · {}x{}{shape} · {}", f.codec, f.width, f.height, rate(info.video_kbps)));
        let matrix = match f.matrix {
            Matrix::Bt601 => "BT.601",
            Matrix::Bt709 => "BT.709",
            Matrix::Bt2020 => "BT.2020",
        };
        let (nits, from) = window::video_peak(f.scene_nits, f.content_nits);
        lines.push(match f.pq {
            true => format!("  {} · tone-mapped to SDR from {nits} nits ({from})", if f.scene_nits.is_some() { "HDR10+" } else { "HDR10" }),
            false => format!("  SDR · {matrix}"),
        });
        let fields = match f.interlaced {
            1 | 2 if config::get().deinterlace => " · interlaced, deinterlaced",
            1 | 2 => " · interlaced, shown as it is",
            _ => "",
        };
        lines.push(format!("  {}{fields}", if f.gpu { format!("GPU ({:?})", f.layout) } else { "software".into() }));
    }
    let track = track.strip_prefix("Audio ").unwrap_or(track).replace(", ", " · "); // "1/3: eng, Dolby Digital ..."
    lines.push(format!("Audio  {} · {}", if track.is_empty() { "none" } else { &track }, rate(info.audio_kbps)));
    if !info.audio.is_empty() {
        lines.push(format!("  {}{}", info.audio.replace(", ", " · "), info.audio_mixed.as_ref().map_or(String::new(), |to| format!(" · mixed to {to}"))));
    }
    if !scaling.is_empty() {
        lines.push(format!("Screen  {}", scaling.replace(", ", " · ")));
    }
    lines.join("\n")
}

/// Frame-rate readout every 5 seconds, to see whether presentation keeps up.
struct Stats {
    last: Option<(f64, u32)>, // for the info panel: fps and frames dropped, the last 5 s
    since: Instant,
    shown: u32,
    dropped: u32,
    audio_clock: bool,
    on_audio: bool,           // the last frame was timed by the audio clock
    late_us: Vec<i64>,        // per shown frame: the A/V offset when on audio
    recent_us: VecDeque<i64>, // the last 24 (~1 s), for the info panel
}

impl Stats {
    fn new() -> Stats {
        Stats { last: None, since: Instant::now(), shown: 0, dropped: 0, audio_clock: false, on_audio: false, late_us: Vec::new(), recent_us: VecDeque::new() }
    }

    fn report(&mut self, frame: Option<&Frame>) {
        let elapsed = self.since.elapsed().as_secs_f64();
        if elapsed < 5.0 {
            return;
        }
        if let Some(f) = frame {
            let fps = self.shown as f64 / elapsed;
            self.late_us.sort_unstable();
            let median = self.late_us.get(self.late_us.len() / 2).copied().unwrap_or(0) / 1000;
            let max = self.late_us.last().copied().unwrap_or(0) / 1000;
            let clock = if self.audio_clock { "audio" } else { "wall" };
            eprintln!(
                "[VIDEO] {fps:.2} fps shown, {} dropped, {}x{} {:?}{}, {clock} clock, late median {median} ms max {max} ms",
                self.dropped,
                f.width,
                f.height,
                f.layout,
                if f.pq { " HDR" } else { "" }
            );
            self.last = Some((fps, self.dropped));
        }
        let (last, recent_us) = (self.last, std::mem::take(&mut self.recent_us));
        *self = Stats { last, on_audio: self.on_audio, recent_us, ..Stats::new() };
    }
}

fn dump_stream(mut reader: StreamReader, path: &Path, limit_mb: u64) {
    let mut out = BufWriter::new(File::create(path).unwrap_or_else(|e| fail(&format!("{}: {e}", path.display()))));
    let limit = limit_mb << 20;
    let mut total = 0u64;
    let mut buf = vec![0u8; 1 << 16];
    while total < limit {
        let Some(n) = reader.read_within(&mut buf, DUMP_GIVE_UP) else {
            eprintln!("[DUMP] nothing more from the disc for {} s (its end, or a menu waiting for a key): stopping", DUMP_GIVE_UP.as_secs());
            break;
        };
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).expect("write dump file");
        total += n as u64;
    }
    eprintln!("wrote {} MB", total >> 20);
    // dropping `reader` here unblocks the feeder if it's waiting on a full queue
}

/// Logs libbluray events; menu, pop-up and still states only when they change.
#[derive(Default)]
struct EventLog {
    menu: Option<u32>,
    popup: Option<u32>,
    still: Option<u32>,
    ended: bool, // libbluray repeats END_OF_TITLE on every read
}

impl EventLog {
    fn print(&mut self, ev: BdEvent) {
        let desc = describe(ev);
        if ev.event != EVENT_STILL_TIME {
            self.still = None;
        }
        let changed = |last: &mut Option<u32>| last.replace(ev.param) != Some(ev.param);
        match ev.event {
            EVENT_NONE | EVENT_IDLE => {}
            EVENT_MENU => {
                if changed(&mut self.menu) {
                    eprintln!("[MENU] {desc}");
                }
            }
            EVENT_POPUP => {
                if changed(&mut self.popup) {
                    eprintln!("[POPUP] {desc}");
                }
            }
            EVENT_STILL_TIME => {
                if changed(&mut self.still) {
                    eprintln!("[STILL_TIME] {desc}");
                }
            }
            EVENT_TITLE | EVENT_PLAYLIST => {
                self.ended = false;
                eprintln!("[TRANSITION] {} -> {desc}", event_name(ev.event))
            }
            EVENT_END_OF_TITLE => {
                if !std::mem::replace(&mut self.ended, true) {
                    eprintln!("[END_OF_TITLE]")
                }
            }
            EVENT_ERROR | EVENT_READ_ERROR | EVENT_ENCRYPTED => {
                eprintln!("[ERROR] {}: {desc}", event_name(ev.event))
            }
            _ => eprintln!("[{}] {desc}", event_name(ev.event)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{disc_root, help_asked};

    #[test]
    fn help_and_unknown_options() {
        let ask = |args: &[&str]| help_asked(args.iter().map(|a| a.to_string()));
        assert_eq!(ask(&["E:"]), None);
        assert_eq!(ask(&["E:", "--dump", "-out.ts", "--mb", "5", "--raw"]), None);
        assert_eq!(ask(&["--help"]), Some(Ok(())));
        assert_eq!(ask(&["/?"]), Some(Ok(())));
        assert_eq!(ask(&["E:", "--dump", "x.ts", "--bogus"]), Some(Err("--bogus".into())));
    }

    #[test]
    fn picked_files_play_from_their_disc() {
        assert_eq!(disc_root(r"D:\Films\Sintel.iso"), r"D:\Films\Sintel.iso");
        assert_eq!(disc_root(r"D:\Films\Sintel\BDMV\index.bdmv"), r"D:\Films\Sintel");
        assert_eq!(disc_root(r"E:\BDMV\INDEX.BDMV"), r"E:\", "a disc in a drive");
        assert_eq!(disc_root(r"D:\Odd\index.bdmv"), r"D:\Odd", "no BDMV above: its own folder");
    }
}
