//! Audio: decoded PCM (48 kHz 16-bit, in the output's channels) queued by the demux thread and played
//! through waveOut on its own thread. What the device has played is the master clock
//! that video frames are timed against.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const RATE: i64 = 48_000;
/// Frames queued before the demux thread waits: how long a slow read can take without
/// a stutter. Skips and track changes drop the queue, so a big one costs no reaction time.
#[cfg(test)] // the default (2 s): Audio::with_cache takes kbluray.conf's cache=
const MAX_QUEUED: usize = (RATE * 2) as usize;
/// Read further while the video decoder runs short: some discs mux audio far ahead.
const VIDEO_STARVING_EXTRA: usize = RATE as usize;
/// Held, the queue goes as far as the video's (decoder::video_packets): the new audio's
/// start stays while the first new picture decodes, however fast the reading.
const HELD_EXTRA: usize = 3 * RATE as usize;
const SLOT_FRAMES: usize = 960; // 20 ms per device buffer
const SLOTS: usize = 6; // up to 120 ms handed to the device
/// After the device runs dry, the clock holds this long before video takes the wall clock.
const STALL_GRACE_US: i64 = 500_000;
/// Within a playlist, gaps in the audio are filled with silence and overlaps trimmed,
/// so the clock runs at real speed under picture without sound.
const JOIN_TOLERANCE_US: i64 = 20_000;
/// A gap longer than this is a broken timestamp, not a stretch without sound.
const MAX_GAP_US: i64 = 3_600_000_000;
/// An overlap longer than this is a broken timestamp: trimming it would drop good audio.
const MAX_OVERLAP_US: i64 = 10_000_000;
pub const MAX_VOLUME: u32 = 150; // percent; above 100 amplifies, and loud parts clip

struct Chunk {
    pts_us: i64, // i64::MIN when unknown
    samples: Vec<i16>,
    silence: usize,  // frames of silence for a gap at a clip join, with no samples
    taken: usize,    // frames already handed to the device
    segment: u64,    // see Audio::new_segment
    generation: u64, // the skips before it was read (see flush_before)
    channels: usize,
}

impl Chunk {
    fn is_filler(&self) -> bool {
        self.silence > 0
    }

    fn frames(&self) -> usize {
        if self.is_filler() { self.silence } else { self.samples.len() / self.channels }
    }
}

#[derive(Default)]
struct Queue {
    chunks: VecDeque<Chunk>,
    /// Decoded frames waiting; filler isn't read ahead, so it doesn't count.
    frames: usize,
    closed: bool,
    end_pts: Option<i64>,  // where the last queued chunk ends
    end_segment: u64,      // ...and the playlist it's from
    held: bool,            // after a skip: nothing plays until start_at()
    start_at: Option<i64>, // ...then audio from before this is dropped as it comes
    segment: u64,          // the playlist audio pushed now belongs to (see new_segment)
    released: u64,         // ...and the newest one allowed to play
    flushes: u64,          // flush_before() calls so far
    flushed_before: u64,   // ...and the last one's generation
}

#[derive(Clone, Copy)]
struct ClockPoint {
    pts_us: i64,
    at: Instant,
    running: bool,
    segment: u64, // the playlist the audio playing is from
}

/// Where chunks start on the device: device frame, pts and playlist (see Audio::take).
type Timeline = VecDeque<(u64, i64, u64)>;

pub struct Audio {
    queue: Mutex<Queue>,
    space: Condvar,
    clock: Mutex<Option<ClockPoint>>,
    volume: AtomicU32, // percent
    paused: AtomicBool,
    skipped: AtomicBool,             // flush() asks the output thread to drop what the device has
    switched: AtomicBool,            // see switch_track
    effect: Mutex<Option<Vec<i16>>>, // a disc sound effect not yet handed to the device
    max_queued: usize,               // frames: see MAX_QUEUED
    device: u32,                     // the waveOut device (see output)
    pub channels: usize,             // ...and its channels: 2, 6 (5.1) or 8 (7.1)
}

impl Audio {
    #[cfg(test)]
    pub fn new() -> Arc<Audio> {
        Audio::with_cache(MAX_QUEUED as u64 / RATE as u64, (WAVE_MAPPER, 2))
    }

