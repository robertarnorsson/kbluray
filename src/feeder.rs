//! The "bd-feeder" thread, the disc's only user: applies input, handles libbluray's
//! events, reads with bd_read_ext() (bd_read() fails in First Play) and queues the
//! rewritten stream for the decoder.

use crate::bluray::*;
use crate::overlay::Overlay;
use crate::rewriter::{MenuTime, TimestampRewriter};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const READ_CHUNK: usize = 61440; // 10 aligned units of 6144 bytes = 320 packets
const QUEUE_CHUNKS: usize = 2;
/// Waiting for room in the queue, the feeder still looks for stop this often.
const ROOM_WAIT: Duration = Duration::from_millis(100);
const IDLE_POLL: Duration = Duration::from_millis(40);
/// Reads this slow get a log line: the drive spinning back up, most likely.
const SLOW_READ: Duration = Duration::from_millis(500);
/// Reads failing this long: the disc is gone or unreadable (libbluray would skip on for ever).
const GIVE_UP_AFTER: Duration = Duration::from_secs(3);
/// A jump this soon after a key counts as the key's doing (BD-J menus take a while).
const KEY_JUMP_WITHIN: Duration = Duration::from_secs(1);
/// At a title's end, reading waits until the picture is this near its last frame.
const END_MARGIN_US: i64 = 100_000;
/// ...or until the picture hasn't moved on for this long.
const END_HOLD_MAX: Duration = Duration::from_secs(5);
/// At a still, with everything read played, the picture unchanged this long is the last.
const STILL_SETTLED: Duration = Duration::from_millis(500);
/// Events a key's menu commands may bring before reading goes on: a broken disc can make errors for ever.
const COMMAND_EVENTS_MAX: usize = 100;
const EVENT_DISCONTINUITY: u32 = 23;
const EVENT_SEEK: u32 = 24;

enum Input {
    Key(u32),
    Mouse(u16, u16),
    // With the picture on screen's time (µs, the decoder's clock), as both count from it.
    Skip(i64, Option<i64>),    // seconds, back if negative
    Chapter(i32, Option<i64>), // chapters, back if negative
    Paused(bool),              // the user's pause, for the disc
    NextAudio,
    NextSubtitles,
    Room, // the decoder took a chunk (see QUEUE_CHUNKS)
}

/// What a note for the user says, once libbluray has reported what changed.
enum Report {
    Position(Option<u32>), // after a jump; Some: to that chapter (from 0)
    Audio,
    Subtitles,
}

const CODING_PG: u8 = 0x90; // subtitle stream coding types
const CODING_TEXTST: u8 = 0x92;

enum Chunk {
    Data(Vec<u8>),
    /// A jump: a new clip follows. `flush`: a skip (its number), so what's queued goes too.
    Break {
        flush: Option<u64>,
        playlist: bool,
    },
    /// The audio PID from here on; `now`: the user picked it, so it starts at the picture on screen.
    Audio {
        pid: u16,
        now: bool,
    },
    /// The PG subtitle stream's PID from here on (0: none, or not PG).
    Subtitles(u16),
}

/// What plays: stream numbers from libbluray, PIDs and languages from the play item's table.
#[derive(Default)]
struct Playing {
    number: u32, // the playlist's (its .mpls)
    playlist: Playlist,
    item: usize,
    audio: u32,     // stream number, from 1; 0xFF: none
    subtitles: u32, // stream number, from 1
    subtitles_on: bool,
    pid: Option<u16>,
    subtitle_pid: u16, // last sent as Chunk::Subtitles
}

impl Playing {
    /// Follows `ev`; returns the audio PID when it changes (0: no audio). `playlist` can seek.
    fn update(&mut self, ev: BdEvent, playlist: impl FnOnce(u32) -> Playlist) -> Option<u16> {
        match ev.event {
            EVENT_PLAYLIST => {
                self.number = ev.param;
                self.playlist = playlist(ev.param);
                self.item = 0;
            }
            EVENT_PLAYITEM => self.item = ev.param as usize,
            EVENT_AUDIO_STREAM => self.audio = ev.param,
            EVENT_PG_TEXTST_STREAM => self.subtitles = ev.param,
            EVENT_PG_TEXTST => self.subtitles_on = ev.param != 0,
            _ => return None,
        }
        let pid = match self.audio {
            0xFF => 0,
            n => self.streams(|i| &i.audio).get((n as usize).checked_sub(1)?)?.pid,
        };
        (self.pid != Some(pid)).then(|| *self.pid.insert(pid))
    }

    fn streams(&self, kind: impl Fn(&Item) -> &Vec<Stream>) -> &[Stream] {
        self.playlist.items.get(self.item).map_or(&[], |i| kind(i).as_slice())
    }

    /// The audio stream after this one, round; None with fewer than two.
    fn next_audio(&self) -> Option<u32> {
        let n = self.streams(|i| &i.audio).len() as u32;
        (n >= 2).then(|| if self.audio >= n { 1 } else { self.audio + 1 })
    }

