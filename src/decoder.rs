//! Decoding through kbdec.dll (our C layer over FFmpeg) on two threads: demux and audio,
//! and video. Video arrives up to a second ahead of its audio, so it gets its own
//! thread and a deep queue: a full frame queue mustn't stop the audio being demuxed.

use crate::audio::Audio;
use crate::feeder::{Segment, StreamReader};
use crate::overlay::Overlay;
use crate::pgs;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const FRAME_QUEUE: usize = 3;
/// Video packets queued: ~3 s more than the read-ahead, so the audio queue sets how far reading goes.
fn video_packets(cache_seconds: u64) -> usize {
    (cache_seconds as usize + 3) * 24
}
/// Below this many video packets (~1/3 s), audio may read further ahead.
const VIDEO_STARVING_BELOW: usize = 8;
const AVERROR_EOF: c_int = -0x2046_4F45; // FFERRTAG('E','O','F',' ')
const TRANSFER_PQ: c_int = 16; // H.273 SMPTE ST 2084: HDR10

/// How a frame's samples are laid out (kbdec's KB_* layouts).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Layout {
    /// 8-bit Y, U and V planes.
    I420,
    /// The same with 16-bit samples, 10 bits in the low bits (software-decoded 10-bit).
    I420P10,
    /// 8-bit Y, then U and V interleaved (GPU-decoded).
    Nv12,
    /// The same with 16-bit samples, 10 bits in the high bits (GPU-decoded 10-bit).
    P010,
}

impl Layout {
    fn from_kbdec(layout: c_int) -> Option<Layout> {
        [Layout::I420, Layout::I420P10, Layout::Nv12, Layout::P010].get(usize::try_from(layout).ok()?).copied()
    }

    pub fn sample_bytes(self) -> usize {
        if matches!(self, Layout::I420 | Layout::Nv12) { 1 } else { 2 }
    }

    /// Whether U and V share one plane.
    pub fn interleaved(self) -> bool {
        matches!(self, Layout::Nv12 | Layout::P010)
    }
}

/// The Y'CbCr matrix a frame was coded with.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Matrix {
    Bt601,
    Bt709,
    Bt2020,
}

pub struct Frame {
    pub pts_us: Option<i64>,
    pub width: usize,
    pub height: usize,
    /// The width it's shown at: SD pixels aren't square (720x480 is 873x480 for 16:9).
    pub display_width: usize,
    /// Coded as fields: 0 no, 1 top field first, 2 bottom field first.
    pub interlaced: u8,
    /// Decoded on the GPU (its layout no longer says: deinterlaced frames are I420).
    pub gpu: bool,
    pub layout: Layout,
    pub matrix: Matrix,
    /// HDR10: PQ-coded BT.2020, to be tone-mapped for an SDR screen.
    pub pq: bool,
    /// BT.2020 colour primaries (else BT.709's).
    pub bt2020: bool,
    /// HDR10+: the brightest light in this frame's scene, in nits.
    pub scene_nits: Option<u32>,
    /// HDR10: the film's brightest pixel (MaxCLL), else its mastering screen's peak, in nits.
    pub content_nits: Option<u32>,
    /// Where U and V sit, in luma pixels right and down of the middle of each 2x2 block.
    pub chroma_shift: (f32, f32),
    pub codec: Arc<str>, // "HEVC Main 10"
    /// The planes back to back, rows without padding: Y, then U and V (or UV).
    pub data: Vec<u8>,
    pub generation: u64, // see Decoder::generation
    pub segment: u64,    // playlists started so far (see Audio::new_segment)
}

impl Frame {
    /// The planes in `data`: bytes, width, height, and samples per pixel (2: U and V).
    pub fn planes(&self) -> Vec<(&[u8], usize, usize, usize)> {
        let mut rest = &self.data[..];
        plane_shapes(self.width, self.height, self.layout)
            .into_iter()
            .map(|(w, h, n)| {
                let (plane, after) = rest.split_at(w * h * n * self.layout.sample_bytes());
                rest = after;
                (plane, w, h, n)
            })
            .collect()
    }
}