    /// Queuing up to `seconds` of decoded audio (see MAX_QUEUED), for `output()`.
    pub fn with_cache(seconds: u64, (device, channels): (u32, usize)) -> Arc<Audio> {
        let volume = AtomicU32::new(100);
        let (paused, skipped, switched) = (AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false));
        let max_queued = (RATE as u64 * seconds) as usize;
        Arc::new(Audio { queue: Mutex::default(), space: Condvar::new(), clock: Mutex::new(None), volume, paused, skipped, switched, effect: Mutex::new(None), max_queued, device, channels })
    }

    /// Plays a disc sound effect (48 kHz stereo), cutting off the one before; paused too.
    pub fn play_effect(&self, samples: Vec<i16>) {
        *self.effect.lock().unwrap() = Some(samples);
    }

    /// The sound effect asked for since the last call, at the volume set.
    fn take_effect(&self) -> Option<Vec<i16>> {
        let mut samples = self.effect.lock().unwrap().take()?;
        scale(&mut samples, self.volume.load(Relaxed));
        Some(samples)
    }

    /// Output volume in percent, 0 to MAX_VOLUME.
    pub fn volume(&self) -> u32 {
        self.volume.load(Relaxed)
    }

    pub fn set_volume(&self, percent: u32) {
        self.volume.store(percent.min(MAX_VOLUME), Relaxed);
    }

    /// Pauses the device where it is, the clock with it, or carries on.
    pub fn set_paused(&self, paused: bool) {
        let mut clock = self.clock.lock().unwrap();
        self.paused.store(paused, Relaxed);
        if let Some(c) = clock.as_mut() {
            if paused && c.running {
                c.pts_us += c.at.elapsed().as_micros() as i64;
                c.running = false;
            }
            c.at = Instant::now(); // on carrying on: STALL_GRACE_US counts from now
        }
    }

    /// Drops everything queued and holds until start_at().
    pub fn flush(&self) {
        self.flush_before(u64::MAX);
    }

    /// A skip: drops the audio read before it (an older `generation`), and holds until
    /// start_at(), as what's read first after the jump is from before its first picture.
    pub fn flush_before(&self, generation: u64) {
        let mut q = self.queue.lock().unwrap();
        q.flushes += 1;
        q.flushed_before = generation;
        q.chunks.retain(|c| c.generation >= generation); // read after the jump already
        q.frames = q.chunks.iter().filter(|c| !c.is_filler()).map(|c| c.frames() - c.taken).sum();
        if q.chunks.is_empty() {
            q.end_pts = None;
        }
        q.held = true;
        q.start_at = None;
        // The device's ~0.1 s from before the skip goes too, or its clock holds the new picture.
        self.skipped.store(true, Relaxed);
        *self.clock.lock().unwrap() = None;
        self.space.notify_all();
    }

    /// Another track was picked: as after a skip, until start_at() at the picture on screen.
    pub fn switch_track(&self) {
        self.flush();
        self.switched.store(true, Relaxed);
    }

    /// Whether switch_track() was called since the last call.
    pub fn take_switched(&self) -> bool {
        self.switched.swap(false, Relaxed)
    }

    /// A new playlist starts with the audio pushed next; it waits for release(), as
    /// reading can be seconds ahead of the picture after a playlist without audio.
    pub fn new_segment(&self) {
        self.queue.lock().unwrap().segment += 1;
    }

    /// The first picture of playlist `segment` is up: its audio plays from `from_pts`,
    /// and the playlists before are cut (their audio can run on past it).
    pub fn release(&self, segment: u64, from_pts: Option<i64>) {
        let mut q = self.queue.lock().unwrap();
        if segment <= q.released {
            return;
        }
        q.released = segment;
        let mut cut = 0;
        q.chunks.retain(|c| {
            let old = c.segment < segment;
            if old && !c.is_filler() {
                cut += c.frames() - c.taken;
            }
            !old
        });
        q.frames -= cut;
        drop(q);
        self.start_at(from_pts);
    }

    /// No picture is coming (a still, or audio alone): waiting audio plays as it is.
    pub fn release_all(&self) {
        let mut q = self.queue.lock().unwrap();
        q.released = q.segment;
    }

    /// Ends the hold: audio from before `from_pts` (None: none) is dropped, queued or coming.
    pub fn start_at(&self, from_pts: Option<i64>) {
        let mut q = self.queue.lock().unwrap();
        q.held = false;
        q.start_at = from_pts;
        while let (Some(from), Some(c)) = (from_pts, q.chunks.front_mut()) {
            if c.pts_us == i64::MIN {
                break;
            }
            let left = c.frames() - c.taken;
            let early = (((from - c.pts_us) * RATE / 1_000_000).max(0) as usize).saturating_sub(c.taken);
            if early < left {
                c.taken += early; // starts inside this chunk
                if !c.is_filler() {
                    q.frames -= early;
                }
                q.start_at = None;
                break;
            }
            let filler = c.is_filler();
            q.chunks.pop_front();
            if !filler {
                q.frames -= left;
            }
        }
        *self.clock.lock().unwrap() = None; // frames go by the wall clock until this audio plays
        self.space.notify_all();
    }

    /// Queues decoded audio, waiting while enough is queued. False once closed.
    pub fn push(&self, pts_us: i64, samples: &[i16], generation: u64, video_starving: impl Fn() -> bool) -> bool {
        let mut q = self.queue.lock().unwrap();
        let limit = || if video_starving() { self.max_queued + VIDEO_STARVING_EXTRA } else { self.max_queued };
        let flushes = q.flushes;
        while q.frames > limit() && !q.closed && !q.held {
            // Timed: the video side doesn't signal this condvar when it runs low.
            q = self.space.wait_timeout(q, Duration::from_millis(20)).unwrap().0;
        }
        if q.closed {
            return false;
        }
        if q.flushes != flushes && generation < q.flushed_before {
            return true; // from before a skip that came while it waited
        }
        let (mut pts_us, mut samples, segment) = (pts_us, samples, q.segment);
        if let (Some(from), true) = (q.start_at, pts_us != i64::MIN) {
            let early = ((from - pts_us) * RATE / 1_000_000).max(0) as usize * self.channels;
            if early >= samples.len() {
                return true; // from before the picture on screen
            }
            samples = &samples[early..];
            pts_us = pts_us.max(from);
            q.start_at = None;
            q.end_pts = None; // the dropped audio isn't a join to fill silence up to
        }
        // Only within a playlist: a new one's audio starts with its picture (see release).
        if let (Some(end), true) = (q.end_pts.filter(|_| q.end_segment == segment), pts_us != i64::MIN) {
            let gap = pts_us - end;
            if gap > JOIN_TOLERANCE_US && gap < MAX_GAP_US {
                let silence = (gap * RATE / 1_000_000) as usize;
                q.chunks.push_back(Chunk { pts_us: end, samples: Vec::new(), silence, taken: 0, segment, generation, channels: self.channels });
            } else if gap < -JOIN_TOLERANCE_US && gap > -MAX_OVERLAP_US {
                let skip = (-gap * RATE / 1_000_000) as usize * self.channels;
                if skip >= samples.len() {
                    return true; // all of it was already covered
                }
                samples = &samples[skip..];
                pts_us = end;
            }
        }
        let frames = samples.len() / self.channels;
        let start = if pts_us != i64::MIN { Some(pts_us) } else { q.end_pts };
        q.end_pts = start.map(|pts| pts + frames as i64 * 1_000_000 / RATE);
        q.end_segment = segment;
        q.frames += frames;
        q.chunks.push_back(Chunk { pts_us, samples: samples.to_vec(), silence: 0, taken: 0, segment, generation, channels: self.channels });
        // Held: the oldest goes instead of waiting, as the video needs the packets behind it.
        // A later playlist's audio stays: it plays whole from its picture (see release).
        while q.held && q.frames > self.max_queued + HELD_EXTRA {
            let released = q.released;
            let Some(c) = q.chunks.pop_front_if(|c| c.segment <= released) else { break };
            if !c.is_filler() {
                q.frames -= c.frames() - c.taken;
            }
        }
        true
    }

    /// Stops the output thread and wakes a demux thread waiting in push().
    pub fn close(&self) {
        self.queue.lock().unwrap().closed = true;
        self.space.notify_all();
    }

    /// The presentation time of what is audible now, or None without playing audio.
    pub fn clock(&self) -> Option<i64> {
        if self.waiting() { None } else { self.clock_for(0) }
    }

    /// The clock for a picture of playlist `segment`: its own playlist's audio times it,
    /// also while a later playlist's audio, read ahead, waits for its picture.
    pub fn clock_for(&self, segment: u64) -> Option<i64> {
        let c = (*self.clock.lock().unwrap())?;
        let since = c.at.elapsed().as_micros() as i64;
        if c.segment < segment || c.segment < self.queue.lock().unwrap().released {
            None // between playlists: the wall clock until the new audio plays
        } else if c.running {
            Some(c.pts_us + since) // extrapolate between device position updates
        } else if self.paused.load(Relaxed) {
            Some(c.pts_us)
        } else {
            (since < STALL_GRACE_US).then_some(c.pts_us)
        }
    }

    /// Whether a new playlist's audio waits for its first picture (see new_segment).
    fn waiting(&self) -> bool {
        let q = self.queue.lock().unwrap();
        q.segment > q.released
    }

    /// Fills `out` from device frame `start` on, noting each chunk start in `timeline`.
    /// Returns the frames taken.
    fn take(&self, out: &mut [i16], start: u64, timeline: &mut Timeline) -> usize {
        let mut q = self.queue.lock().unwrap();
        let want = out.len() / self.channels;
        let mut n = 0;
        let mut decoded = 0; // frames of real audio taken, as counted in q.frames
        let released = q.released;
        while n < want && !q.held {
            let Some(c) = q.chunks.front_mut().filter(|c| c.segment <= released) else { break };
            let count = (c.frames() - c.taken).min(want - n);
            if !c.is_filler() {
                decoded += count;
            }
            if c.pts_us != i64::MIN {
                timeline.push_back((start + n as u64, c.pts_us + c.taken as i64 * 1_000_000 / RATE, c.segment));
            }
            let to = &mut out[n * self.channels..(n + count) * self.channels];
            if c.is_filler() {
                to.fill(0);
            } else {
                to.copy_from_slice(&c.samples[c.taken * self.channels..(c.taken + count) * self.channels]);
            }
            c.taken += count;
            n += count;
            if c.taken == c.frames() {
                q.chunks.pop_front();
            }
        }
        q.frames -= decoded;
        if n > 0 {
            self.space.notify_all();
        }
        drop(q);
        scale(&mut out[..n * self.channels], self.volume.load(Relaxed));
        n
    }

    /// Turns the device position into a clock reading.
    fn publish(&self, played: u64, written: u64, timeline: &mut Timeline) {
        while timeline.len() > 1 && timeline[1].0 <= played {
            timeline.pop_front();
        }
        let Some(&(start, pts, segment)) = timeline.front().filter(|(start, ..)| *start <= played) else { return };
        let mut clock = self.clock.lock().unwrap();
        if self.paused.load(Relaxed) {
            return; // set_paused() froze it
        }
        if played < written && pts != i64::MIN {
            let pts_us = pts + (played - start) as i64 * 1_000_000 / RATE;
            *clock = Some(ClockPoint { pts_us, at: Instant::now(), running: true, segment });
        } else if let Some(c) = clock.as_mut() {
            c.running = false; // ran dry: hold the last reading (STALL_GRACE_US)
        }
    }

    fn is_closed(&self) -> bool {
        self.queue.lock().unwrap().closed
    }
}