    /// Subtitles off, then each stream in turn, then off again: (stream, shown).
    fn next_subtitles(&self) -> Option<(u32, bool)> {
        let n = self.streams(|i| &i.subtitles).len() as u32;
        if n == 0 {
            None
        } else if !self.subtitles_on || self.subtitles == 0 {
            Some((1, true))
        } else if self.subtitles >= n {
            Some((self.subtitles, false))
        } else {
            Some((self.subtitles + 1, true))
        }
    }

    /// The chosen subtitle stream's PID if it's PG (ours), and whether it's text (libbluray's).
    fn subtitle_stream(&self) -> (u16, bool) {
        match self.streams(|i| &i.subtitles).get((self.subtitles as usize).wrapping_sub(1)) {
            Some(s) if s.coding == CODING_PG => (s.pid, false),
            Some(s) => (0, s.coding == CODING_TEXTST),
            None => (0, false),
        }
    }

    fn audio_note(&self) -> String {
        let streams = self.streams(|i| &i.audio);
        match streams.get((self.audio as usize).wrapping_sub(1)) {
            Some(s) => format!("Audio {}/{}: {}", self.audio, streams.len(), s.describe_audio()),
            None => "No audio".into(),
        }
    }

    fn subtitles_note(&self) -> String {
        let streams = self.streams(|i| &i.subtitles);
        match streams.get((self.subtitles as usize).wrapping_sub(1)) {
            _ if streams.is_empty() => "No subtitles".into(),
            Some(s) if self.subtitles_on => format!("Subtitles {}/{}: {}", self.subtitles, streams.len(), s.language()),
            _ => "Subtitles off".into(),
        }
    }
}

/// Where the picture on screen is in the title (90 kHz), from the newest video read:
/// (its µs on the decoder's clock, its title time).
fn shown_time(shown_us: Option<i64>, read: Option<(i64, u64)>) -> Option<u64> {
    let (shown, (us, title)) = (shown_us?, read?);
    Some(title.saturating_add_signed((shown - us) * 9 / 100))
}

/// Where a skip counts from: the picture on screen, or, while that's still from before the
/// last skip (pressed faster than pictures come), that skip's target in the same playlist.
fn skip_from(shown: Option<u64>, skipped_to: Option<(u32, u64)>, playlist: u32) -> Option<u64> {
    shown.or(skipped_to.filter(|&(n, _)| n == playlist).map(|(_, at)| at))
}

/// "0:31:12 / 2:49:03" from 90 kHz ticks; without the total if it's unknown.
fn position_text(ticks: u64, total: u64) -> String {
    let hms = |t: u64| {
        let s = t / 90_000;
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    };
    if total == 0 { hms(ticks) } else { format!("{} / {}", hms(ticks), hms(total)) }
}

/// The newest video read (see shown_time) and its playlist's length, for Feeder::position.
type ReadAt = ((i64, u64), u64);

pub struct Feeder {
    input: Sender<Input>,
    notes: Receiver<String>,
    pauses: Receiver<bool>,      // the disc's own pause and play (see disc_pause)
    effects: Receiver<Vec<i16>>, // the disc's button sounds (see sound_effect)
    closed: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    track: Arc<Mutex<String>>, // the audio track playing, as the disc names it
    read: Arc<Mutex<Option<ReadAt>>>,
    reading: Arc<AtomicBool>,    // a disc read is under way (see reading)
    film_ended: Arc<AtomicBool>, // see film_ended
}