/// Width, height and samples per pixel of each plane of a 4:2:0 frame.
fn plane_shapes(width: usize, height: usize, layout: Layout) -> Vec<(usize, usize, usize)> {
    let chroma = (width.div_ceil(2), height.div_ceil(2));
    if layout.interleaved() { vec![(width, height, 1), (chroma.0, chroma.1, 2)] } else { vec![(width, height, 1), (chroma.0, chroma.1, 1), (chroma.0, chroma.1, 1)] }
}

/// What's being decoded, for the info panel.
#[derive(Default, Clone)]
pub struct Info {
    pub audio: String,               // "Dolby Digital 5.1, 48 kHz"; empty before any
    pub audio_mixed: Option<String>, // ...and what it's mixed to, if not 48 kHz in its own channels
    pub video_kbps: u32,
    pub audio_kbps: u32, // the whole audio track's, e.g. TrueHD with its AC-3 core
}

pub struct Decoder {
    /// Decoded frames in presentation order. Dropping it stops the video thread.
    pub frames: Receiver<Frame>,
    /// Hand finished frames' buffers back here so they get reused.
    pub recycle: Sender<Vec<u8>>,
    /// The demux thread; it joins the video thread before closing kbdec.
    pub thread: JoinHandle<()>,
    /// Bumped at each skip: frames from an older generation are from before it.
    pub generation: Arc<AtomicU64>,
    pub info: Arc<Mutex<Info>>,
    restarting: Arc<AtomicBool>,    // the video decoder started over after a jump and has no picture yet
    video_queued: Arc<AtomicUsize>, // packets waiting for it
}

impl Decoder {
    /// A picture is on its way: the video decoder started over after a jump and has packets.
    pub fn picture_coming(&self) -> bool {
        self.restarting.load(Relaxed) && self.video_queued.load(Relaxed) > 0
    }
}

#[repr(C)]
struct KbVideoFrame {
    width: c_int,
    height: c_int,
    layout: c_int,
    colorspace: c_int, // H.273 matrix coefficients
    transfer: c_int,   // H.273 transfer characteristics
    planes: [*const u8; 3],
    strides: [c_int; 3],
    pts_us: i64,
    chroma_location: c_int, // AVChromaLocation
    codec: *const c_char,
    profile: *const c_char,
    sar_num: c_int, // the pixels' shape; 0:1 unknown, taken as square
    sar_den: c_int,
    interlaced: c_int,
    gpu: c_int,
    scene_nits: c_int,   // HDR10+ scene peak; 0 none
    content_nits: c_int, // HDR10: MaxCLL, else the mastering screen's peak; 0 none
    primaries: c_int,    // H.273 colour primaries; 0 from a kbdec.dll before them
}

#[repr(C)]
struct KbAudio {
    samples: *const i16,
    frames: c_int,
    pts_us: i64,
    codec: *const c_char,
    profile: *const c_char,
    channels: c_int,
    rate: c_int,
}

#[repr(C)]
struct KbData {
    data: *const u8,
    size: c_int,
    pts_us: i64,
}

type ReadFn = unsafe extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int;
type FreeFn = unsafe extern "C" fn(*mut c_void);

// kbdec, our C layer over FFmpeg (kbdec/kbdec.c).
crate::dll::c_api! {
    open = "kb_open": fn(ReadFn, *mut c_void, c_int, *mut c_char, c_int) -> *mut c_void;
    read = "kb_read": fn(*mut c_void, *mut *mut c_void, *mut KbAudio, c_int, *mut KbData, c_int) -> c_int;
    packet_free = "kb_packet_free": fn(*mut c_void);
    video_send = "kb_video_send": fn(*mut c_void, *mut c_void) -> c_int;
    video_receive = "kb_video_receive": fn(*mut c_void, *mut KbVideoFrame) -> c_int;
    video_flush = "kb_video_flush": fn(*mut c_void);
    bytes = "kb_bytes": fn(*mut c_void, *mut i64, *mut i64);
    audio_switch = "kb_audio_switch": fn(*mut c_void);
    close = "kb_close": fn(*mut c_void);
    options = "kb_options": fn(c_int, c_int);
}

/// The kbdec handle, shared: the demux thread uses its demuxer, the video thread its decoder.
#[derive(Clone, Copy)]
struct Kbdec(*mut c_void);
unsafe impl Send for Kbdec {}