/// `samples` at `volume` percent, loud parts clipped.
fn scale(samples: &mut [i16], volume: u32) {
    if volume != 100 {
        for s in samples {
            *s = (*s as i32 * volume as i32 / 100).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        }
    }
}

/// Plays the queue through the default output device until `audio.close()`.
pub fn start(audio: Arc<Audio>) -> JoinHandle<()> {
    thread::Builder::new().name("audio".into()).spawn(move || play(&audio)).expect("spawn audio")
}

/// The sound outputs' names, by device number (Windows cuts them at 31 characters).
fn device_names() -> Vec<String> {
    (0..unsafe { waveOutGetNumDevs() })
        .map(|id| {
            let mut caps: WaveOutCaps = unsafe { std::mem::zeroed() };
            unsafe { waveOutGetDevCapsW(id as usize, &mut caps, size_of::<WaveOutCaps>() as u32) };
            let end = caps.name.iter().position(|&c| c == 0).unwrap_or(caps.name.len());
            String::from_utf16_lossy(&caps.name[..end])
        })
        .collect()
}

/// The device whose name holds `name`, else Windows' default.
fn device(name: &str) -> u32 {
    let names = device_names();
    match pick_device(&names, name) {
        Some(id) => {
            eprintln!("[AUDIO] output: {}", names[id as usize]);
            id
        }
        None => {
            eprintln!("[AUDIO] no output called \"{name}\", so Windows' default; there are: {}", names.join(", "));
            WAVE_MAPPER
        }
    }
}

fn pick_device(names: &[String], name: &str) -> Option<u32> {
    let name = name.to_lowercase();
    names.iter().position(|n| n.to_lowercase().contains(&name)).map(|i| i as u32)
}