/// Starts the feeder; `on_event` sees every libbluray event. `rewrite: false` is for --dump.
pub fn start(mut disc: Disc, rewrite: bool, overlay: Arc<Overlay>, mut on_event: impl FnMut(BdEvent) + Send + 'static) -> (Feeder, StreamReader) {
    // The feeder waits for room before reading; this bound only catches a read split up.
    let (tx, rx) = mpsc::sync_channel::<Chunk>(QUEUE_CHUNKS + 8);
    let queued = Arc::new(AtomicUsize::new(0));
    let (input, input_rx) = mpsc::channel::<Input>();
    let (room, reader_queued) = (input.clone(), queued.clone());
    let (note_tx, notes) = mpsc::channel::<String>();
    let (pause_tx, pauses) = mpsc::channel::<bool>();
    let (effect_tx, effects) = mpsc::channel::<Vec<i16>>();
    let track = Arc::new(Mutex::new(String::new()));
    let track_ = track.clone();
    let read = Arc::new(Mutex::new(None::<ReadAt>));
    let read_ = read.clone();
    let closed = Arc::new(AtomicBool::new(false));
    let stop = closed.clone();
    let reading = Arc::new(AtomicBool::new(false));
    let reading_ = reading.clone();
    let film_ended = Arc::new(AtomicBool::new(false));
    let film_ended_ = film_ended.clone();
    let skips = Arc::new(AtomicU64::new(0));
    let reader_skips = skips.clone();

    let thread = thread::Builder::new()
        .name("bd-feeder".into())
        .spawn(move || {
            let mut rewriter = TimestampRewriter::default();
            let mut buf = vec![0u8; READ_CHUNK];
            let mut still_ends: Option<Instant> = None;
            let mut last_slow: Option<Instant> = None;
            // Fails once the reader is dropped, which also unsticks a blocked feeder.
            let send = |chunk: Chunk| {
                queued.fetch_add(1, Relaxed);
                if tx.send(chunk).is_err() {
                    stop.store(true, Relaxed);
                }
            };
            let mut emit = |bytes: &[u8]| {
                if !bytes.is_empty() {
                    send(Chunk::Data(bytes.to_vec()));
                }
            };
            let mut playing = Playing::default();
            let mut read_at = None::<(i64, u64)>; // see shown_time
            let mut read_playlist = None::<u32>; // the playlist read_at is in
            let mut skipped_to = None::<(u32, u64)>; // the last skip's target, in its playlist (see Feeder::skip)
            let last_picture = Cell::new(i64::MAX); // what set_scr last reported
            let mut picture_since = Instant::now(); // when the picture on screen last changed
            let skipping = Cell::new(false);
            let switching = Cell::new(false); // the user is picking an audio track
            let key_sent = Cell::new(None::<Instant>); // the last key to the disc, until a jump
            let failing = Cell::new(None::<Instant>); // since the first read error after data
            let disc_paused = Cell::new(false);
            let at_still = Cell::new(false); // a still's break is sent, until data comes again
            let ended = Cell::new(None::<(i64, Instant, i64)>); // the title's end: its last video read (µs), and when the shown picture last changed, to what
            let mut handle = |ev: BdEvent, disc: &mut Disc, rewriter: &mut TimestampRewriter, still_ends: &mut Option<Instant>, playing: &mut Playing| {
                on_event(ev);
                // The disc's own pause (a BD-J rate change, reported as a still); only changes count.
                if ev.event == EVENT_STILL && disc_paused.replace(ev.param != 0) != (ev.param != 0) {
                    let _ = pause_tx.send(ev.param != 0);
                }
                if ev.event == EVENT_SOUND_EFFECT {
                    match disc.sound_effect(ev.param) {
                        Some(samples) => {
                            eprintln!("[AUDIO] sound effect {} ({} ms)", ev.param, samples.len() / 2 / 48); // 48 kHz stereo
                            _ = effect_tx.send(samples);
                        }
                        None => eprintln!("[AUDIO] sound effect {} isn't on the disc", ev.param),
                    }
                }
                if ev.event == EVENT_READ_ERROR && failing.get().is_none() {
                    failing.set(Some(Instant::now()));
                }
                // A play item running into the next joins as the playlist says (a seek's SEEK follows).
                let items = &playing.playlist.items;
                match ev.event {
                    EVENT_PLAYITEM if ev.param as usize == playing.item + 1 => {
                        if let (Some(old), Some(new)) = (items.get(playing.item), items.get(ev.param as usize)) {
                            rewriter.item_follows(old.out_time, new.in_time);
                        }
                    }
                    EVENT_SEEK | EVENT_PLAYLIST => rewriter.jumped(),
                    _ => {}
                }
                // A still: nothing follows for now, so the demuxer and decoder give up the
                // pictures they hold (a menu's background can be two frames, then a still).
                if ev.event == EVENT_STILL_TIME && !at_still.replace(true) {
                    send(Chunk::Break { flush: None, playlist: false });
                }
                // libbluray moves on at the next read, so reading waits for the picture to get here.
                if ev.event == EVENT_END_OF_TITLE {
                    ended.set(Some((rewriter.video_pts().map_or(i64::MIN, |(_, us)| us), Instant::now(), overlay.picture_us())));
                    send(Chunk::Break { flush: None, playlist: false });
                }
                if matches!(ev.event, EVENT_TITLE | EVENT_PLAYLIST | EVENT_SEEK) {
                    film_ended_.store(false, Relaxed);
                }
                if matches!(ev.event, EVENT_PLAYLIST | EVENT_SEEK | EVENT_DISCONTINUITY) {
                    // A jump the user's key made: what's queued goes, as on a skip.
                    let by_key = key_sent.take().is_some_and(|t| t.elapsed() < KEY_JUMP_WITHIN);
                    // Downstream drops it now: behind a full (paused) queue, this break never arrives.
                    let flush = (skipping.get() || by_key).then(|| skips.fetch_add(1, Relaxed) + 1);
                    send(Chunk::Break { flush, playlist: ev.event == EVENT_PLAYLIST });
                }
                let changed = playing.update(ev, |playlist| disc.playlist(playlist));
                *track_.lock().unwrap() = playing.audio_note(); // also when the PID stays: a menu and its film share 0x1100
                overlay.set_hdr(playing.playlist.items.get(playing.item).is_some_and(|i| i.hdr));
                if let Some(pid) = changed {
                    eprintln!("[AUDIO] track on PID 0x{pid:x}");
                    send(Chunk::Audio { pid, now: switching.get() });
                }
                let (subtitle_pid, textst) = playing.subtitle_stream();
                overlay.set_subtitles(playing.subtitles_on, textst); // off still shows forced ones
                if subtitle_pid != playing.subtitle_pid {
                    playing.subtitle_pid = subtitle_pid;
                    send(Chunk::Subtitles(subtitle_pid));
                }
                if ev.event == EVENT_PLAYLIST && rewrite {
                    rewriter.playlist_started();
                }
                handle_still(ev, disc, still_ends);
            };

            // Menus and subtitles from the stream belong with their frame, not with now.
            let tag_menu = |rewriter: &mut TimestampRewriter| {
                if overlay.menu_untagged() {
                    match rewriter.take_menu_time() {
                        MenuTime::At(t) => overlay.tag_menu(Some(t)),
                        MenuTime::Now => overlay.tag_menu(None),
                        MenuTime::NotYet => {}
                    }
                }
            };

            let mut was_at_end = false; // the last read ended the title
            let mut pending = None; // input that came while waiting for room
            'feed: while !stop.load(Relaxed) {
                let mut mouse = None;
                for input in pending.take().into_iter().chain(input_rx.try_iter()) {
                    if !matches!(input, Input::Room | Input::Mouse(..)) {
                        ended.set(None); // the user acts: libbluray needs reads to follow
                    }
                    let report = match input {
                        Input::Room => continue,
                        Input::Key(key) => {
                            // A click lands where the pointer last moved, not where it was a batch ago.
                            if let Some((x, y)) = mouse.take() {
                                overlay.immediately(|| disc.mouse_select(x, y));
                                if !run_commands(&mut disc, &reading_, |ev, disc| handle(ev, disc, &mut rewriter, &mut still_ends, &mut playing)) {
                                    break 'feed;
                                }
                            }
                            overlay.immediately(|| disc.user_input(key));
                            key_sent.set(Some(Instant::now()));
                            if !run_commands(&mut disc, &reading_, |ev, disc| handle(ev, disc, &mut rewriter, &mut still_ends, &mut playing)) {
                                break 'feed;
                            }
                            tag_menu(&mut rewriter);
                            continue;
                        }
                        Input::Mouse(x, y) => {
                            mouse = Some((x, y)); // only the latest matters
                            continue;
                        }
                        Input::Skip(seconds, shown) => {
                            let at = skip_from(shown_time(shown, read_at), skipped_to, playing.number).unwrap_or_else(|| disc.tell_time());
                            let to = at.saturating_add_signed(seconds * 90_000);
                            disc.seek_time(to);
                            skipped_to = Some((playing.number, to));
                            Report::Position(None)
                        }
                        Input::Chapter(..) if playing.playlist.chapters.is_empty() => Report::Position(None), // nothing to jump to: where it is
                        Input::Chapter(step, shown) => {
                            let at = skip_from(shown_time(shown, read_at), skipped_to, playing.number).unwrap_or_else(|| disc.tell_time());
                            let starts = &playing.playlist.chapters;
                            let current = starts.iter().rposition(|&start| start <= at).unwrap_or(0);
                            let chapter = current.saturating_add_signed(step as isize).min(starts.len().saturating_sub(1));
                            if chapter != current || step < 0 {
                                disc.seek_chapter(chapter as u32); // back from the first: its start
                                skipped_to = Some((playing.number, starts[chapter]));
                            }
                            Report::Position(Some(chapter as u32))
                        }
                        Input::Paused(paused) => {
                            disc.set_paused(paused);
                            continue;
                        }
                        Input::NextAudio => {
                            if let Some(n) = playing.next_audio() {
                                disc.select_audio(n);
                            }
                            Report::Audio
                        }
                        Input::NextSubtitles => {
                            if let Some((n, on)) = playing.next_subtitles() {
                                disc.select_subtitles(n, on);
                            }
                            Report::Subtitles
                        }
                    };
                    // libbluray queued what changed right away (a SEEK event, if it jumped).
                    skipping.set(matches!(report, Report::Position(_)));
                    switching.set(matches!(report, Report::Audio));
                    while let Some(ev) = disc.next_event() {
                        handle(ev, &mut disc, &mut rewriter, &mut still_ends, &mut playing);
                    }
                    skipping.set(false);
                    switching.set(false);
                    let note = match report {
                        Report::Position(None) => position_text(disc.tell_time(), playing.playlist.duration),
                        Report::Position(Some(chapter)) => {
                            let at = position_text(disc.tell_time(), playing.playlist.duration);
                            format!("Chapter {}/{}   {at}", chapter + 1, playing.playlist.chapters.len())
                        }
                        Report::Audio => playing.audio_note(),
                        Report::Subtitles => playing.subtitles_note(),
                    };
                    let _ = note_tx.send(note);
                }
                if let Some((x, y)) = mouse {
                    overlay.immediately(|| disc.mouse_select(x, y));
                    // Not at a title's end, still playing out: libbluray would move on.
                    if ended.get().is_none() {
                        if !run_commands(&mut disc, &reading_, |ev, disc| handle(ev, disc, &mut rewriter, &mut still_ends, &mut playing)) {
                            break;
                        }
                        tag_menu(&mut rewriter);
                    }
                }

                while let Some(ev) = disc.next_event() {
                    handle(ev, &mut disc, &mut rewriter, &mut still_ends, &mut playing);
                }
                // No video read in this playlist yet (or none in it): its marks aren't held.
                let picture = overlay.picture_us();
                let shown = (read_playlist == Some(playing.number)).then(|| shown_time((picture != i64::MAX).then_some(picture), read_at));
                if last_picture.get() != picture {
                    picture_since = Instant::now();
                }
                // At a still, all read and the picture settled: what's held goes. A one-frame
                // still item may never be the picture on screen (Deadpool: its mark waited forever).
                let settled = at_still.get() && queued.load(Relaxed) == 0 && picture_since.elapsed() >= STILL_SETTLED;
                disc.set_presented_time(if settled { u64::MAX } else { shown.map_or(u64::MAX, |at| at.unwrap_or(0)) });
                if last_picture.replace(picture) != picture
                    && let Some(pts) = shown.flatten().and_then(|at| playing.playlist.items.iter().find_map(|i| i.pts(at)))
                {
                    disc.set_scr(pts);
                }

                if let Some((last_us, mut since, shown)) = ended.get() {
                    let now_shown = overlay.picture_us();
                    if now_shown != shown {
                        since = Instant::now(); // stills spaced out, from a read far ahead of them
                        ended.set(Some((last_us, since, now_shown)));
                    }
                    if now_shown >= last_us.saturating_sub(END_MARGIN_US) || since.elapsed() >= END_HOLD_MAX {
                        ended.set(None);
                        film_ended_.store(disc.main_only, Relaxed);
                    } else {
                        pending = input_rx.recv_timeout(IDLE_POLL).ok();
                        continue;
                    }
                }

                // Wait for room here, not in send(), so input still gets through.
                if queued.load(Relaxed) >= QUEUE_CHUNKS {
                    pending = input_rx.recv_timeout(ROOM_WAIT).ok();
                    continue;
                }

                let mut ev = BdEvent::default();
                let started = Instant::now();
                reading_.store(true, Relaxed);
                let n = disc.read_ext(&mut buf, &mut ev);
                reading_.store(false, Relaxed);
                if started.elapsed() >= SLOW_READ {
                    // How far apart these come says whether the drive spins down between reads.
                    let since = last_slow.map_or("the first".into(), |t| format!("{:.0} s after the last", started.duration_since(t).as_secs_f32()));
                    eprintln!("[DISC] a read took {:.1} s ({since})", started.elapsed().as_secs_f32());
                    last_slow = Some(started);
                }
                if n < 0 {
                    eprintln!("[DISC] libbluray stopped reading");
                    break;
                }
                if n > 0 {
                    // Events queued during this read go first: a clip join belongs before its data.
                    let mut first = (ev.event != EVENT_NONE).then(|| std::mem::take(&mut ev));
                    while let Some(ev) = first.take().or_else(|| disc.next_event()) {
                        handle(ev, &mut disc, &mut rewriter, &mut still_ends, &mut playing);
                    }
                    still_ends = None;
                    at_still.set(false);
                    failing.set(None);
                    let data = &mut buf[..n as usize];
                    if rewrite {
                        rewriter.process(data, &mut emit);
                    } else {
                        emit(data);
                    }
                }
                if ev.event != EVENT_NONE {
                    handle(ev, &mut disc, &mut rewriter, &mut still_ends, &mut playing);
                }
                let item = playing.playlist.items.get(playing.item);
                if let Some((pts, us)) = rewriter.video_pts()
                    && let Some(title) = item.and_then(|i| i.title_time(pts))
                {
                    read_at = Some((us, title));
                    read_playlist = Some(playing.number);
                    *read_.lock().unwrap() = Some(((us, title), playing.playlist.duration));
                    disc.tried.opened();
                }
                if failing.get().is_some_and(|t| t.elapsed() >= GIVE_UP_AFTER) {
                    eprintln!("[DISC] reading has failed for {} s: stopping", GIVE_UP_AFTER.as_secs());
                    disc.tried.failed("reading the disc failed"); // unless it was OPENED already
                    break;
                }
                tag_menu(&mut rewriter);
                overlay.tag_subtitles(|pts| rewriter.stream_us(pts));
                // A still, BD-J idle or a title's end with nothing after it: nothing to read, so don't spin.
                let at_end = ev.event == EVENT_END_OF_TITLE;
                if n == 0 && (matches!(ev.event, EVENT_NONE | EVENT_STILL_TIME | EVENT_IDLE) || (at_end && was_at_end)) {
                    thread::sleep(IDLE_POLL);
                }
                was_at_end = at_end;
            }
            // `disc` drops here, so bd_close() runs on this thread after its last call.
        })
        .expect("spawn bd-feeder");

    let reader = StreamReader {
        rx,
        queued: reader_queued,
        room,
        chunk: Vec::new(),
        pos: 0,
        at_start: true,
        started: false,
        flush: false,
        playlist: false,
        audio_pid: 0x1100,
        audio_switch: false,
        subtitle_pid: 0,
        skips: reader_skips,
        generation: 0,
    };
    (Feeder { input, notes, pauses, effects, closed, thread, track, read, reading, film_ended }, reader)
}

