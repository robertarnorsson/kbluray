//! libbluray's graphics planes, subtitles (PG) and menus (IG). It draws them at read
//! time, seconds ahead of the picture, so changes from the stream wait for their frame;
//! changes from user input, animations and BD-J show at once.

use crate::bluray::{BdArgbOverlay, BdOverlay, BdPaletteEntry};
use crate::pgs::Composition;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A plane's size until libbluray's INIT gives it: the video's (720p discs: 1280x720).
const WIDTH: usize = 1920;
const HEIGHT: usize = 1080;
/// libbluray's plane numbers, drawn in this order.
pub const PLANE_PG: usize = 0;
pub const PLANE_IG: usize = 1;

/// Changes waiting for their frames, in bytes (8 whole 1080p planes); past it the oldest shows early.
const MAX_PENDING_BYTES: usize = 64 << 20;
/// A tagged change shows after this even if its frame never comes: past the read-ahead.
fn max_wait(cache_seconds: u64) -> Duration {
    Duration::from_secs(cache_seconds + 2)
}
/// PG compositions waiting for their frame; fading subtitles make many.
const MAX_SUBTITLES: usize = 256;

const CMD_INIT: u8 = 0;
const CMD_CLOSE: u8 = 1;
const CMD_CLEAR: u8 = 2;
const CMD_DRAW: u8 = 3;
const CMD_WIPE: u8 = 4;
const CMD_FLUSH: u8 = 6;
// HIDE (5) only says the plane will be empty after the next flush: nothing to do.
const ARGB_INIT: u8 = 0;
const ARGB_CLOSE: u8 = 1;
const ARGB_DRAW: u8 = 3;
const ARGB_FLUSH: u8 = 6;

/// A rectangle: x, y, x_end, y_end.
type Area = (usize, usize, usize, usize);

/// Premultiplied B,G,R,A pixels, `w` by `h`.
#[derive(Clone)]
struct Plane {
    pixels: Vec<u8>,
    w: usize,
    h: usize,
    empty: bool,
    changed: Option<Area>, // drawn on since the last take_change()
}

/// What a flush changed: the plane's size and its changed area's pixels, row by row.
struct Change {
    w: usize,
    h: usize,
    area: Option<Area>,
    pixels: Vec<u8>,
    empty: bool,
}

impl Plane {
    fn new() -> Plane {
        Plane::sized(WIDTH, HEIGHT)
    }

    fn sized(w: usize, h: usize) -> Plane {
        Plane { pixels: vec![0; w * h * 4], w, h, empty: true, changed: None }
    }

    /// libbluray opens the plane at the size it draws in, the video's (INIT).
    fn init(&mut self, w: usize, h: usize) {
        if (w, h) == (self.w, self.h) {
            self.clear();
        } else {
            *self = Plane::sized(w, h);
            self.touch(0, 0, w, h);
        }
    }

    fn clear(&mut self) {
        if !self.empty {
            self.pixels.fill(0);
            self.empty = true;
            self.touch(0, 0, self.w, self.h);
        }
    }

    fn clear_region(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let x_end = (x + w).min(self.w);
        if x >= x_end {
            return;
        }
        for row in y.min(self.h)..(y + h).min(self.h) {
            self.pixels[(row * self.w + x) * 4..(row * self.w + x_end) * 4].fill(0);
        }
        self.touch(x, y, x + w, y + h);
    }