/// A video packet on its way from the demux thread to the video thread.
struct Packet {
    ptr: *mut c_void,
    free: FreeFn,
    generation: u64,
    segment: u64,
}
unsafe impl Send for Packet {}

impl Packet {
    fn into_raw(mut self) -> *mut c_void {
        std::mem::replace(&mut self.ptr, ptr::null_mut())
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.free)(self.ptr) };
        }
    }
}

/// Starts decoding `reader`: audio to `audio`, frames to `Decoder::frames`, PG to `overlay`.
pub fn start(reader: StreamReader, audio: Arc<Audio>, overlay: Arc<Overlay>, cache_seconds: u64) -> Result<Decoder, String> {
    let api = API;
    let c = crate::config::get();
    unsafe { (api.options)(c.hwdec as c_int, c.deinterlace as c_int) };
    let (tx, frames) = mpsc::sync_channel(FRAME_QUEUE);
    let (recycle, free) = mpsc::channel();
    let generation = reader.skips();
    let info = Arc::new(Mutex::new(Info::default()));
    let (restarting, video_queued) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let (gen_, info_, restarting_, queued_) = (generation.clone(), info.clone(), restarting.clone(), video_queued.clone());
    let thread = thread::Builder::new()
        .name("demux".into())
        .spawn(move || demux(api, reader, (audio, overlay), (tx, free), gen_, info_, (restarting_, queued_), video_packets(cache_seconds)))
        .expect("spawn demux");
    Ok(Decoder { frames, recycle, thread, generation, info, restarting, video_queued })
}