/// Runs the menu commands a key or the mouse just left in libbluray, and handles what they
/// bring. It would run them at the next read, which waits for room in the queue, and another
/// key's would replace them. Reads no stream. False once libbluray can't go on.
fn run_commands(disc: &mut Disc, reading: &AtomicBool, mut handle: impl FnMut(BdEvent, &mut Disc)) -> bool {
    for _ in 0..COMMAND_EVENTS_MAX {
        let mut ev = BdEvent::default();
        reading.store(true, Relaxed);
        let n = disc.read_ext(&mut [], &mut ev);
        reading.store(false, Relaxed);
        if n < 0 {
            eprintln!("[DISC] libbluray stopped reading");
            return false;
        }
        if ev.event == EVENT_NONE {
            break;
        }
        handle(ev, disc);
    }
    true
}

/// A timed still (param = seconds) ends when skipped; param 0 waits for the user, as in VLC.
fn handle_still(ev: BdEvent, disc: &mut Disc, still_ends: &mut Option<Instant>) {
    if ev.event != EVENT_STILL_TIME || ev.param == 0 {
        return;
    }
    let now = Instant::now();
    match *still_ends {
        None => *still_ends = Some(now + Duration::from_secs(ev.param as u64)),
        Some(end) if now >= end => {
            *still_ends = None;
            disc.skip_still();
        }
        Some(_) => {}
    }
}