    /// Adds an area drawn on to what the next change carries.
    fn touch(&mut self, x: usize, y: usize, x_end: usize, y_end: usize) {
        let (x_end, y_end) = (x_end.min(self.w), y_end.min(self.h));
        if x >= x_end || y >= y_end {
            return;
        }
        self.changed = Some(match self.changed {
            Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x_end), y1.max(y_end)),
            None => (x, y, x_end, y_end),
        });
    }

    /// What changed since the last call, to bring a copy of the plane up to date.
    fn take_change(&mut self) -> Change {
        let area = self.changed.take();
        let mut pixels = Vec::new();
        if let Some((x, y, x_end, y_end)) = area {
            for row in y..y_end {
                pixels.extend_from_slice(&self.pixels[(row * self.w + x) * 4..(row * self.w + x_end) * 4]);
            }
        }
        Change { w: self.w, h: self.h, area, pixels, empty: self.empty }
    }

    fn apply(&mut self, change: &Change) {
        if (self.w, self.h) != (change.w, change.h) {
            *self = Plane::sized(change.w, change.h);
        }
        if let Some((x, y, x_end, y_end)) = change.area {
            let row_bytes = (x_end - x) * 4;
            for (i, row) in (y..y_end).enumerate() {
                self.pixels[(row * self.w + x) * 4..][..row_bytes].copy_from_slice(&change.pixels[i * row_bytes..][..row_bytes]);
            }
        }
        self.empty = change.empty;
    }

    /// Decodes a DRAW command's run-length image into the plane.
    fn draw(&mut self, ov: &BdOverlay, hdr: bool) {
        if ov.palette.is_null() || ov.img.is_null() {
            return;
        }
        let palette: Vec<[u8; 4]> = (0..256).map(|i| bgra(unsafe { &*ov.palette.add(i) }, hdr)).collect();
        let (x0, y0, w, h) = (ov.x as usize, ov.y as usize, ov.w as usize, ov.h as usize);
        let mut elem = ov.img;
        let (mut row, mut col) = (0, 0);
        while row < h {
            let e = unsafe { &*elem };
            elem = unsafe { elem.add(1) };
            if e.len == 0 {
                row += 1; // end of line
                col = 0;
                continue;
            }
            let color = palette.get(e.color as usize).copied().unwrap_or_default();
            let y = y0 + row;
            for c in col..(col + e.len as usize).min(w) {
                let x = x0 + c;
                if x < self.w && y < self.h {
                    self.pixels[(y * self.w + x) * 4..][..4].copy_from_slice(&color);
                }
            }
            col += e.len as usize;
        }
        self.empty = false;
        self.touch(x0, y0, x0 + w, y0 + h);
    }

    /// Copies a BD-J region (0xAARRGGBB) in, premultiplied; tone-mapped if `hdr`.
    fn draw_argb(&mut self, ov: &BdArgbOverlay, hdr: bool) {
        if ov.argb.is_null() {
            return;
        }
        let tables = hdr.then(pq_tables);
        let (x0, y0) = (ov.x as usize, ov.y as usize);
        let w = (ov.w as usize).min(self.w.saturating_sub(x0));
        for row in 0..(ov.h as usize).min(self.h.saturating_sub(y0)) {
            let src = unsafe { std::slice::from_raw_parts(ov.argb.add(row * ov.stride as usize), w) };
            let start = ((y0 + row) * self.w + x0) * 4;
            for (dst, &p) in self.pixels[start..start + w * 4].as_chunks_mut::<4>().0.iter_mut().zip(src) {
                let a = p >> 24;
                let mut rgb = [(p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF];
                if let (Some(t), true) = (tables, a > 0) {
                    let light = to_screen(rgb.map(|c| t.light[c as usize]));
                    rgb = light.map(|v| t.gamma[(v * (GAMMA_STEPS - 1) as f32 + 0.5) as usize] as u32);
                }
                let mul = |c: u32| (c * a / 255) as u8;
                dst.copy_from_slice(&[mul(rgb[2]), mul(rgb[1]), mul(rgb[0]), a as u8]);
            }
        }
        self.empty = false;
        self.touch(x0, y0, x0 + w, y0 + ov.h as usize);
    }
}

/// A flushed change waiting for its frame.
struct Pending {
    change: Change,
    stream_pts: Option<i64>, // subtitles: libbluray's presentation time, on the disc's clock
    due_us: Option<i64>,     // on the decoder's clock; None until the feeder tags it
    since: Instant,
}

struct Shown {
    plane: Plane,
    pending: VecDeque<Pending>,
}

/// One plane: libbluray draws into `work`; flushes queue up in `shown` to be published.
struct Layer {
    work: Mutex<Plane>,
    shown: Mutex<Shown>,
}

impl Layer {
    fn new() -> Layer {
        let shown = Shown { plane: Plane::new(), pending: VecDeque::new() };
        Layer { work: Mutex::new(Plane::new()), shown: Mutex::new(shown) }
    }

    /// Times the untagged changes by `due`, else with the change queued before them, else now.
    fn tag(&self, due: impl Fn(&Pending) -> Option<i64>) {
        let mut shown = self.shown.lock().unwrap();
        let previous = shown.pending.iter().rev().find_map(|p| p.due_us);
        for p in shown.pending.iter_mut().filter(|p| p.due_us.is_none()) {
            p.due_us = Some(due(p).or(previous).unwrap_or(i64::MIN));
        }
    }