/// The output (kbluray.conf's audio_device, else Windows' default) and how many channels to
/// send it: audio_channels, else what Windows' speaker setup for it has (stereo, 5.1, 7.1).
/// The decoder mixes every track to that, so a film plays in the same layout throughout.
pub fn output() -> (u32, usize) {
    let config = crate::config::get();
    let device = config.audio_device.as_deref().map_or(WAVE_MAPPER, device);
    let speakers = unsafe { speaker_channels(device) };
    let mut channels = config.audio_channels.unwrap_or(match speakers {
        Some(8..) => 8,
        Some(6 | 7) => 6,
        _ => 2,
    });
    let query = |channels| unsafe { waveOutOpen(ptr::null_mut(), device, &wave_format(channels), 0, 0, WAVE_FORMAT_QUERY) == 0 };
    if channels > 2 && !query(channels) {
        eprintln!("[AUDIO] the output won't take {}, so stereo", layout_name(channels));
        channels = 2;
    }
    let setup = speakers.map_or("unknown".into(), |n| layout_name(n as usize));
    eprintln!("[AUDIO] playing {} (Windows' speaker setup: {setup})", layout_name(channels));
    (device, channels)
}

pub fn layout_name(channels: usize) -> String {
    match channels {
        1 => "mono".into(),
        2 => "stereo".into(),
        6 => "5.1".into(),
        8 => "7.1".into(),
        n => format!("{n} channels"),
    }
}

/// 48 kHz 16-bit PCM in `channels`: 6 is 5.1 and 8 is 7.1, in FFmpeg's default layouts
/// for those counts (side surrounds; 7.1 adds the back pair), which kbdec mixes to.
fn wave_format(channels: usize) -> WaveFormat {
    let block_align = channels as u16 * 2;
    let extensible = channels > 2;
    WaveFormat {
        format_tag: if extensible { WAVE_FORMAT_EXTENSIBLE } else { WAVE_FORMAT_PCM },
        channels: channels as u16,
        samples_per_sec: RATE as u32,
        avg_bytes_per_sec: RATE as u32 * block_align as u32,
        block_align,
        bits_per_sample: 16,
        size: if extensible { 22 } else { 0 },
        valid_bits: 16,
        channel_mask: if channels == 8 { 0x63F } else { 0x60F }, // FL FR FC LFE (BL BR) SL SR
        sub_format: KSDATAFORMAT_SUBTYPE_PCM,
    }
}

/// How many channels Windows mixes `device`'s sound to: its speaker setup in Sound settings.
unsafe fn speaker_channels(device: u32) -> Option<u16> {
    unsafe {
        let init = CoInitializeEx(ptr::null_mut(), COINIT_MULTITHREADED); // fails harmlessly on an STA thread
        let mut enumerator: Com = ptr::null_mut();
        CoCreateInstance(&CLSID_MM_DEVICE_ENUMERATOR, ptr::null_mut(), CLSCTX_ALL, &IID_IMM_DEVICE_ENUMERATOR, &mut enumerator);
        let mut endpoint: Com = ptr::null_mut();
        if !enumerator.is_null() && device == WAVE_MAPPER {
            // IMMDeviceEnumerator::GetDefaultAudioEndpoint(eRender, eConsole)
            method::<unsafe extern "system" fn(Com, u32, u32, *mut Com) -> i32>(enumerator, 4)(enumerator, 0, 0, &mut endpoint);
        } else if let Some(id) = endpoint_id(device).filter(|_| !enumerator.is_null()) {
            method::<unsafe extern "system" fn(Com, *const u16, *mut Com) -> i32>(enumerator, 5)(enumerator, id.as_ptr(), &mut endpoint); // GetDevice
        }
        let mut client: Com = ptr::null_mut();
        if !endpoint.is_null() {
            // IMMDevice::Activate(IAudioClient)
            method::<unsafe extern "system" fn(Com, *const Guid, u32, *mut c_void, *mut Com) -> i32>(endpoint, 3)(endpoint, &IID_IAUDIO_CLIENT, CLSCTX_ALL, ptr::null_mut(), &mut client);
        }
        let mut format: *mut WaveFormat = ptr::null_mut();
        if !client.is_null() {
            method::<unsafe extern "system" fn(Com, *mut *mut WaveFormat) -> i32>(client, 8)(client, &mut format); // GetMixFormat
        }
        let channels = (!format.is_null()).then(|| (*format).channels);
        CoTaskMemFree(format.cast());
        [client, endpoint, enumerator].into_iter().for_each(|object| release(object));
        if init >= 0 {
            CoUninitialize();
        }
        channels
    }
}

/// The ID Windows' audio endpoints know waveOut device `device` by, 0-terminated.
unsafe fn endpoint_id(device: u32) -> Option<Vec<u16>> {
    let handle = device as usize as Handle;
    let mut bytes = 0u32;
    unsafe {
        if waveOutMessage(handle, DRV_QUERYFUNCTIONINSTANCEIDSIZE, &mut bytes as *mut u32 as usize, 0) != 0 || bytes < 2 {
            return None;
        }
        let mut id = vec![0u16; bytes as usize / 2];
        (waveOutMessage(handle, DRV_QUERYFUNCTIONINSTANCEID, id.as_mut_ptr() as usize, bytes as usize) == 0).then_some(id)
    }
}

/// Method `slot` of a COM object's table, as an `F` (an `unsafe extern "system" fn`).
unsafe fn method<F: Copy>(object: Com, slot: usize) -> F {
    unsafe { std::mem::transmute_copy(&*(*object).add(slot)) }
}

unsafe fn release(object: Com) {
    if !object.is_null() {
        unsafe { method::<unsafe extern "system" fn(Com) -> u32>(object, 2)(object) };
    }
}