impl Feeder {
    pub fn send_key(&self, key: u32) {
        let _ = self.input.send(Input::Key(key));
    }

    pub fn mouse_move(&self, x: u16, y: u16) {
        let _ = self.input.send(Input::Mouse(x, y));
    }

    /// Skips `seconds` back (negative) or forward from the picture on screen.
    pub fn skip(&self, seconds: i64, shown_us: Option<i64>) {
        let _ = self.input.send(Input::Skip(seconds, shown_us));
    }

    /// Jumps `step` chapters back (negative) or forward, from the picture on screen.
    pub fn chapter(&self, step: i32, shown_us: Option<i64>) {
        let _ = self.input.send(Input::Chapter(step, shown_us));
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.input.send(Input::Paused(paused));
    }

    pub fn next_audio(&self) {
        let _ = self.input.send(Input::NextAudio);
    }

    /// Subtitles off, then each track in turn.
    pub fn next_subtitles(&self) {
        let _ = self.input.send(Input::NextSubtitles);
    }

    /// A note for the user on what the last skip, jump or switch did, once it's done.
    pub fn note(&self) -> Option<String> {
        self.notes.try_recv().ok()
    }

    /// The disc's own pause (true) or play, from its menu, if it changed since last asked.
    pub fn disc_pause(&self) -> Option<bool> {
        self.pauses.try_iter().last()
    }