    /// Publishes every due change, in order; true if there was one.
    fn advance(&self, shown_us: Option<i64>, max_wait: Duration) -> bool {
        let mut shown = self.shown.lock().unwrap();
        let due = |p: &Pending| p.since.elapsed() > max_wait || p.due_us.is_some_and(|d| shown_us.is_none_or(|s| d <= s));
        let Some(last_due) = shown.pending.iter().rposition(due) else { return false };
        let ready: Vec<Pending> = shown.pending.drain(..=last_due).collect();
        if let (Some(d), Some(s)) = (ready.last().and_then(|p| p.due_us), shown_us)
            && d > s
        {
            eprintln!("[OVERLAY] shown {:.1} s before its frame: it waited the most it may", (d - s) as f64 / 1e6);
        }
        for p in &ready {
            shown.plane.apply(&p.change);
        }
        true
    }

    /// Queues what was drawn since the last flush, or shows it all at once (dropping queued changes).
    fn flush(&self, stream_pts: Option<i64>, immediate: bool) {
        let (change, whole) = {
            let mut work = self.work.lock().unwrap();
            // Drawn but all transparent (BD-J clears that way) counts as empty.
            if !work.empty && work.pixels.iter().skip(3).step_by(4).all(|&a| a == 0) {
                work.empty = true;
            }
            let change = work.take_change();
            (change, immediate.then(|| work.clone()))
        };
        let mut shown = self.shown.lock().unwrap();
        if let Some(plane) = whole {
            shown.pending.clear();
            shown.plane = plane;
            return;
        }
        let mut queued: usize = shown.pending.iter().map(|p| p.change.pixels.len()).sum();
        while queued + change.pixels.len() > MAX_PENDING_BYTES
            && let Some(oldest) = shown.pending.pop_front()
        {
            queued -= oldest.change.pixels.len();
            shown.plane.apply(&oldest.change);
            eprintln!("[OVERLAY] too many changes waiting for their frames: the oldest shows early");
        }
        shown.pending.push_back(Pending { change, stream_pts, due_us: None, since: Instant::now() });
    }
}

/// PG subtitles: compositions waiting for their frame, and the one on screen.
#[derive(Default)]
struct Subtitles {
    queue: VecDeque<Composition>,
    current: Option<Composition>,
    on: bool,  // off still shows forced objects
    hdr: bool, // the video under them is PQ/BT.2020, and so are they
    plane: Vec<u8>,
    visible: bool,
}

impl Subtitles {
    fn redraw(&mut self) {
        let Subtitles { current, plane, on, hdr, .. } = self;
        self.visible = current.as_ref().is_some_and(|c| c.draw(plane, *on, |p| bgra(p, *hdr)));
    }
}

pub struct Overlay {
    layers: [Layer; 2], // by plane number; PG only for text subtitles (see subtitles)
    revision: AtomicU64,
    immediate: AtomicBool,
    hdr: AtomicBool, // menu palettes are PQ/BT.2020, as the video under them
    subtitles: Mutex<Subtitles>,
    textst: AtomicBool,    // text subtitles, which libbluray draws
    bdj: AtomicBool,       // the menu plane was last drawn by BD-J (Java), not HDMV
    picture_us: AtomicI64, // the picture on screen, a still too; i64::MAX for none
    max_wait: Duration,    // see max_wait()
}

impl Overlay {
    #[cfg(test)]
    pub fn new() -> Overlay {
        Overlay::with_cache(2)
    }

    /// For a read-ahead of `cache_seconds` (see max_wait).
    pub fn with_cache(cache_seconds: u64) -> Overlay {
        Overlay {
            max_wait: max_wait(cache_seconds),
            layers: [Layer::new(), Layer::new()],
            revision: AtomicU64::new(0),
            immediate: AtomicBool::new(false),
            hdr: AtomicBool::new(false),
            subtitles: Mutex::default(),
            textst: AtomicBool::new(false),
            bdj: AtomicBool::new(false),
            picture_us: AtomicI64::new(i64::MAX),
        }
    }

    /// The picture on screen (stream µs), a still too: how far the title has played.
    pub fn picture_us(&self) -> i64 {
        self.picture_us.load(Relaxed)
    }

    pub fn set_picture(&self, us: Option<i64>) {
        self.picture_us.store(us.unwrap_or(i64::MAX), Relaxed);
    }