fn play(audio: &Audio) {
    unsafe {
        let event = CreateEventW(ptr::null_mut(), 0, 0, ptr::null());
        let (device, channels) = (audio.device, audio.channels);
        let mut wave: Handle = ptr::null_mut();
        if waveOutOpen(&mut wave, device, &wave_format(channels), event as usize, 0, CALLBACK_EVENT) != 0 {
            eprintln!("[AUDIO] no output device; video runs on the wall clock");
            CloseHandle(event);
            run_dry(audio);
            return;
        }
        let mut buffers: Vec<Vec<i16>> = (0..SLOTS).map(|_| vec![0; SLOT_FRAMES * channels]).collect();
        let mut headers: Vec<WaveHdr> = buffers.iter_mut().map(|b| WaveHdr { data: b.as_mut_ptr().cast(), ..std::mem::zeroed() }).collect();
        let header_size = size_of::<WaveHdr>() as u32;
        let mut busy = [false; SLOTS];
        let mut written = 0u64; // frames handed to the device
        let mut position = 0u64; // the device's position counter, without its 32-bit wrap
        let mut timeline = VecDeque::new();
        let mut paused = false;
        // Sound effects get a stream of their own, stereo as they come: they play while the
        // film is paused, and don't wait behind its buffers.
        let mut effect_wave: Handle = ptr::null_mut();
        if waveOutOpen(&mut effect_wave, device, &wave_format(2), 0, 0, CALLBACK_NULL) != 0 {
            eprintln!("[AUDIO] no second stream for the disc's sound effects");
            effect_wave = ptr::null_mut();
        }
        let mut effect_samples: Vec<i16>; // the device reads it until done
        let mut effect_header: WaveHdr = std::mem::zeroed();
        let mut effect_busy = false;
        while !audio.is_closed() {
            if let Some(samples) = audio.take_effect().filter(|s| !s.is_empty() && !effect_wave.is_null()) {
                if effect_busy {
                    waveOutReset(effect_wave); // cuts off the one before
                    waveOutUnprepareHeader(effect_wave, &mut effect_header, header_size);
                }
                effect_samples = samples;
                effect_header = WaveHdr { data: effect_samples.as_mut_ptr().cast(), buffer_length: (effect_samples.len() * 2) as u32, ..std::mem::zeroed() };
                waveOutPrepareHeader(effect_wave, &mut effect_header, header_size);
                waveOutWrite(effect_wave, &mut effect_header, header_size);
                effect_busy = true;
            }
            if audio.paused.load(Relaxed) != paused {
                paused = !paused;
                if paused {
                    waveOutPause(wave)
                } else {
                    waveOutRestart(wave)
                };
            }
            if paused {
                WaitForSingleObject(event, 10);
                continue;
            }
            if audio.skipped.swap(false, Relaxed) {
                waveOutReset(wave); // returns every buffer, and the position goes back to 0
                written = 0;
                position = 0;
                timeline.clear();
                *audio.clock.lock().unwrap() = None; // in case it was published since flush()
            }
            for (i, h) in headers.iter_mut().enumerate() {
                if busy[i] {
                    // the driver sets WHDR_DONE from its own thread
                    if ptr::read_volatile(&h.flags) & WHDR_DONE == 0 {
                        continue;
                    }
                    waveOutUnprepareHeader(wave, h, header_size);
                    busy[i] = false;
                }
                let n = audio.take(&mut buffers[i], written, &mut timeline);
                if n == 0 {
                    continue;
                }
                h.buffer_length = (n * channels * 2) as u32;
                h.flags = 0;
                waveOutPrepareHeader(wave, h, header_size);
                waveOutWrite(wave, h, header_size);
                busy[i] = true;
                written += n as u64;
            }
            let mut time = MmTime { kind: TIME_SAMPLES, value: [0; 2] };
            waveOutGetPosition(wave, &mut time, size_of::<MmTime>() as u32);
            // The 32-bit counter wraps after 24.8 h in samples, 6.2 h in bytes.
            position = widen(position, time.value[0]);
            let played = match time.kind {
                TIME_BYTES => position / (channels as u64 * 2),
                _ => position,
            };
            audio.publish(played, written, &mut timeline);
            WaitForSingleObject(event, 10);
        }
        waveOutReset(wave); // returns every queued buffer
        for (i, h) in headers.iter_mut().enumerate() {
            if busy[i] {
                waveOutUnprepareHeader(wave, h, header_size);
            }
        }
        waveOutClose(wave);
        if !effect_wave.is_null() {
            waveOutReset(effect_wave);
            if effect_busy {
                waveOutUnprepareHeader(effect_wave, &mut effect_header, header_size);
            }
            waveOutClose(effect_wave);
        }
        CloseHandle(event);
    }
}

/// The next reading of a 32-bit counter that only counts up, given the widened last one.
fn widen(last: u64, raw: u32) -> u64 {
    let next = (last & !0xFFFF_FFFF) | raw as u64;
    if next < last { next + (1 << 32) } else { next }
}