#[allow(clippy::too_many_arguments)] // one thread's whole world, passed once at spawn
fn demux(
    api: Api, mut reader: StreamReader, (audio, overlay): (Arc<Audio>, Arc<Overlay>), (frames, free): (SyncSender<Frame>, Receiver<Vec<u8>>), generation: Arc<AtomicU64>, info: Arc<Mutex<Info>>,
    (restarting, queued): (Arc<AtomicBool>, Arc<AtomicUsize>), packet_queue: usize,
) {
    let mut err = [0 as c_char; 256];
    let reader_ptr = &mut reader as *mut StreamReader; // kbdec reads through it; so do we, between calls
    let opaque = reader_ptr as *mut c_void;
    let dec = Kbdec(unsafe { (api.open)(read_stream, opaque, audio.channels as c_int, err.as_mut_ptr(), err.len() as c_int) });
    if dec.0.is_null() {
        eprintln!("[DECODER] {}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
        return;
    }
    let (packets, packet_rx) = mpsc::sync_channel::<Option<Packet>>(packet_queue); // `queued` counts its packets
    let (gen_, queued_) = (generation.clone(), queued.clone());
    let video = thread::Builder::new().name("video".into()).spawn(move || decode_video(api, dec, packet_rx, frames, free, gen_, queued_, restarting)).expect("spawn video");

    let mut segment = 0; // playlists started so far (see Audio::new_segment)
    let mut audio_format = (ptr::null(), ptr::null(), 0, 0); // as last put in `info`
    let mut tally = (Instant::now(), 0i64, 0i64); // for bitrates: since when, video and audio bytes then
    let mut subtitles = pgs::Decoder::default();
    let mut subtitle_pid = 0;
    loop {
        let mut packet = ptr::null_mut();
        let mut pcm: KbAudio = unsafe { std::mem::zeroed() };
        let mut sub: KbData = unsafe { std::mem::zeroed() };
        let audio_pid = unsafe { (*reader_ptr).audio_pid() } as c_int;
        if unsafe { (*reader_ptr).take_audio_switch() } {
            // Another track picked: it cuts in at the picture on screen, from kbdec's backlog.
            audio.switch_track();
            unsafe { (api.audio_switch)(dec.0) };
        }
        if unsafe { (*reader_ptr).subtitle_pid() } != subtitle_pid {
            // Another stream (or none): what's queued from the old one goes.
            subtitle_pid = unsafe { (*reader_ptr).subtitle_pid() };
            subtitles.reset();
            overlay.flush_subtitles();
        }
        let ret = unsafe { (api.read)(dec.0, &mut packet, &mut pcm, audio_pid, &mut sub, subtitle_pid as c_int) };
        // Read before the skip's jump: dropped, rather than waiting for room in the queue.
        let data_generation = unsafe { (*reader_ptr).generation() };
        let stale = data_generation < generation.load(Relaxed);
        if matches!(ret, 1 | 2) && unsafe { (*reader_ptr).take_playlist() } {
            segment += 1;
            audio.new_segment(); // its audio waits for its first picture
        }
        match ret {
            1 if stale => unsafe { (api.packet_free)(packet) },
            2 | 4 if stale => {}
            1 => {
                let packet = Packet { ptr: packet, free: api.packet_free, generation: data_generation, segment };
                queued.fetch_add(1, Relaxed);
                if packets.send(Some(packet)).is_err() {
                    break; // the video thread is gone
                }
            }
            2 => {
                if audio_format != (pcm.codec, pcm.profile, pcm.channels, pcm.rate) {
                    audio_format = (pcm.codec, pcm.profile, pcm.channels, pcm.rate);
                    let channels = crate::audio::layout_name(pcm.channels as usize);
                    let mut info = info.lock().unwrap();
                    info.audio = format!("{} {channels}, {} kHz", codec_name(pcm.codec, pcm.profile), pcm.rate / 1000);
                    info.audio_mixed = (pcm.channels as usize != audio.channels || pcm.rate != 48000).then(|| crate::audio::layout_name(audio.channels));
                }
                let samples = unsafe { std::slice::from_raw_parts(pcm.samples, pcm.frames as usize * audio.channels) };
                if !audio.push(pcm.pts_us, samples, data_generation, || queued.load(Relaxed) < VIDEO_STARVING_BELOW) {
                    break; // shutting down
                }
            }
            4 => {
                let data = if sub.size > 0 { unsafe { std::slice::from_raw_parts(sub.data, sub.size as usize) } } else { &[] };
                if let Some(c) = subtitles.push(sub.pts_us, data) {
                    overlay.add_subtitle(c);
                }
            }
            3 if unsafe { (*reader_ptr).take_flush() } => {
                // A skip: frames and audio from before it are gone already; subtitles go here.
                subtitles.reset();
                overlay.flush_subtitles();
            }
            3 => {
                subtitles.reset(); // a display set cut off at the jump
                if packets.send(None).is_err() {
                    break; // a jump: the video thread drains and resets its decoder
                }
            }
            0 => {
                let _ = packets.send(None); // let the video decoder drain
                break;
            }
            e => {
                eprintln!("[DECODER] demuxing stopped with FFmpeg error {e}");
                break;
            }
        }
        let elapsed = tally.0.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let (mut video, mut audio) = (0, 0);
            unsafe { (api.bytes)(dec.0, &mut video, &mut audio) };
            let kbps = |bytes: i64| (bytes as f64 * 8.0 / 1000.0 / elapsed.as_secs_f64()) as u32;
            let mut info = info.lock().unwrap();
            (info.video_kbps, info.audio_kbps) = (kbps(video - tally.1), kbps(audio - tally.2));
            tally = (Instant::now(), video, audio);
        }
    }
    drop(packets);
    let _ = video.join();
    unsafe { (api.close)(dec.0) };
    // `reader` drops after this, which is what lets the feeder thread finish.
}