    /// Queues a PG composition (see pgs.rs) to show when its frame does.
    pub fn add_subtitle(&self, c: Composition) {
        let mut s = self.subtitles.lock().unwrap();
        if s.queue.len() == MAX_SUBTITLES {
            s.queue.pop_front();
            eprintln!("[OVERLAY] {MAX_SUBTITLES} subtitle changes waiting for their frames: the oldest is skipped");
        }
        s.queue.push_back(c);
    }

    /// Drops the PG subtitles queued and shown: a skip, or another stream.
    pub fn flush_subtitles(&self) {
        let mut s = self.subtitles.lock().unwrap();
        s.queue.clear();
        s.current = None;
        if std::mem::take(&mut s.visible) {
            self.revision.fetch_add(1, Relaxed);
        }
    }

    /// Whether subtitles show (forced ones always do), and whether they're text (libbluray's).
    pub fn set_subtitles(&self, on: bool, textst: bool) {
        if self.textst.swap(textst, Relaxed) != textst {
            self.revision.fetch_add(1, Relaxed);
        }
        let mut s = self.subtitles.lock().unwrap();
        if s.on != on {
            s.on = on;
            s.redraw();
            self.revision.fetch_add(1, Relaxed);
        }
    }

    /// Shows the newest PG composition due by `frame_pts`, the picture on screen.
    pub fn advance_subtitles(&self, frame_pts: Option<i64>, hdr: bool) {
        let mut s = self.subtitles.lock().unwrap();
        let due = frame_pts.and_then(|t| s.queue.iter().rposition(|c| c.pts_us <= t));
        let mut changed = false;
        if let Some(i) = due {
            let newest = s.queue.drain(..=i).next_back();
            s.current = newest;
            changed = true;
        }
        if s.hdr != hdr {
            s.hdr = hdr;
            changed |= s.current.is_some();
        }
        if changed {
            let was = s.visible;
            s.redraw();
            if was || s.visible {
                self.revision.fetch_add(1, Relaxed);
            }
        }
    }

    /// Whether the play item's video is HDR, so its graphics are tone-mapped too.
    pub fn set_hdr(&self, hdr: bool) {
        self.hdr.store(hdr, Relaxed);
    }

    /// Bumped whenever the shown graphics change, so the window can redraw without a new frame.
    pub fn revision(&self) -> u64 {
        self.revision.load(Relaxed)
    }

    /// A plane's shown graphics (premultiplied BGRA, width, height); None when empty.
    pub fn with_shown<R>(&self, plane: usize, f: impl FnOnce(Option<(&[u8], usize, usize)>) -> R) -> R {
        if plane == PLANE_PG && !self.textst.load(Relaxed) {
            let s = self.subtitles.lock().unwrap();
            let c = s.current.as_ref().filter(|_| s.visible);
            return f(c.map(|c| (&s.plane[..], c.width, c.height)));
        }
        let shown = self.layers[plane].shown.lock().unwrap();
        f((!shown.plane.empty).then_some((&shown.plane.pixels[..], shown.plane.w, shown.plane.h)))
    }

    /// The menu plane's size, which mouse positions are in.
    pub fn menu_size(&self) -> (usize, usize) {
        let shown = self.layers[PLANE_IG].shown.lock().unwrap();
        (shown.plane.w, shown.plane.h)
    }

    /// Whether a menu is on screen (HDMV or BD-J, top or pop-up).
    pub fn menu_shown(&self) -> bool {
        !self.layers[PLANE_IG].shown.lock().unwrap().plane.empty
    }

    /// Whether the menus are BD-J ones, which take keys only.
    pub fn bdj(&self) -> bool {
        self.bdj.load(Relaxed)
    }

    /// Runs `f` (a libbluray input call) with its changes shown right away.
    pub fn immediately<R>(&self, f: impl FnOnce() -> R) -> R {
        self.immediate.store(true, Relaxed);
        let result = f();
        self.immediate.store(false, Relaxed);
        result
    }

    /// Whether menu changes are waiting for tag_menu().
    pub fn menu_untagged(&self) -> bool {
        self.layers[PLANE_IG].shown.lock().unwrap().pending.back().is_some_and(|p| p.due_us.is_none())
    }

    /// Sets when the waiting menu changes show, in stream µs (None: see Layer::tag).
    pub fn tag_menu(&self, due_us: Option<i64>) {
        self.layers[PLANE_IG].tag(|_| due_us);
    }

    /// Times the waiting subtitle changes by their own PTS, mapped by `to_us`.
    pub fn tag_subtitles(&self, to_us: impl Fn(i64) -> i64) {
        self.layers[PLANE_PG].tag(|p| p.stream_pts.map(&to_us));
    }