    /// A sound effect the disc asked for since last asked (48 kHz stereo samples).
    pub fn sound_effect(&self) -> Option<Vec<i16>> {
        self.effects.try_recv().ok()
    }

    /// Stops the feeder once it has closed the disc. Drop the StreamReader first.
    pub fn stop(self) {
        self.closed.store(true, Relaxed);
        let _ = self.thread.join();
    }

    /// The audio track playing, as the disc names it: "Audio 1/3: eng, Dolby TrueHD surround".
    pub fn track(&self) -> String {
        self.track.lock().unwrap().clone()
    }

    /// "0:12:34 / 0:23:40", the picture on screen in its playlist; empty before any video.
    pub fn position(&self, shown_us: Option<i64>) -> String {
        let read = *self.read.lock().unwrap();
        read.and_then(|(at, total)| Some(position_text(shown_time(shown_us, Some(at))?, total))).unwrap_or_default()
    }

    /// Whether the feeder is waiting on the disc (not on a still or for room).
    pub fn reading(&self) -> bool {
        self.reading.load(Relaxed)
    }

    /// Whether the main film, played without menus, has played to its end.
    pub fn film_ended(&self) -> bool {
        self.film_ended.load(Relaxed)
    }
}

pub enum Segment {
    Data(usize),
    /// A jump: what follows starts a new clip (see Chunk::Break).
    Break,
    End,
}

/// The decoder's end of the queue.
pub struct StreamReader {
    rx: Receiver<Chunk>,
    queued: Arc<AtomicUsize>, // chunks sent and not yet taken
    room: Sender<Input>,      // wakes a feeder waiting for room
    chunk: Vec<u8>,
    pos: usize,
    at_start: bool, // no data since the start or the last break
    started: bool,  // any data yet
    flush: bool,    // the last break was a skip (see Chunk::Break)
    playlist: bool, // a playlist started since take_playlist() was last asked
    audio_pid: u16,
    audio_switch: bool, // see take_audio_switch
    subtitle_pid: u16,
    skips: Arc<AtomicU64>, // the user's skips so far, counted as the feeder makes them
    generation: u64,       // the skips the stream read so far is from after
}