/// Decodes video packets; None (a jump, or the end) drains the decoder and resets it.
#[allow(clippy::too_many_arguments)] // one thread's whole world, passed once at spawn
fn decode_video(
    api: Api, dec: Kbdec, packets: Receiver<Option<Packet>>, frames: SyncSender<Frame>, free: Receiver<Vec<u8>>, generation: Arc<AtomicU64>, queued: Arc<AtomicUsize>, restarting: Arc<AtomicBool>,
) {
    let mut f: KbVideoFrame = unsafe { std::mem::zeroed() };
    let mut named = (ptr::null(), ptr::null()); // the codec and profile `codec` names
    let mut codec: Arc<str> = Arc::from("");
    let mut warned_format = false;
    let mut fed_generation = 0;
    let mut segment = 0; // the playlist count of the packets fed since the last reset
    while let Ok(packet) = packets.recv() {
        if let Some(p) = &packet {
            queued.fetch_sub(1, Relaxed);
            if p.generation < generation.load(Relaxed) {
                continue;
            }
            if p.generation != fed_generation {
                unsafe { (api.video_flush)(dec.0) }; // drop the frames it holds from before
                fed_generation = p.generation;
            }
            segment = p.segment;
        }
        let raw = packet.map_or(ptr::null_mut(), Packet::into_raw);
        unsafe { (api.video_send)(dec.0, raw) };
        loop {
            let ret = unsafe { (api.video_receive)(dec.0, &mut f) };
            if ret != 1 {
                if ret < 0 && ret != AVERROR_EOF {
                    eprintln!("[DECODER] video decoding error {ret}");
                }
                if raw.is_null() {
                    unsafe { (api.video_flush)(dec.0) };
                    restarting.store(true, Relaxed);
                }
                break;
            }
            // Blu-ray video is all 4:2:0, 8-bit (BD) or 10-bit (UHD).
            let Some(layout) = Layout::from_kbdec(f.layout) else {
                if !warned_format {
                    eprintln!("[DECODER] skipping frames in a layout the window can't draw");
                    warned_format = true;
                }
                continue;
            };
            let (width, height) = (f.width as usize, f.height as usize);
            let size: usize = plane_shapes(width, height, layout).iter().map(|(w, h, n)| w * h * n).sum::<usize>() * layout.sample_bytes();
            let mut data = free.try_recv().ok().filter(|b: &Vec<u8>| b.len() == size).unwrap_or_else(|| vec![0; size]);
            unsafe { copy_planes(&f, layout, &mut data) };
            let matrix = match f.colorspace {
                1 => Matrix::Bt709,
                5 | 6 => Matrix::Bt601,
                9 | 10 => Matrix::Bt2020,
                _ if height > 1080 => Matrix::Bt2020,
                _ if height >= 720 => Matrix::Bt709,
                _ => Matrix::Bt601,
            };
            // H.273 primaries: 9 BT.2020; unspecified (2, or 0) goes by the matrix.
            let bt2020 = match f.primaries {
                9 => true,
                0 | 2 => matrix == Matrix::Bt2020,
                _ => false,
            };
            let pts_us = (f.pts_us != i64::MIN).then_some(f.pts_us);
            // AVChromaLocation 0..6: unspecified (MPEG's left), left, center, top left, top, bottom left, bottom.
            let chroma_shift = (
                if matches!(f.chroma_location, 2 | 4 | 6) { 0.0 } else { 0.5 },
                match f.chroma_location {
                    3 | 4 => 0.5,
                    5 | 6 => -0.5,
                    _ => 0.0,
                },
            );
            if named != (f.codec, f.profile) {
                named = (f.codec, f.profile);
                codec = codec_name(f.codec, f.profile).into();
            }
            let pq = f.transfer == TRANSFER_PQ;
            let codec = codec.clone();
            let display_width = display_width(width, f.sar_num, f.sar_den);
            let interlaced = f.interlaced as u8;
            let gpu = f.gpu != 0;
            let scene_nits = (f.scene_nits > 0).then_some(f.scene_nits as u32);
            let content_nits = (f.content_nits > 0).then_some(f.content_nits as u32);
            let frame =
                Frame { pts_us, width, height, display_width, interlaced, gpu, layout, matrix, pq, bt2020, scene_nits, content_nits, chroma_shift, codec, data, generation: fed_generation, segment };
            restarting.store(false, Relaxed);
            if frames.send(frame).is_err() {
                return; // nobody is showing frames any more
            }
        }
    }
}

/// FFmpeg's codec and profile names (either may be null) as discs say them: "HEVC Main 10".
fn codec_name(codec: *const c_char, profile: *const c_char) -> String {
    let text = |p: *const c_char| if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() };
    let (codec, profile) = (text(codec), text(profile));
    let name = match codec.as_str() {
        "hevc" => "HEVC",
        "h264" => "H.264",
        "vc1" => "VC-1",
        "mpeg2video" => "MPEG-2",
        "ac3" => "Dolby Digital",
        "eac3" => "Dolby Digital Plus",
        "pcm_bluray" => "LPCM",
        "dts" if !profile.is_empty() => return profile, // "DTS-HD MA", "DTS"
        "dts" => "DTS",
        other => other,
    };
    if profile.is_empty() { name.into() } else { format!("{name} {profile}") }
}