    /// Publishes each plane's newest change due at `shown_us` (None, a still: all are).
    pub fn advance(&self, shown_us: Option<i64>) {
        let mut changed = false;
        for layer in &self.layers {
            changed |= layer.advance(shown_us, self.max_wait);
        }
        if changed {
            self.revision.fetch_add(1, Relaxed);
        }
    }

    fn apply(&self, ov: &BdOverlay) {
        if ov.plane as usize == PLANE_PG && !self.textst.load(Relaxed) {
            return; // PG: decoded by pgs.rs instead
        }
        let Some(layer) = self.layers.get(ov.plane as usize) else { return };
        if ov.plane as usize == PLANE_IG {
            self.bdj.store(false, Relaxed);
        }
        let (x, y, w, h) = (ov.x as usize, ov.y as usize, ov.w as usize, ov.h as usize);
        match ov.cmd {
            CMD_INIT => layer.work.lock().unwrap().init(w, h),
            CMD_CLEAR if w > 0 && h > 0 => layer.work.lock().unwrap().clear_region(x, y, w, h),
            CMD_CLEAR => layer.work.lock().unwrap().clear(),
            CMD_WIPE => layer.work.lock().unwrap().clear_region(x, y, w, h),
            CMD_DRAW => layer.work.lock().unwrap().draw(ov, self.hdr.load(Relaxed)),
            CMD_CLOSE => {
                layer.work.lock().unwrap().clear();
                self.flush(layer, -1);
            }
            CMD_FLUSH => self.flush(layer, ov.pts),
            _ => {}
        }
    }

    fn apply_argb(&self, ov: &BdArgbOverlay) {
        let Some(layer) = self.layers.get(ov.plane as usize) else { return };
        self.bdj.store(true, Relaxed);
        match ov.cmd {
            ARGB_INIT => layer.work.lock().unwrap().init(ov.w as usize, ov.h as usize),
            ARGB_DRAW => layer.work.lock().unwrap().draw_argb(ov, self.hdr.load(Relaxed)),
            ARGB_CLOSE | ARGB_FLUSH => {
                if ov.cmd == ARGB_CLOSE {
                    layer.work.lock().unwrap().clear();
                }
                layer.flush(None, true);
                self.revision.fetch_add(1, Relaxed);
            }
            _ => {}
        }
    }

    fn flush(&self, layer: &Layer, pts: i64) {
        let immediate = self.immediate.load(Relaxed);
        layer.flush((pts >= 0).then_some(pts), immediate);
        if immediate {
            self.revision.fetch_add(1, Relaxed);
        }
    }
}

/// libbluray's overlay callback; `handle` is the `*const Overlay` passed to Disc::open.
pub unsafe extern "C" fn overlay_proc(handle: *mut c_void, overlay: *const BdOverlay) {
    let target = unsafe { (handle as *const Overlay).as_ref() };
    if let (Some(target), Some(ov)) = (target, unsafe { overlay.as_ref() }) {
        target.apply(ov);
    }
}

/// libbluray's BD-J graphics callback, called from Java's threads; `handle` as above.
pub unsafe extern "C" fn argb_overlay_proc(handle: *mut c_void, overlay: *const BdArgbOverlay) {
    let target = unsafe { (handle as *const Overlay).as_ref() };
    if let (Some(target), Some(ov)) = (target, unsafe { overlay.as_ref() }) {
        target.apply_argb(ov);
    }
}

/// A palette entry (Y, Cr, Cb, alpha) as premultiplied BGRA: BT.601, or tone-mapped PQ.
fn bgra(p: &BdPaletteEntry, hdr: bool) -> [u8; 4] {
    let a = p.t as f32 / 255.0;
    let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0 * a + 0.5) as u8;
    let y = (p.y as f32 - 16.0) / 219.0;
    let cr = (p.cr as f32 - 128.0) / 224.0;
    let cb = (p.cb as f32 - 128.0) / 224.0;
    let rgb = if hdr {
        let pq = [y + 1.4746 * cr, y - 0.16455 * cb - 0.57135 * cr, y + 1.8814 * cb];
        to_screen(pq.map(pq_to_light)).map(|v| v.powf(1.0 / 2.4))
    } else {
        [y + 1.402 * cr, y - 0.344 * cb - 0.714 * cr, y + 1.772 * cb]
    };
    [channel(rgb[2]), channel(rgb[1]), channel(rgb[0]), p.t]
}