/// Without a device: takes the queue at a device's pace, so the demux thread never
/// waits for ever. No clock is published: frames go by the wall clock.
fn run_dry(audio: &Audio) {
    let mut slot = vec![0i16; SLOT_FRAMES * audio.channels];
    let mut timeline = VecDeque::new();
    while !audio.is_closed() {
        if !audio.paused.load(Relaxed) {
            audio.take(&mut slot, 0, &mut timeline);
            timeline.clear();
        }
        thread::sleep(Duration::from_millis(SLOT_FRAMES as u64 * 1000 / RATE as u64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_are_picked_by_part_of_their_name() {
        let names = ["Speakers (Realtek(R) Audio)".to_string(), "TV (NVIDIA High Definition".to_string()];
        assert_eq!(pick_device(&names, "nvidia"), Some(1));
        assert_eq!(pick_device(&names, "Speakers"), Some(0));
        assert_eq!(pick_device(&names, "headphones"), None);
        assert!(device_names().iter().all(|n| !n.contains('\0')));
    }

    #[test]
    fn the_position_counter_wraps_into_64_bits() {
        assert_eq!(widen(0, 5), 5);
        assert_eq!(widen(u32::MAX as u64 - 1, 3), (1 << 32) + 3);
        assert_eq!(widen((1 << 32) + 3, 10), (1 << 32) + 10);
        assert_eq!(widen(7 << 32, 0), 7 << 32);
    }

    #[test]
    fn without_a_device_the_queue_still_drains() {
        let audio = Audio::new();
        assert!(audio.push(0, &vec![0i16; (RATE * 5) as usize], 0, || false)); // 2.5 s: past MAX_QUEUED
        let dry = {
            let audio = audio.clone();
            thread::spawn(move || run_dry(&audio))
        };
        assert!(audio.push(2_500_000, &[0; 960], 0, || false), "room comes, the push returns");
        assert!(audio.clock().is_none(), "no device: the wall clock");
        audio.close();
        dry.join().unwrap();
    }

    fn reading(audio: &Audio) -> (i64, bool) {
        let c = audio.clock.lock().unwrap().unwrap();
        (c.pts_us, c.running)
    }

    #[test]
    fn device_position_maps_to_chunk_timestamps() {
        let audio = Audio::new();
        audio.push(1_000_000, &[0; 480 * 2], 0, || false); // 10 ms at 1.0 s
        audio.push(5_000_000_000, &[0; 960 * 2], 0, || false); // 20 ms at 5000 s: a broken timestamp
        let mut timeline = VecDeque::new();
        let mut slot = vec![0i16; 960 * 2];

        assert_eq!(audio.take(&mut slot, 0, &mut timeline), 960); // all of the first, half the second
        audio.publish(240, 960, &mut timeline);
        assert_eq!(reading(&audio), (1_005_000, true));
        audio.publish(720, 960, &mut timeline);
        assert_eq!(reading(&audio), (5_000_005_000, true));

        assert_eq!(audio.take(&mut slot, 960, &mut timeline), 480); // the rest of the second
        audio.publish(1200, 1440, &mut timeline);
        assert_eq!(reading(&audio), (5_000_015_000, true));

        audio.publish(1440, 1440, &mut timeline); // the device ran dry
        assert_eq!(reading(&audio), (5_000_015_000, false));
        assert_eq!(audio.clock(), Some(5_000_015_000)); // held while within STALL_GRACE_US
    }

    #[test]
    fn clip_joins_are_filled_with_silence_or_trimmed() {
        let audio = Audio::new();
        audio.push(1_000_000, &[1; 480 * 2], 0, || false); // 1.000 - 1.010 s
        audio.push(1_110_000, &[2; 480 * 2], 0, || false); // 100 ms gap: filled with silence
        audio.push(1_090_000, &[3; 1920 * 2], 0, || false); // 1.090 - 1.130 s: the first 30 ms overlap
        audio.push(1_100_000, &[4; 480 * 2], 0, || false); // entirely covered already: dropped
        let q = audio.queue.lock().unwrap();
        let chunks: Vec<(i64, usize, i16)> = q.chunks.iter().map(|c| (c.pts_us, c.frames(), c.samples.first().copied().unwrap_or(0))).collect();
        assert_eq!(chunks, [(1_000_000, 480, 1), (1_010_000, 4800, 0), (1_110_000, 480, 2), (1_120_000, 480, 3)]);
        assert_eq!(q.end_pts, Some(1_130_000));
        assert_eq!(q.frames, 480 * 3); // the filler doesn't count towards the queue limit
        drop(q);
        audio.push(601_130_000, &[5; 4], 0, || false); // 10 minutes of picture without sound: filled too
        assert_eq!(audio.queue.lock().unwrap().chunks.iter().rev().nth(1).map(|c| (c.pts_us, c.frames(), c.samples.len())), Some((1_130_000, 28_800_000, 0)));
    }

    #[test]
    fn silence_fills_the_gap_as_it_plays() {
        let audio = Audio::new();
        audio.push(0, &[1; 2], 0, || false); // 1 frame
        audio.push(30_000, &[2; 2], 0, || false); // 30 ms on: 1439 frames of silence between
        let mut out = vec![7i16; 1441 * 2];
        let mut timeline = VecDeque::new();
        assert_eq!(audio.take(&mut out, 0, &mut timeline), 1441);
        assert_eq!((out[0], out[2], out[2878], out[2880]), (1, 0, 0, 2));
        assert_eq!(timeline, [(0, 0, 0), (1, 20, 0), (1440, 30_000, 0)]);
    }

    #[test]
    fn a_starving_video_decoder_lets_audio_queue_further() {
        let audio = Audio::new();
        let (two_and_a_half, half_second) = (vec![0i16; (RATE * 5) as usize], vec![0i16; RATE as usize]);
        assert!(audio.push(0, &two_and_a_half, 0, || false));
        assert!(audio.push(2_500_000, &half_second, 0, || true), "past MAX_QUEUED without blocking");
        assert_eq!(audio.queue.lock().unwrap().frames, (RATE * 3) as usize);
    }

    #[test]
    fn volume_scales_and_clips() {
        let audio = Audio::new();
        audio.set_volume(150);
        audio.push(0, &[1000, -1000, 30000, -30000], 0, || false);
        let mut out = [0i16; 4];
        assert_eq!(audio.take(&mut out, 0, &mut VecDeque::new()), 2);
        assert_eq!(out, [1500, -1500, 32767, -32768]);
        audio.set_volume(999);
        assert_eq!(audio.volume(), MAX_VOLUME);
    }

    #[test]
    fn sound_effects_stay_apart_from_the_film_audio() {
        let audio = Audio::new();
        audio.push(1_000_000, &[100; 4], 0, || false); // 2 frames of film audio
        audio.set_volume(50);
        audio.play_effect(vec![1000; 8]);
        audio.play_effect(vec![10000; 8]); // cuts off the one before
        let mut out = [7i16; 12];
        assert_eq!(audio.take(&mut out, 0, &mut VecDeque::new()), 2, "the film's audio alone");
        assert_eq!(out[..4], [50; 4]);
        assert_eq!(audio.take_effect(), Some(vec![5000; 8]), "at the volume set");
        assert_eq!(audio.take_effect(), None);
    }

    #[test]
    fn audio_waiting_for_room_when_the_user_skips_is_dropped() {
        let audio = Audio::new();
        let second = vec![0i16; (RATE * 2) as usize];
        for s in 0..3 {
            assert!(audio.push(s * 1_000_000, &second, 0, || false)); // 3 s: past MAX_QUEUED
        }
        let waiting = {
            let (audio, second) = (audio.clone(), second.clone());
            std::thread::spawn(move || audio.push(3_000_000, &second, 0, || false))
        };
        std::thread::sleep(Duration::from_millis(100)); // nothing plays: it waits for room
        audio.flush();
        assert!(waiting.join().unwrap());
        assert_eq!(audio.queue.lock().unwrap().frames, 0, "from before the skip");
    }

    #[test]
    fn flush_drops_the_queue_and_its_join_point() {
        let audio = Audio::new();
        audio.push(0, &[1; 960], 0, || false);
        audio.flush();
        audio.push(5_000_000, &[2; 4], 0, || false); // far later: no gap filling from before the flush
        let mut out = [0i16; 8];
        assert_eq!(audio.take(&mut out, 0, &mut VecDeque::new()), 0, "held until released");
        audio.start_at(None);
        assert_eq!(audio.take(&mut out, 0, &mut VecDeque::new()), 2);
        assert_eq!(out[..4], [2; 4]);
    }

    #[test]
    fn a_skip_keeps_the_audio_read_after_it() {
        let audio = Audio::new();
        audio.push(0, &[1; 960], 0, || false);
        audio.push(10_000, &[2; 960], 1, || false); // read after skip 1, before the skip is seen
        audio.flush_before(1);
        let q = audio.queue.lock().unwrap();
        assert_eq!((q.chunks.iter().map(|c| c.pts_us).collect::<Vec<_>>(), q.frames), (vec![10_000], 480));
    }

    #[test]
    fn a_new_playlists_audio_waits_for_its_picture() {
        let audio = Audio::new();
        audio.push(0, &[1; 4], 0, || false);
        audio.new_segment();
        audio.push(1_000_000, &[2; 960], 0, || false); // 10 ms from 1.000 s
        let mut out = [0i16; 960];
        assert_eq!(audio.take(&mut out, 0, &mut VecDeque::new()), 2, "the old audio plays out, the new waits");
        assert!(audio.waiting());
        audio.release(1, Some(1_005_000));
        assert!(!audio.waiting());
        assert_eq!(audio.take(&mut out, 0, &mut VecDeque::new()), 240, "from the picture on");
        audio.push(1_010_000, &[2; 960], 0, || false); // the rest of playlist 1, then playlist 2 overlapping it
        audio.new_segment();
        audio.push(1_015_000, &[4; 960], 0, || false);
        let mut timeline = VecDeque::new();
        assert_eq!(audio.take(&mut out[..4], 0, &mut timeline), 2, "1 plays on while 2 waits");
        audio.publish(1, 2, &mut timeline);
        assert_eq!((audio.clock(), audio.clock_for(1).is_some(), audio.clock_for(2)), (None, true, None), "1's audio times 1's pictures while 2 waits");
        audio.release(2, Some(1_015_000));
        assert_eq!(audio.clock(), None, "1's audio still in the device doesn't time 2's picture");
        assert_eq!(audio.take(&mut out, 2, &mut timeline), 480, "1's rest is cut, 2 plays whole from its picture");
        assert_eq!((out[0], timeline.back().copied()), (4, Some((2, 1_015_000, 2))));
        audio.publish(3, 482, &mut timeline);
        assert_eq!(audio.clock().map(|c| c / 1000), Some(1_015), "2's own audio times it");
        audio.new_segment();
        audio.push(5_000_000, &[3; 4], 0, || false); // far later: no silence filled in before it
        audio.release_all(); // no picture coming
        assert_eq!(audio.take(&mut out, 0, &mut VecDeque::new()), 2);
    }

    #[test]
    fn audio_starts_at_the_picture_after_a_skip() {
        let audio = Audio::new();
        audio.flush();
        // Two 10 ms chunks (480 frames each) from 1.000 s; the picture starts at 1.015 s.
        audio.push(1_000_000, &[1; 960], 0, || false);
        audio.push(1_010_000, &[2; 960], 0, || false);
        audio.start_at(Some(1_015_000));
        assert_eq!(audio.queue.lock().unwrap().frames, 240);
        let mut out = [0i16; 960];
        let mut timeline = VecDeque::new();
        assert_eq!(audio.take(&mut out, 0, &mut timeline), 240);
        assert_eq!(out[0], 2);
        assert_eq!(timeline[0], (0, 1_015_000, 0));
    }

    #[test]
    fn audio_arriving_after_the_picture_joins_where_it_is() {
        let audio = Audio::new();
        audio.flush();
        audio.start_at(Some(1_015_000)); // nothing queued yet: the audio comes later
        audio.push(1_000_000, &[1; 960], 0, || false); // all before the picture
        audio.push(1_010_000, &[2; 960], 0, || false); // from 1.015 s on plays
        audio.push(1_020_000, &[3; 960], 0, || false); // and everything after
        assert_eq!(audio.queue.lock().unwrap().frames, 240 + 480);
        let mut out = [0i16; 960];
        let mut timeline = VecDeque::new();
        audio.take(&mut out, 0, &mut timeline);
        assert_eq!((out[0], timeline[0]), (2, (0, 1_015_000, 0)));
    }

    #[test]
    fn audio_dropped_before_the_picture_leaves_no_silence() {
        let audio = Audio::new();
        audio.flush();
        audio.push(1_000_000, &[1; 960], 0, || false); // held, then all before the picture
        audio.start_at(Some(1_500_000));
        audio.push(1_500_000, &[2; 960], 0, || false);
        let mut out = [0i16; 960];
        let mut timeline = VecDeque::new();
        assert_eq!(audio.take(&mut out, 0, &mut timeline), 480);
        assert_eq!((out[0], timeline[0]), (2, (0, 1_500_000, 0)));
    }

    #[test]
    fn a_held_queue_drops_its_oldest_instead_of_blocking() {
        let audio = Audio::new();
        audio.flush();
        let second = vec![0i16; RATE as usize * 2];
        for s in 0..7 {
            assert!(audio.push(s * 1_000_000, &second, 0, || false)); // would block at MAX_QUEUED unheld
        }
        assert_eq!(audio.queue.lock().unwrap().chunks.front().unwrap().pts_us, 2_000_000);
        assert!(audio.queue.lock().unwrap().frames <= MAX_QUEUED + HELD_EXTRA);
        audio.new_segment();
        for s in 7..12 {
            assert!(audio.push(s * 1_000_000, &second, 0, || false));
        }
        let q = audio.queue.lock().unwrap();
        assert_eq!(q.chunks.iter().find(|c| c.segment == 1).unwrap().pts_us, 7_000_000, "a waiting playlist's audio is kept whole");
    }

    #[test]
    fn a_paused_clock_stands_still() {
        let audio = Audio::new();
        let two_seconds_ago = Instant::now() - Duration::from_secs(2);
        *audio.clock.lock().unwrap() = Some(ClockPoint { pts_us: 1_000_000, at: two_seconds_ago, running: true, segment: 0 });
        audio.set_paused(true);
        let frozen = audio.clock().unwrap();
        assert!((3_000_000..3_100_000).contains(&frozen));
        audio.publish(48_000, 96_000, &mut VecDeque::from([(0, 0, 0)])); // the device thread, late
        assert_eq!(audio.clock(), Some(frozen), "past STALL_GRACE_US too");
        audio.set_paused(false);
        assert_eq!(audio.clock(), Some(frozen), "held until the device plays again");
    }
}

// â”€â”€ waveOut (winmm) â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

type Handle = *mut c_void;

const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
const WAVE_FORMAT_PCM: u16 = 1;
const CALLBACK_EVENT: u32 = 0x0005_0000;
const CALLBACK_NULL: u32 = 0;
const WHDR_DONE: u32 = 0x1;
const TIME_SAMPLES: u32 = 0x2;
const TIME_BYTES: u32 = 0x4;

/// WAVEFORMATEXTENSIBLE; plain PCM (stereo) reads only up to `size`.
#[repr(C)]
struct WaveFormat {
    format_tag: u16,
    channels: u16,
    samples_per_sec: u32,
    avg_bytes_per_sec: u32,
    block_align: u16,
    bits_per_sample: u16,
    size: u16, // of what follows
    valid_bits: u16,
    channel_mask: u32,
    sub_format: Guid,
}

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

/// A COM object: a pointer to its table of methods.
type Com = *mut *const usize;

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const WAVE_FORMAT_QUERY: u32 = 0x1;
const KSDATAFORMAT_SUBTYPE_PCM: Guid = Guid(1, 0, 0x10, [0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]);
const DRV_QUERYFUNCTIONINSTANCEID: u32 = 0x811;
const DRV_QUERYFUNCTIONINSTANCEIDSIZE: u32 = 0x812;
const CLSID_MM_DEVICE_ENUMERATOR: Guid = Guid(0xBCDE0395, 0xE52F, 0x467C, [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E]);
const IID_IMM_DEVICE_ENUMERATOR: Guid = Guid(0xA95664D2, 0x9614, 0x4F35, [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6]);
const IID_IAUDIO_CLIENT: Guid = Guid(0x1CB9AD4C, 0xDBFA, 0x4C32, [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2]);
const CLSCTX_ALL: u32 = 0x17;
const COINIT_MULTITHREADED: u32 = 0;

#[repr(C)]
struct WaveHdr {
    data: *mut u8,
    buffer_length: u32,
    bytes_recorded: u32,
    user: usize,
    flags: u32,
    loops: u32,
    next: *mut WaveHdr,
    reserved: usize,
}

#[repr(C)]
struct WaveOutCaps {
    manufacturer: u16,
    product: u16,
    driver_version: u32,
    name: [u16; 32],
    formats: u32,
    channels: u16,
    reserved: u16,
    support: u32,
}

#[repr(C)]
struct MmTime {
    kind: u32,
    value: [u32; 2], // union; samples or bytes in the first word
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn waveOutOpen(wave: *mut Handle, device: u32, format: *const WaveFormat, callback: usize, instance: usize, flags: u32) -> u32;
    fn waveOutPrepareHeader(wave: Handle, header: *mut WaveHdr, size: u32) -> u32;
    fn waveOutUnprepareHeader(wave: Handle, header: *mut WaveHdr, size: u32) -> u32;
    fn waveOutWrite(wave: Handle, header: *mut WaveHdr, size: u32) -> u32;
    fn waveOutGetPosition(wave: Handle, time: *mut MmTime, size: u32) -> u32;
    fn waveOutReset(wave: Handle) -> u32;
    fn waveOutPause(wave: Handle) -> u32;
    fn waveOutRestart(wave: Handle) -> u32;
    fn waveOutClose(wave: Handle) -> u32;
    fn waveOutGetNumDevs() -> u32;
    fn waveOutGetDevCapsW(device: usize, caps: *mut WaveOutCaps, size: u32) -> u32;
    fn waveOutMessage(wave: Handle, message: u32, param1: usize, param2: usize) -> u32;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, model: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(class: *const Guid, outer: *mut c_void, context: u32, iid: *const Guid, object: *mut Com) -> i32;
    fn CoTaskMemFree(memory: *mut c_void);
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(attributes: *mut c_void, manual_reset: i32, initial: i32, name: *const u16) -> Handle;
    fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
}