/// The width a row is shown at for pixels `sar_num`:`sar_den` wide (nonsense: square).
fn display_width(width: usize, sar_num: c_int, sar_den: c_int) -> usize {
    match (usize::try_from(sar_num), usize::try_from(sar_den)) {
        (Ok(num @ 1..), Ok(den @ 1..)) => (width * num + den / 2) / den,
        _ => width,
    }
}

/// kbdec's read callback: bytes read, 0 at the end, -1 at a jump.
unsafe extern "C" fn read_stream(opaque: *mut c_void, buf: *mut u8, size: c_int) -> c_int {
    let reader = unsafe { &mut *(opaque as *mut StreamReader) };
    let buf = unsafe { std::slice::from_raw_parts_mut(buf, size.max(0) as usize) };
    match reader.read_segment(buf) {
        Segment::Data(n) => n as c_int,
        Segment::Break => -1,
        Segment::End => 0,
    }
}

/// Copies `f`'s planes into `out` (sized for them) without their row padding.
unsafe fn copy_planes(f: &KbVideoFrame, layout: Layout, out: &mut [u8]) {
    let mut at = 0;
    for (i, (w, h, n)) in plane_shapes(f.width as usize, f.height as usize, layout).into_iter().enumerate() {
        let row_bytes = w * n * layout.sample_bytes();
        for y in 0..h {
            let row = unsafe { std::slice::from_raw_parts(f.planes[i].offset(y as isize * f.strides[i] as isize), row_bytes) };
            out[at..at + row_bytes].copy_from_slice(row);
            at += row_bytes;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planes_are_copied_without_padding_and_split_back() {
        // 4x2 NV12 with rows padded to 8 bytes: Y rows 1,2,3,4 / 5,6,7,8; one UV row.
        let y = [1u8, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0];
        let uv = [10u8, 20, 30, 40, 0, 0, 0, 0];
        let f = KbVideoFrame {
            width: 4,
            height: 2,
            layout: 2,
            colorspace: 1,
            transfer: 1,
            planes: [y.as_ptr(), uv.as_ptr(), ptr::null()],
            strides: [8, 8, 0],
            pts_us: 0,
            chroma_location: 0,
            codec: ptr::null(),
            profile: ptr::null(),
            sar_num: 0,
            sar_den: 1,
            interlaced: 0,
            gpu: 0,
            scene_nits: 0,
            content_nits: 0,
            primaries: 1,
        };
        let layout = Layout::from_kbdec(f.layout).unwrap();
        assert_eq!(layout, Layout::Nv12);
        assert_eq!(display_width(720, 10, 11), 655, "SD 4:3"); // 654.5: ITU's 704 active pixels are 4:3
        assert_eq!(display_width(720, 40, 33), 873, "SD 16:9");
        assert_eq!(display_width(1920, 0, 1), 1920, "unknown: square");
        let mut data = vec![0u8; 12];
        unsafe { copy_planes(&f, layout, &mut data) };
        assert_eq!(data, [1, 2, 3, 4, 5, 6, 7, 8, 10, 20, 30, 40]);
        let frame = Frame {
            pts_us: None,
            width: 4,
            height: 2,
            display_width: 4,
            interlaced: 0,
            gpu: false,
            layout,
            matrix: Matrix::Bt709,
            pq: false,
            bt2020: false,
            scene_nits: None,
            content_nits: None,
            chroma_shift: (0.5, 0.0),
            codec: Arc::from(""),
            data,
            generation: 0,
            segment: 0,
        };
        let planes = frame.planes();
        assert_eq!((planes[0].0, planes[0].1, planes[0].2, planes[0].3), (&[1u8, 2, 3, 4, 5, 6, 7, 8][..], 4, 2, 1));
        assert_eq!((planes[1].0, planes[1].1, planes[1].2, planes[1].3), (&[10u8, 20, 30, 40][..], 2, 1, 2));
        assert_eq!(Layout::from_kbdec(-1), None);
    }
}