/// BT.2020 light (1.0: SDR white) as BT.709 for the screen, highlights rolled off.
/// Not the video's curve: it dims white, and menus came out grey.
fn to_screen([r, g, b]: [f32; 3]) -> [f32; 3] {
    let light = [1.6605 * r - 0.5876 * g - 0.0728 * b, -0.1246 * r + 1.1329 * g - 0.0083 * b, -0.0182 * r - 0.1006 * g + 1.1187 * b].map(|v| v.max(0.0));
    let peak = light[0].max(light[1]).max(light[2]).max(1e-6);
    let scale = roll_off(peak) / peak;
    light.map(|v| (v * scale).clamp(0.0, 1.0))
}

/// Tone mapping by table for BD-J's whole planes: PQ byte to light, light to gamma 2.4 byte.
struct PqTables {
    light: [f32; 256],
    gamma: Vec<u8>,
}

const GAMMA_STEPS: usize = 1 << 16;

fn pq_tables() -> &'static PqTables {
    static TABLES: OnceLock<PqTables> = OnceLock::new();
    TABLES.get_or_init(|| PqTables {
        light: std::array::from_fn(|i| pq_to_light(i as f32 / 255.0)),
        gamma: (0..GAMMA_STEPS).map(|i| ((i as f32 / (GAMMA_STEPS - 1) as f32).powf(1.0 / 2.4) * 255.0 + 0.5) as u8).collect(),
    })
}

/// hdr_white as f32 bits; set once at start, before pq_tables is first used.
static HDR_WHITE: AtomicU32 = AtomicU32::new(0x434B_0000); // 203.0

pub fn set_hdr_white(nits: f32) {
    HDR_WHITE.store(nits.to_bits(), Relaxed);
}

/// PQ signal to light, 1.0 being the screen's white, as the video shader does it.
fn pq_to_light(e: f32) -> f32 {
    let p = e.clamp(0.0, 1.0).powf(1.0 / 78.84375);
    ((p - 0.8359375).max(0.0) / (18.851_563 - 18.6875 * p)).powf(1.0 / 0.159_301_76) * (10000.0 / f32::from_bits(HDR_WHITE.load(Relaxed)))
}