impl StreamReader {
    /// Whether the jump just read was the user skipping; asking clears it.
    pub fn take_flush(&mut self) -> bool {
        std::mem::take(&mut self.flush)
    }

    /// The user's skips so far, bumped as the feeder jumps, ahead of the stream.
    pub fn skips(&self) -> Arc<AtomicU64> {
        self.skips.clone()
    }

    /// The skips the stream read so far comes after.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether a playlist started since the last call.
    pub fn take_playlist(&mut self) -> bool {
        std::mem::take(&mut self.playlist)
    }

    /// Whether the user picked another audio track since the last call (see Chunk::Audio).
    pub fn take_audio_switch(&mut self) -> bool {
        std::mem::take(&mut self.audio_switch)
    }

    /// The audio track to decode, as of what's been read so far (0: none).
    pub fn audio_pid(&self) -> u16 {
        self.audio_pid
    }

    /// The PG subtitle stream to decode, likewise (0: none).
    pub fn subtitle_pid(&self) -> u16 {
        self.subtitle_pid
    }

    /// Reads stream bytes, stopping at a jump so the decoder can drop the old clip's leftovers.
    pub fn read_segment(&mut self, buf: &mut [u8]) -> Segment {
        self.read_until(buf, None).unwrap_or(Segment::End)
    }

    /// Plain bytes, jumps ignored (for --dump): how many, 0 at the end. None if the disc
    /// sends none for `limit`; jumps alone don't count, as libbluray repeats a title's end.
    pub fn read_within(&mut self, buf: &mut [u8], limit: Duration) -> Option<usize> {
        let deadline = Instant::now() + limit;
        loop {
            match self.read_until(buf, Some(deadline))? {
                Segment::Data(n) => return Some(n),
                Segment::Break => continue,
                Segment::End => return Some(0),
            }
        }
    }