/// The graphics' highlight roll-off: linear to 0.7, then easing towards 1.
fn roll_off(x: f32) -> f32 {
    if x <= 0.7 { x } else { 0.7 + 0.3 * (1.0 - ((0.7 - x) / 0.3).exp()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flush_marked(ov: &Overlay, plane: usize, mark: u8, pts: i64) {
        let mut work = ov.layers[plane].work.lock().unwrap();
        work.pixels[0] = mark;
        work.touch(0, 0, 1, 1);
        drop(work);
        ov.flush(&ov.layers[plane], pts);
    }

    fn shown_mark(ov: &Overlay, plane: usize) -> u8 {
        ov.layers[plane].shown.lock().unwrap().plane.pixels[0]
    }

    #[test]
    fn hdr_palettes_are_tone_mapped() {
        let white = |y| BdPaletteEntry { y, cr: 128, cb: 128, t: 255 };
        assert_eq!(bgra(&white(235), false), [255, 255, 255, 255]);
        let sdr_grey = bgra(&white(143), false)[0];
        assert!((145..=150).contains(&sdr_grey), "{sdr_grey}");
        let hdr_white = bgra(&white(143), true); // PQ 203 nits: 243 after the roll-off
        assert!(hdr_white[..3].iter().all(|&c| c >= 240), "{hdr_white:?}");
        assert_eq!(bgra(&white(16), true), [0, 0, 0, 255]);
        assert_eq!(bgra(&BdPaletteEntry { y: 143, cr: 128, cb: 128, t: 0 }, true), [0, 0, 0, 0]);
    }

    #[test]
    fn menu_changes_wait_for_their_frame() {
        let ov = Overlay::new();
        flush_marked(&ov, PLANE_IG, 1, -1);
        ov.advance(Some(1_000));
        assert_eq!(shown_mark(&ov, PLANE_IG), 0, "untagged: not shown");
        ov.tag_menu(Some(2_000));
        flush_marked(&ov, PLANE_IG, 2, -1);
        ov.tag_menu(Some(3_000));
        ov.advance(Some(1_000));
        assert_eq!(shown_mark(&ov, PLANE_IG), 0);
        ov.advance(Some(2_000));
        assert_eq!(shown_mark(&ov, PLANE_IG), 1);
        ov.advance(Some(5_000));
        assert_eq!(shown_mark(&ov, PLANE_IG), 2);
        assert!(ov.layers[PLANE_IG].shown.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn a_long_animation_arrives_whole_and_in_order() {
        let ov = Overlay::new();
        let (w, h) = ov.menu_size();
        for i in 0..100u8 {
            let mut work = ov.layers[PLANE_IG].work.lock().unwrap();
            let at = (i as usize * 3) * 4; // pixel 3i of the top row
            work.pixels[at..at + 4].copy_from_slice(&[i, i, i, 255]);
            work.empty = false;
            work.touch(i as usize * 3, 0, i as usize * 3 + 1, 1);
            drop(work);
            ov.flush(&ov.layers[PLANE_IG], -1);
            ov.tag_menu(Some(1_000 + i as i64));
        }
        ov.advance(Some(1_049));
        let shown = ov.layers[PLANE_IG].shown.lock().unwrap();
        assert_eq!((shown.plane.pixels[49 * 12], shown.plane.pixels[50 * 12 + 3]), (49, 0), "up to its frame");
        drop(shown);
        ov.advance(Some(2_000));
        let shown = ov.layers[PLANE_IG].shown.lock().unwrap();
        assert!((0..100).all(|i| shown.plane.pixels[i * 12] == i as u8), "none skipped");
        assert_eq!((shown.plane.w, shown.plane.h, shown.plane.empty), (w, h, false));
    }

    #[test]
    fn a_new_plane_size_comes_with_its_change() {
        let ov = Overlay::new();
        let layer = &ov.layers[PLANE_IG];
        layer.work.lock().unwrap().init(1280, 720);
        ov.flush(layer, -1);
        ov.tag_menu(Some(0));
        ov.advance(Some(0));
        assert_eq!(ov.menu_size(), (1280, 720));
        assert!(layer.shown.lock().unwrap().plane.pixels.len() == 1280 * 720 * 4);
    }

    #[test]
    fn input_shows_at_once_and_drops_older_states() {
        let ov = Overlay::new();
        flush_marked(&ov, PLANE_IG, 1, -1);
        ov.tag_menu(Some(9_000));
        ov.immediately(|| flush_marked(&ov, PLANE_IG, 2, -1));
        assert_eq!(shown_mark(&ov, PLANE_IG), 2);
        ov.advance(Some(10_000));
        assert_eq!(shown_mark(&ov, PLANE_IG), 2, "the older state must not come back");
    }

    #[test]
    fn untimed_changes_follow_the_queued_menu_or_show_now() {
        let ov = Overlay::new();
        flush_marked(&ov, PLANE_IG, 1, -1);
        ov.tag_menu(Some(9_000));
        flush_marked(&ov, PLANE_IG, 2, -1); // its animation, drawn before the menu is even up
        ov.tag_menu(None);
        ov.advance(Some(1_000));
        assert_eq!(shown_mark(&ov, PLANE_IG), 0);
        ov.advance(Some(9_000));
        assert_eq!(shown_mark(&ov, PLANE_IG), 2);
        flush_marked(&ov, PLANE_IG, 3, -1); // a page effect with nothing queued
        ov.tag_menu(None);
        ov.advance(Some(9_000));
        assert_eq!(shown_mark(&ov, PLANE_IG), 3);
    }

    #[test]
    fn subtitles_show_at_their_own_time_on_their_plane() {
        let ov = Overlay::new();
        flush_marked(&ov, PLANE_PG, 1, 90_000); // 1 s on the disc's clock
        flush_marked(&ov, PLANE_PG, 0, 270_000); // cleared at 3 s
        ov.tag_subtitles(|pts| pts * 100 / 9 + 5_000_000); // the rewriter's offset: +5 s
        assert!(!ov.menu_untagged());
        ov.advance(Some(5_900_000));
        assert_eq!(shown_mark(&ov, PLANE_PG), 0);
        ov.advance(Some(6_000_000));
        assert_eq!(shown_mark(&ov, PLANE_PG), 1);
        assert_eq!(shown_mark(&ov, PLANE_IG), 0);
        ov.advance(Some(8_000_000));
        assert_eq!(shown_mark(&ov, PLANE_PG), 0);
    }

    #[test]
    fn bdj_graphics_are_premultiplied_and_shown_at_once() {
        let ov = Overlay::new();
        let pixels = [0x80FF_0000u32, 0xFF00_FF00, 0, 0x0000_00FF]; // 2x2: half red, green / clear, clear
        let draw = |cmd, x, y| BdArgbOverlay { pts: -1, plane: PLANE_IG as u8, cmd, x, y, w: 2, h: 2, stride: 2, argb: pixels.as_ptr() };
        ov.apply_argb(&draw(ARGB_DRAW, 10, 0));
        ov.apply_argb(&draw(ARGB_FLUSH, 0, 0));
        let shown = ov.layers[PLANE_IG].shown.lock().unwrap();
        let px = |x: usize, y: usize| &shown.plane.pixels[(y * shown.plane.w + x) * 4..][..4];
        assert_eq!(px(10, 0), [0, 0, 128, 128]); // B, G, R, A
        assert_eq!(px(11, 0), [0, 255, 0, 255]);
        assert_eq!(px(11, 1), [0, 0, 0, 0], "transparent stays clear whatever its colour");
        drop(shown);
        assert!(ov.menu_shown());
        let clear = [0u32; 4];
        let wipe = BdArgbOverlay { pts: -1, plane: PLANE_IG as u8, cmd: ARGB_DRAW, x: 10, y: 0, w: 2, h: 2, stride: 2, argb: clear.as_ptr() };
        ov.apply_argb(&wipe);
        ov.apply_argb(&BdArgbOverlay { cmd: ARGB_FLUSH, ..wipe });
        assert!(!ov.menu_shown(), "drawn fully transparent: no menu");
    }

    #[test]
    fn bdj_graphics_over_hdr_video_are_tone_mapped() {
        let ov = Overlay::new();
        ov.set_hdr(true);
        // PQ 148 is ~203 nits, SDR white; full red in BT.2020 is beyond BT.709's red.
        let pixels = [0xFF94_9494u32, 0xFFFF_0000, 0x8094_9494, 0xFF00_0000];
        let draw = |cmd| BdArgbOverlay { pts: -1, plane: PLANE_IG as u8, cmd, x: 0, y: 0, w: 2, h: 2, stride: 2, argb: pixels.as_ptr() };
        ov.apply_argb(&draw(ARGB_DRAW));
        ov.apply_argb(&draw(ARGB_FLUSH));
        let shown = ov.layers[PLANE_IG].shown.lock().unwrap();
        let px = |x: usize, y: usize| &shown.plane.pixels[(y * shown.plane.w + x) * 4..][..4];
        assert!(px(0, 0)[..3].iter().all(|&c| c >= 240), "white: {:?}", px(0, 0));
        assert_eq!(px(0, 0)[..3], bgra(&BdPaletteEntry { y: 143, cr: 128, cb: 128, t: 255 }, true)[..3], "as an HDMV palette's white");
        assert_eq!(px(1, 0), [0, 0, 255, 255], "red stays red, clipped");
        assert!((118..=122).contains(&px(0, 1)[0]) && px(0, 1)[3] == 128, "half see-through: {:?}", px(0, 1));
        assert_eq!(px(1, 1), [0, 0, 0, 255]);
    }

    #[test]
    fn planes_take_the_size_libbluray_opens_them_at() {
        let ov = Overlay::new();
        let init = BdArgbOverlay { pts: -1, plane: PLANE_IG as u8, cmd: ARGB_INIT, x: 0, y: 0, w: 1280, h: 720, stride: 0, argb: std::ptr::null() };
        ov.apply_argb(&init);
        let pixel = [0xFFFF_FFFFu32];
        let corner = BdArgbOverlay { cmd: ARGB_DRAW, x: 1279, y: 719, w: 1, h: 1, stride: 1, argb: pixel.as_ptr(), ..init };
        ov.apply_argb(&corner);
        ov.apply_argb(&BdArgbOverlay { cmd: ARGB_FLUSH, ..init });
        assert_eq!(ov.menu_size(), (1280, 720));
        ov.with_shown(PLANE_IG, |p| {
            let (pixels, w, h) = p.unwrap();
            assert_eq!((pixels.len(), w, h), (1280 * 720 * 4, 1280, 720));
            assert_eq!(pixels[(719 * 1280 + 1279) * 4..][..4], [255; 4], "the bottom right corner");
        });
    }

    #[test]
    fn stills_show_tagged_changes() {
        let ov = Overlay::new();
        flush_marked(&ov, PLANE_IG, 1, -1);
        ov.tag_menu(Some(9_000));
        ov.advance(None);
        assert_eq!(shown_mark(&ov, PLANE_IG), 1);
    }
}