    /// read_segment, or None once `deadline` passes without data.
    fn read_until(&mut self, buf: &mut [u8], deadline: Option<Instant>) -> Option<Segment> {
        while self.pos >= self.chunk.len() {
            let chunk = match deadline.map(|d| d.saturating_duration_since(Instant::now())) {
                None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(Duration::ZERO) => return None,
                Some(left) => self.rx.recv_timeout(left),
            };
            if chunk.is_ok() {
                self.queued.fetch_sub(1, Relaxed);
                let _ = self.room.send(Input::Room);
            }
            match chunk {
                Ok(Chunk::Data(chunk)) => {
                    self.chunk = chunk;
                    self.pos = 0;
                    self.at_start = false;
                    self.started = true;
                }
                // Nothing to cut off yet, unless it's a skip: there may be queues to empty.
                Ok(Chunk::Break { flush, playlist }) if self.at_start && !(flush.is_some() && self.started) => {
                    self.playlist |= playlist;
                    self.generation = flush.unwrap_or(self.generation);
                }
                Ok(Chunk::Break { flush, playlist }) => {
                    self.at_start = true;
                    self.flush = flush.is_some();
                    self.generation = flush.unwrap_or(self.generation);
                    self.playlist |= playlist;
                    return Some(Segment::Break);
                }
                Ok(Chunk::Audio { pid, now }) => {
                    self.audio_pid = pid;
                    self.audio_switch |= now;
                }
                Ok(Chunk::Subtitles(pid)) => self.subtitle_pid = pid,
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => return Some(Segment::End),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.pos);
        buf[..n].copy_from_slice(&self.chunk[self.pos..self.pos + n]);
        self.pos += n;
        Some(Segment::Data(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dump_ends_when_only_jumps_come() {
        let (tx, rx) = mpsc::sync_channel(8);
        let (room, _room_rx) = mpsc::channel();
        let mut reader = StreamReader {
            rx,
            queued: Arc::new(AtomicUsize::new(8)),
            room,
            chunk: Vec::new(),
            pos: 0,
            at_start: true,
            started: false,
            flush: false,
            playlist: false,
            audio_pid: 0x1100,
            audio_switch: false,
            subtitle_pid: 0,
            skips: Arc::new(AtomicU64::new(0)),
            generation: 0,
        };
        let mut buf = [0; 16];
        let limit = Duration::from_millis(100);
        tx.send(Chunk::Break { flush: None, playlist: true }).unwrap();
        tx.send(Chunk::Data(vec![7; 5])).unwrap();
        assert_eq!(reader.read_within(&mut buf, limit), Some(5), "past the jump");
        // A title's end, over and over, as from a disc that goes nowhere.
        let ends = thread::spawn(move || while tx.send(Chunk::Break { flush: None, playlist: false }).is_ok() {});
        assert_eq!(reader.read_within(&mut buf, limit), None);
        drop(reader);
        ends.join().unwrap();
    }

    fn ev(event: u32, param: u32) -> BdEvent {
        BdEvent { event, param }
    }

    fn item(audio: &[u16], subtitles: usize) -> Item {
        let stream = |pid, lang: &[u8; 3]| Stream { pid, coding: 0x83, format: 6, lang: *lang };
        Item { audio: audio.iter().map(|&pid| stream(pid, b"eng")).collect(), subtitles: (0..subtitles).map(|_| stream(0x1200, b"swe")).collect(), ..Item::default() }
    }

    #[test]
    fn the_shown_picture_is_placed_in_the_title_behind_reading() {
        // The second play item: its clip's 0:10 to 1:10 plays at 1:00 to 2:00 in the title,
        // and its PTS wrap past 2^33 along the way.
        let wrap = 0x1_FFFF_FFFF + 1;
        let in_time = wrap - 90_000;
        let item = Item { start: 5_400_000, in_time, out_time: in_time + 5_400_000, ..Item::default() };
        assert_eq!(item.title_time(in_time), Some(5_400_000));
        assert_eq!(item.title_time(90_000), Some(5_400_000 + 180_000)); // past the wrap
        assert_eq!(item.title_time(in_time - 1), None); // before the item
        assert_eq!(item.pts(5_400_000 + 180_000), Some(90_000)); // and back, past the wrap
        assert_eq!(item.pts(5_400_000 - 1), None);
        // Read at 1:02 (decoder clock 50 s): the picture 2 s behind is at 1:00.
        let read = Some((50_000_000, 5_580_000));
        assert_eq!(shown_time(Some(48_000_000), read), Some(5_400_000));
        assert_eq!(shown_time(None, read), None);
    }

    #[test]
    fn audio_follows_stream_number_and_play_item() {
        let mut audio = Playing::default();
        let table = || Playlist { duration: 0, chapters: vec![], items: vec![item(&[0x1100, 0x1101], 0), item(&[0x1100, 0x1102], 0)] };
        assert_eq!(audio.update(ev(EVENT_AUDIO_STREAM, 2), |_| unreachable!()), None, "no playlist yet");
        assert_eq!(audio.update(ev(EVENT_PLAYLIST, 7), |_| table()), Some(0x1101));
        assert_eq!(audio.update(ev(EVENT_PLAYITEM, 1), |_| unreachable!()), Some(0x1102));
        assert_eq!(audio.update(ev(EVENT_AUDIO_STREAM, 1), |_| unreachable!()), Some(0x1100));
        assert_eq!(audio.update(ev(EVENT_PLAYITEM, 0), |_| unreachable!()), None, "same PID");
        assert_eq!(audio.update(ev(EVENT_AUDIO_STREAM, 0xFF), |_| unreachable!()), Some(0));
        assert_eq!(audio.update(ev(EVENT_AUDIO_STREAM, 9), |_| unreachable!()), None, "no such stream");
    }

    #[test]
    fn tracks_cycle_with_notes() {
        let mut p = Playing::default();
        p.update(ev(EVENT_PLAYLIST, 1), |_| Playlist { duration: 0, chapters: vec![], items: vec![item(&[0x1100, 0x1101, 0x1102], 2)] });
        p.update(ev(EVENT_AUDIO_STREAM, 3), |_| unreachable!());
        assert_eq!(p.next_audio(), Some(1), "round from the last");
        assert_eq!(p.audio_note(), "Audio 3/3: eng, Dolby TrueHD surround");
        assert_eq!((p.next_subtitles(), p.subtitles_note()), (Some((1, true)), "Subtitles off".into()));
        p.update(ev(EVENT_PG_TEXTST_STREAM, 1), |_| unreachable!());
        p.update(ev(EVENT_PG_TEXTST, 1), |_| unreachable!());
        assert_eq!((p.next_subtitles(), p.subtitles_note()), (Some((2, true)), "Subtitles 1/2: swe".into()));
        p.update(ev(EVENT_PG_TEXTST_STREAM, 2), |_| unreachable!());
        assert_eq!(p.next_subtitles(), Some((2, false)), "off after the last");
        p.update(ev(EVENT_PLAYITEM, 1), |_| unreachable!()); // no such item: nothing to pick
        assert_eq!((p.next_audio(), p.next_subtitles()), (None, None));
        assert_eq!(p.subtitles_note(), "No subtitles");
    }

    #[test]
    fn positions_read_as_clock_times() {
        assert_eq!(position_text(90_000 * 3723, 90_000 * 10143), "1:02:03 / 2:49:03");
        assert_eq!(position_text(90_000 * 59, 0), "0:00:59");
    }

    #[test]
    fn fast_skips_count_from_the_last_skip() {
        assert_eq!(skip_from(Some(500), Some((1, 900)), 1), Some(500), "a picture after the skip");
        assert_eq!(skip_from(None, Some((1, 900)), 1), Some(900), "none yet: the last target");
        assert_eq!(skip_from(None, Some((1, 900)), 2), None, "another playlist's target doesn't count");
    }
}
