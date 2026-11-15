//! A Win32 window: its thread only runs the message loop (Windows blocks it while the
//! window is dragged), sending `Event`s to the playback thread, which draws with OpenGL
//! 2.0. A shader converts the Y'CbCr planes, scales, tone-maps HDR10 and dithers.

use crate::config::{Scaler, WindowPosition};
use crate::decoder::{Frame, Layout, Matrix};
use crate::ui;
use std::cell::{Cell, RefCell};
use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

type Handle = *mut c_void;

pub enum Event {
    Close,
    Paint,
    Key(u32), // Windows virtual-key code
    MouseMove(i32, i32),
    Click(i32, i32),
    Wheel(i32), // 120 a notch, up (away from the user) positive
}

thread_local! {
    // The window thread's state, for wndproc.
    static EVENTS: RefCell<Option<Sender<Event>>> = const { RefCell::new(None) };
    static WINDOWED: Cell<Option<WindowPlacement>> = const { Cell::new(None) };
    static CURSOR: Cell<Cursor> = Cell::new(Cursor { hidden: false, at: Point { x: 0, y: 0 }, moved: Instant::now() });
}

/// Whether the cursor may hide when the mouse rests (a film playing, no menu up).
static CURSOR_AUTOHIDE: AtomicBool = AtomicBool::new(false);
/// Mouse moves shorter than this (pixels) don't bring the cursor back: a nudged desk.
const CURSOR_NUDGE: i32 = 12;
const CURSOR_TIMER: usize = 1;
/// Until GL first draws, Windows paints the window black: unpainted, it showed white.
static DRAWN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct Cursor {
    hidden: bool,
    at: Point,      // screen position of the last real move (or where it hid)
    moved: Instant, // when that was
}

impl Cursor {
    /// The next state with the mouse at `at`, on a move or a timer tick.
    fn step(self, at: Point, moved: bool, hide_after: Option<Duration>, now: Instant) -> Cursor {
        let mut c = self;
        if moved && ((at.x - c.at.x).abs() > CURSOR_NUDGE || (at.y - c.at.y).abs() > CURSOR_NUDGE) {
            c = Cursor { hidden: false, at, moved: now };
        }
        let hide = hide_after.is_some_and(|after| now.duration_since(c.moved) >= after);
        if hide != c.hidden {
            c = Cursor { hidden: hide, at, ..c };
        }
        c
    }
}

/// Lets the cursor hide after cursor_hide (`true`), or brings it back and keeps it.
pub fn set_cursor_autohide(on: bool) {
    CURSOR_AUTOHIDE.store(on, Relaxed);
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// The window, on the thread that made it.
pub struct Window {
    hwnd: Handle, // a raw pointer: keeps Window (and run()) on its own thread
}

/// What the playback thread draws on.
pub struct Surface {
    hwnd: Handle,
    hdc: Handle,
}

// Win32 allows drawing on a window and reading its size from another thread.
unsafe impl Send for Surface {}

impl Window {
    /// Opens a window with a `width` x `height` client area (at 100% scaling) at `place`.
    pub fn open(title: &str, (width, height): (i32, i32), place: WindowPosition) -> (Window, Surface, Receiver<Event>) {
        let class = wide("kbluray");
        let title = wide(title);
        let (tx, events) = mpsc::channel();
        EVENTS.set(Some(tx));
        unsafe {
            // Real pixels on a scaled display: otherwise Windows stretches the picture.
            SetProcessDPIAware();
            let screen = GetDC(ptr::null_mut());
            let dpi = GetDeviceCaps(screen, LOGPIXELSX).max(96);
            ReleaseDC(ptr::null_mut(), screen);
            let (width, height) = (width * dpi / 96, height * dpi / 96);
            let instance = GetModuleHandleW(ptr::null());
            // The exe's icon (resource 1, from build.rs), in the size each place wants.
            let icon = |metric: i32| {
                let n = GetSystemMetrics(metric);
                LoadImageW(instance, ptr::without_provenance(1), IMAGE_ICON, n, n, 0) // MAKEINTRESOURCE(1)
            };
            let wc = WndClassExW {
                size: size_of::<WndClassExW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW | CS_OWNDC, // OWNDC: GL keeps one DC
                wndproc: Some(wndproc),
                cls_extra: 0,
                wnd_extra: 0,
                instance,
                icon: icon(SM_CXICON),
                cursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
                background: GetStockObject(BLACK_BRUSH),
                menu_name: ptr::null(),
                class_name: class.as_ptr(),
                icon_small: icon(SM_CXSMICON),
            };
            RegisterClassExW(&wc);
            let mut r = Rect { left: 0, top: 0, right: width, bottom: height };
            AdjustWindowRect(&mut r, WS_OVERLAPPEDWINDOW, 0);
            let (outer_w, outer_h) = (r.right - r.left, r.bottom - r.top);
            let (x, y) = match place {
                WindowPosition::Auto => (CW_USEDEFAULT, CW_USEDEFAULT),
                WindowPosition::At(x, y) => (x, y),
                WindowPosition::Center => {
                    let mut work = Rect::default();
                    SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
                    (work.left + (work.right - work.left - outer_w).max(0) / 2, work.top + (work.bottom - work.top - outer_h).max(0) / 2)
                }
            };
            let hwnd = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW | WS_VISIBLE, x, y, outer_w, outer_h, ptr::null_mut(), ptr::null_mut(), instance, ptr::null_mut());
            if crate::config::get().always_on_top {
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            }
            SetTimer(hwnd, CURSOR_TIMER, 250, ptr::null());
            let hdc = GetDC(hwnd);
            let pfd = PixelFormatDescriptor {
                size: size_of::<PixelFormatDescriptor>() as u16,
                version: 1,
                flags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
                color_bits: 32,
                ..std::mem::zeroed()
            };
            SetPixelFormat(hdc, ChoosePixelFormat(hdc, &pfd), &pfd);
            (Window { hwnd }, Surface { hwnd, hdc }, events)
        }
    }

    /// Like F or F11.
    pub fn toggle_fullscreen(&self) {
        unsafe { toggle_fullscreen(self.hwnd) };
    }

    /// Pumps messages until the window is gone (once the Renderer is dropped).
    pub fn run(&self) {
        let mut msg: Msg = unsafe { std::mem::zeroed() };
        while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Surface {
    fn client(&self) -> Rect {
        let mut r = Rect::default();
        unsafe { GetClientRect(self.hwnd, &mut r) };
        r
    }

    /// Where a `width` x `height` frame goes: as large as fits, centred.
    pub fn video_rect(&self, width: usize, height: usize) -> Rect {
        let c = self.client();
        let (cw, ch) = (c.right as i64, c.bottom as i64);
        let (fw, fh) = (width.max(1) as i64, height.max(1) as i64);
        let (w, h) = if cw * fh > ch * fw { (ch * fw / fh, ch) } else { (cw, cw * fh / fw) };
        let (x, y) = ((cw - w) / 2, (ch - h) / 2);
        Rect { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 }
    }

    /// Maps a client-area point on the video to `space_w` x `space_h` coordinates.
    pub fn to_video(&self, x: i32, y: i32, width: usize, height: usize, space_w: usize, space_h: usize) -> Option<(u16, u16)> {
        let r = self.video_rect(width, height);
        if x < r.left || y < r.top || x >= r.right || y >= r.bottom {
            return None;
        }
        let vx = (x - r.left) as i64 * space_w as i64 / (r.right - r.left) as i64;
        let vy = (y - r.top) as i64 * space_h as i64 / (r.bottom - r.top) as i64;
        Some((vx as u16, vy as u16))
    }
}

/// The GL context and textures; lives on the playback thread. Dropping it closes the window.
pub struct Renderer {
    surface: Surface,
    context: Handle,
    gl: Gl2,
    yuv: YuvShader,
    planes: [u32; 3],                       // textures: Y, then U and V (or UV)
    plane_shapes: [(usize, usize, u32); 3], // what each holds: width, height, format
    picture: Option<Picture>,               // the current frame's; None before the first
    overlays: [u32; 2],                     // textures: subtitles, then menus on top
    overlay_shown: [bool; 2],
    info: String,  // the info panel's lines, top right; empty: none
    born: Instant, // the spinner's clock
    log_shown: bool,
    keys_page: Option<usize>,                // the keys overlay (K): the page showing
    keys_pages: Cell<usize>,                 // and how many it has at this window size
    log_end: Option<u64>,                    // the line the view ends before; None follows the newest
    log_rows: Cell<usize>,                   // lines the log view had room for, last drawn
    log_view: Cell<(Option<u64>, i32, i32)>, // log_end and the window size the log was last drawn at
    ui: RefCell<Ui>,
    status: String,                                // a line or more for the user, under the middle; empty: none
    note: String,                                  // a short line top left: volume, track, position; empty: none
    busy: bool,                                    // the spinner turns while there's no picture
    choices: Option<(String, Vec<String>, usize)>, // a list to pick from: title, rows, the selected row
}

/// How the shader turns the current frame's planes into RGB.
#[derive(Clone, Copy)]
struct Picture {
    width: usize,
    height: usize,
    display_width: usize, // see Frame::display_width
    mipmaps: bool,        // made at upload (see set_frame)
    scale: f32,           // sample value to 0..1 of its bit depth
    levels: [f32; 4],     // limited range: Y' and C offsets, then gains
    interleaved: bool,
    pq: bool,
    peak_nits: f32, // HDR peak, nits (video_peak)
    wide: bool,     // SDR with BT.2020 primaries (some UHD discs): shown as BT.709
    to_rgb: [f32; 9],
    chroma_shift: (f32, f32), // in texture coordinates
}

impl Renderer {
    /// Sets up OpenGL on `surface` for this thread; fails without OpenGL 2.0 (no GPU driver).
    pub fn new(surface: Surface) -> Result<Renderer, String> {
        unsafe {
            let context = wglCreateContext(surface.hdc);
            wglMakeCurrent(surface.hdc, context);
            let swap_interval = wglGetProcAddress(c"wglSwapIntervalEXT".as_ptr());
            if !swap_interval.is_null() {
                let set: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(swap_interval);
                set(1); // vsync: no tearing
            }
            let gl = Gl2::load().ok_or("the graphics driver has no OpenGL 2.0")?;
            let yuv = YuvShader::compile(&gl)?;
            let mut textures = [0u32; 12];
            glGenTextures(12, textures.as_mut_ptr());
            for t in textures {
                glBindTexture(GL_TEXTURE_2D, t);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR_MIPMAP_LINEAR);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                glTexParameteri(GL_TEXTURE_2D, GL_GENERATE_MIPMAP, 1);
            }
            // The panels are drawn pixel for pixel (or turned, the spinner): no mipmaps.
            for t in &textures[5..] {
                glBindTexture(GL_TEXTURE_2D, *t);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                glTexParameteri(GL_TEXTURE_2D, GL_GENERATE_MIPMAP, 0);
            }
            // The video shader filters itself: each fetch is one texel of one level.
            for t in &textures[..3] {
                glBindTexture(GL_TEXTURE_2D, *t);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST_MIPMAP_NEAREST);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
            }
            Ok(Renderer {
                surface,
                context,
                gl,
                yuv,
                planes: [textures[0], textures[1], textures[2]],
                plane_shapes: [(0, 0, 0); 3],
                picture: None,
                overlays: [textures[3], textures[4]],
                overlay_shown: [false; 2],
                info: String::new(),
                born: Instant::now(),
                log_shown: false,
                keys_page: None,
                keys_pages: Cell::new(1),
                log_end: None,
                log_rows: Cell::new(0),
                log_view: Cell::new((None, 0, 0)),
                ui: RefCell::new(Ui { text: ui::Text::new(), panels: std::array::from_fn(|i| Panel { tex: textures[5 + i], size: (0, 0), key: String::new(), built: None }) }),
                status: String::new(),
                note: String::new(),
                busy: true,
                choices: None,
            })
        }
    }

    pub fn surface(&self) -> &Surface {
        &self.surface
    }

    /// Uploads a frame's planes to be drawn by draw().
    pub fn set_frame(&mut self, frame: &Frame) {
        let wide = frame.layout.sample_bytes() == 2;
        let kind = if wide { GL_UNSIGNED_SHORT } else { GL_UNSIGNED_BYTE };
        // Mipmaps only for a picture drawn under half size, made on the GPU where it can:
        // GL_GENERATE_MIPMAP took 33 ms a frame on one PC.
        let r = self.surface.video_rect(frame.display_width, frame.height);
        let mipmaps = mip_level((frame.width, frame.height), ((r.right - r.left) as f32, (r.bottom - r.top) as f32)).0 > 0;
        for (i, (bytes, w, h, n)) in frame.planes().into_iter().enumerate() {
            let (internal, format) = match (n, wide) {
                (1, false) => (GL_LUMINANCE8, GL_LUMINANCE),
                (_, false) => (GL_LUMINANCE8_ALPHA8, GL_LUMINANCE_ALPHA), // U, V
                (1, true) => (GL_LUMINANCE16, GL_LUMINANCE),
                (_, true) => (GL_LUMINANCE16_ALPHA16, GL_LUMINANCE_ALPHA),
            };
            unsafe {
                glBindTexture(GL_TEXTURE_2D, self.planes[i]);
                glTexParameteri(GL_TEXTURE_2D, GL_GENERATE_MIPMAP, (mipmaps && self.gl.generate_mipmap.is_none()) as i32);
                // Without them, level 0 alone: a mipmap filter on missing levels samples black.
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAX_LEVEL, if mipmaps { 1000 } else { 0 });
                glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
                let (gw, gh, pixels) = (w as i32, h as i32, bytes.as_ptr().cast());
                if self.plane_shapes[i] == (w, h, internal) {
                    glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, gw, gh, format, kind, pixels);
                } else {
                    glTexImage2D(GL_TEXTURE_2D, 0, internal as i32, gw, gh, 0, format, kind, pixels);
                    self.plane_shapes[i] = (w, h, internal);
                }
                if let (true, Some(generate)) = (mipmaps, self.gl.generate_mipmap) {
                    generate(GL_TEXTURE_2D);
                }
            }
        }
        self.picture = Some(Picture {
            width: frame.width,
            height: frame.height,
            display_width: frame.display_width,
            mipmaps,
            scale: match frame.layout {
                Layout::I420 | Layout::Nv12 => 1.0,
                Layout::I420P10 => 65535.0 / 1023.0, // 10 bits in the low bits of 16
                Layout::P010 => 65535.0 / 65472.0,   // 10 bits in the high bits
            },
            // Limited range at the frame's bit depth: 8-bit values tint 10-bit HDR.
            levels: if wide { [64.0 / 1023.0, 512.0 / 1023.0, 1023.0 / 876.0, 1023.0 / 896.0] } else { [16.0 / 255.0, 128.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0] },
            interleaved: frame.layout.interleaved(),
            pq: frame.pq,
            peak_nits: video_peak(frame.scene_nits, frame.content_nits).0 as f32,
            wide: !frame.pq && frame.bt2020,
            to_rgb: to_rgb(frame.matrix),
            chroma_shift: (frame.chroma_shift.0 / frame.width as f32, frame.chroma_shift.1 / frame.height as f32),
        });
    }

    /// Uploads BGRA graphics for overlay `plane` (0 subtitles, 1 menus); None hides them.
    pub fn set_overlay(&mut self, plane: usize, pixels: Option<(&[u8], usize, usize)>) {
        self.overlay_shown[plane] = pixels.is_some();
        if let Some((bgra, width, height)) = pixels {
            let mut size = (0, 0); // these change a few times a second at most
            unsafe { upload(self.overlays[plane], &mut size, bgra, width, height) };
        }
    }

    /// Drops the picture and the disc's graphics: back to black.
    pub fn clear(&mut self) {
        self.picture = None;
        self.overlay_shown = [false; 2];
        self.note.clear();
        self.info.clear();
    }

    /// Shows `text` (one line; empty for none) top left, over the picture.
    pub fn set_note(&mut self, text: &str) {
        self.note = text.to_string();
    }

    /// Shows `text` (empty for none) under the middle; `busy` shows the spinner too.
    pub fn set_status(&mut self, text: &str, busy: bool) {
        self.status = text.to_string();
        self.busy = busy;
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn busy(&self) -> bool {
        self.busy
    }

    /// Shows a list to pick from, `selected` highlighted; None takes it away.
    pub fn set_choices(&mut self, choices: Option<(&str, Vec<String>, usize)>) {
        self.choices = choices.map(|(title, rows, selected)| (title.to_string(), rows, selected));
    }

    /// The list row at window point (x, y), if any: the whole width of a row counts.
    pub fn choice_at(&self, _x: i32, y: i32) -> Option<usize> {
        let (_, rows, _) = self.choices.as_ref()?;
        let (top, line_height) = self.choice_layout(self.surface.client(), rows.len());
        let row = (y - top).div_euclid(line_height);
        (y >= top && (row as usize) < rows.len()).then_some(row as usize)
    }

    /// K: opens the keys overlay, turns to its next page, or closes it after the last;
    /// pressed twice quickly (`double`), closes it.
    pub fn keys_key(&mut self, double: bool) {
        self.keys_page = match self.keys_page {
            _ if double => None,
            None => Some(0),
            Some(p) => (p + 1 < self.keys_pages.get()).then_some(p + 1),
        };
    }

    /// Shows or hides the log over the picture.
    pub fn toggle_log(&mut self) {
        self.log_shown = !self.log_shown;
        self.log_end = None;
    }

    /// Scrolls the log three lines a wheel notch, following the newest again at the end.
    pub fn scroll_log(&mut self, delta: i32) {
        let lines = (delta.abs() * 3 / 120).max(1) as u64;
        let (oldest, newest) = crate::log::span();
        let end = self.log_end.unwrap_or(newest);
        let end = if delta > 0 {
            end.saturating_sub(lines).max((oldest + self.log_rows.get() as u64).min(newest)) // the view stays full
        } else {
            end + lines
        };
        self.log_end = (end < newest).then_some(end);
    }

    pub fn log_shown(&self) -> bool {
        self.log_shown
    }

    /// Shows `text` (lines split by \n; empty for none) top right, over the picture.
    pub fn set_info(&mut self, text: &str) {
        self.info = text.to_string();
    }

    /// How the picture is scaled to the window, for the info panel.
    pub fn scaling(&self) -> String {
        let Some(p) = self.picture else { return String::new() };
        let r = self.surface.video_rect(p.display_width, p.height);
        let ratio = (r.bottom - r.top) as f32 / p.height as f32;
        let config = crate::config::get();
        let filter = match config.scaler {
            Scaler::Bilinear => "bilinear",
            _ if ratio < 1.0 => "Hermite",
            Scaler::Spline36 => "Spline36",
            Scaler::CatmullRom => "Catmull-Rom",
        };
        let dither = if config.dither { "dithered to 8 bits" } else { "not dithered" };
        format!("{}x{} ({ratio:.2}x), {filter}, {dither}", r.right - r.left, r.bottom - r.top)
    }

    /// Draws the frame letterboxed, subtitles, menus and panels on top, and shows it.
    pub fn draw(&self) {
        let c = self.surface.client();
        let (w, h) = self.picture.map_or((16, 9), |p| (p.display_width, p.height)); // menus' place before a frame
        unsafe {
            self.scene(c, self.surface.video_rect(w, h), true);
            if crate::config::get().limited_range {
                // All of it squeezed into 16-235: what's there x 219/255, plus 16/255.
                glDisable(GL_TEXTURE_2D);
                glBlendFunc(GL_ONE, GL_SRC_ALPHA);
                glColor4f(16.0 / 255.0, 16.0 / 255.0, 16.0 / 255.0, 219.0 / 255.0);
                glRecti(0, 0, c.right, c.bottom);
                glColor4f(1.0, 1.0, 1.0, 1.0);
            }
            SwapBuffers(self.surface.hdc);
        }
        DRAWN.store(true, Relaxed);
    }

    /// The picture as a screenshot (screenshot_ui, screenshot_size): bottom-up BGRA rows,
    /// width, height. None: no picture yet.
    pub fn screenshot(&self) -> Option<(Vec<u8>, i32, i32)> {
        let p = self.picture?;
        let config = crate::config::get();
        let c = self.surface.client();
        let r = self.surface.video_rect(p.display_width, p.height);
        let video = Rect { left: 0, top: 0, right: p.display_width as i32, bottom: p.height as i32 };
        let fbo = self.gl.fbo.as_ref().filter(|_| config.screenshot_video_size);
        // At the video's size it's drawn off screen; at the window's, into the back buffer.
        let (canvas, picture, grab) = match (fbo.is_some(), config.screenshot_ui) {
            (true, _) => (video, video, video),
            (false, true) => (c, r, c),
            (false, false) => (c, r, r),
        };
        let (w, h) = (grab.right - grab.left, grab.bottom - grab.top);
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        unsafe {
            let mut target = (0, 0);
            if let Some(f) = fbo {
                glGenTextures(1, &mut target.1);
                glBindTexture(GL_TEXTURE_2D, target.1);
                glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8 as i32, w, h, 0, GL_BGRA, GL_UNSIGNED_BYTE, ptr::null());
                (f.create)(1, &mut target.0);
                (f.bind)(GL_FRAMEBUFFER, target.0);
                (f.texture)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, target.1, 0);
            }
            self.scene(canvas, picture, config.screenshot_ui);
            glPixelStorei(GL_PACK_ALIGNMENT, 1);
            glReadPixels(grab.left, canvas.bottom - grab.bottom, w, h, GL_BGRA, GL_UNSIGNED_BYTE, pixels.as_mut_ptr().cast());
            if let Some(f) = fbo {
                (f.bind)(GL_FRAMEBUFFER, 0);
                (f.delete)(1, &target.0);
                glDeleteTextures(1, &target.1);
            }
        }
        Some((pixels, w, h))
    }

    /// The picture fitted to `r` in a canvas `c` big, its overlays, and with `ui` the panels.
    unsafe fn scene(&self, c: Rect, r: Rect, ui: bool) {
        let video = self.picture.is_some();
        unsafe {
            glViewport(0, 0, c.right, c.bottom);
            glMatrixMode(GL_PROJECTION);
            glLoadIdentity();
            glOrtho(0.0, c.right as f64, c.bottom as f64, 0.0, -1.0, 1.0); // pixels, origin top-left
            glClearColor(0.0, 0.0, 0.0, 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            glEnable(GL_TEXTURE_2D);
            if let Some(p) = self.picture {
                let (gl, yuv) = (&self.gl, &self.yuv);
                (gl.use_program)(yuv.program);
                (gl.uniform1f)(yuv.scale, p.scale);
                (gl.uniform4f)(yuv.levels, p.levels[0], p.levels[1], p.levels[2], p.levels[3]);
                (gl.uniform1i)(yuv.interleaved, p.interleaved as i32);
                (gl.uniform1i)(yuv.pq, p.pq as i32);
                (gl.uniform1i)(yuv.wide, p.wide as i32);
                let config = crate::config::get();
                (gl.uniform1f)(yuv.white_scale, 10000.0 / config.hdr_white);
                (gl.uniform2f)(yuv.peaks, pq_signal(config.hdr_white), pq_signal(p.peak_nits.max(config.hdr_white)));
                (gl.uniform1i)(yuv.kernel, config.scaler as i32);
                (gl.uniform1i)(yuv.dither, config.dither as i32);
                (gl.uniform_matrix3fv)(yuv.to_rgb, 1, 0, p.to_rgb.as_ptr());
                (gl.uniform2f)(yuv.chroma_shift, p.chroma_shift.0, p.chroma_shift.1);
                let shown = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
                let chroma = (p.width.div_ceil(2), p.height.div_ceil(2));
                for (unit, tex) in self.planes.into_iter().enumerate().rev() {
                    (gl.active_texture)(GL_TEXTURE0 + unit as u32);
                    glBindTexture(GL_TEXTURE_2D, tex);
                    let full = if unit == 0 { (p.width, p.height) } else { chroma };
                    // No mipmaps: the window shrank since this frame came; the next has them.
                    let (level, size) = if p.mipmaps { mip_level(full, shown) } else { (0, (full.0 as f32, full.1 as f32)) };
                    glTexParameterf(GL_TEXTURE_2D, GL_TEXTURE_MIN_LOD, level as f32);
                    glTexParameterf(GL_TEXTURE_2D, GL_TEXTURE_MAX_LOD, level as f32);
                    let (size_at, ratio_at) = if unit == 0 { (yuv.size_y, yuv.ratio_y) } else { (yuv.size_c, yuv.ratio_c) };
                    (gl.uniform2f)(size_at, size.0, size.1);
                    (gl.uniform2f)(ratio_at, shown.0 / size.0, shown.1 / size.1);
                }
                glDisable(GL_BLEND);
                rect(r);
                (gl.use_program)(0);
            }
            glEnable(GL_BLEND);
            glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA); // premultiplied alpha
            for (tex, shown) in self.overlays.into_iter().zip(self.overlay_shown) {
                if shown {
                    quad(tex, r);
                }
            }
            if !ui {
                return;
            }
            if !video && !self.overlay_shown.contains(&true) && self.busy {
                self.spinner(c);
            }
            if !self.status.is_empty() {
                self.status_text(c);
            }
            if !self.note.is_empty() {
                self.note_text(c);
            }
            if self.choices.is_some() {
                self.choice_list(c);
            }
            if !self.info.is_empty() {
                self.info_text(c);
            }
            if self.keys_page.is_some() {
                self.keys_overlay(c);
            }
            if self.log_shown {
                self.log(c);
            }
        }
    }

    /// The spinner's arc, turning once a second in the middle of the window.
    unsafe fn spinner(&self, c: Rect) {
        let size = ui::base_size(c.bottom) * 2;
        let (tex, ..) = self.panel(SPINNER, size.to_string(), Duration::ZERO, |_| ui::spinner(size));
        let turn = self.born.elapsed().as_secs_f32().fract() * 360.0;
        let half = size / 2;
        unsafe {
            glPushMatrix();
            glTranslatef((c.right / 2) as f32, (c.bottom / 2) as f32, 0.0);
            glRotatef(turn, 0.0, 0.0, 1.0);
            quad(tex, Rect { left: -half, top: -half, right: size - half, bottom: size - half });
            glPopMatrix();
        }
    }

    /// Panel `i`'s texture and size, remade by `make` when `key` changes (at most every `every`).
    fn panel(&self, i: usize, key: String, every: Duration, make: impl FnOnce(&mut ui::Text) -> ui::Canvas) -> (u32, i32, i32) {
        let mut ui = self.ui.borrow_mut();
        let Ui { text, panels } = &mut *ui;
        let p = &mut panels[i];
        if p.key != key && p.built.is_none_or(|t| t.elapsed() >= every) {
            let canvas = make(text);
            unsafe { upload(p.tex, &mut p.size, &canvas.px, canvas.w, canvas.h) };
            (p.key, p.built) = (key, Some(Instant::now()));
        }
        (p.tex, p.size.0 as i32, p.size.1 as i32)
    }

    /// The status card, centred under the middle.
    unsafe fn status_text(&self, c: Rect) {
        let s = ui::base_size(c.bottom);
        let max_w = c.right * 4 / 5;
        let key = format!("{s} {max_w} {}", self.status);
        let (tex, w, h) = self.panel(STATUS, key, Duration::ZERO, |t| ui::status(t, s, &self.status, max_w));
        unsafe { place(tex, ((c.right - w) / 2, c.bottom * 3 / 4 - h / 2), (w, h)) };
    }

    /// The note, top left.
    unsafe fn note_text(&self, c: Rect) {
        let s = ui::base_size(c.bottom);
        let (tex, w, h) = self.panel(NOTE, format!("{s} {}", self.note), Duration::ZERO, |t| ui::note(t, s, &self.note));
        unsafe { place(tex, (s, s), (w, h)) };
    }

    /// The info panel, top right.
    unsafe fn info_text(&self, c: Rect) {
        let s = ui::base_size(c.bottom);
        let (tex, w, h) = self.panel(INFO, format!("{s} {}", self.info), Duration::ZERO, |t| ui::info(t, s, &self.info));
        unsafe { place(tex, (c.right - s - w, s), (w, h)) };
    }

    /// The keys overlay in the middle: as many pages as the window's height needs, at the
    /// base size, or smaller where the window is too narrow.
    unsafe fn keys_overlay(&self, c: Rect) {
        let base = ui::base_size(c.bottom);
        let menu = self.overlay_shown[crate::overlay::PLANE_IG];
        let page = self.keys_page.unwrap_or(0);
        let (tex, w, h) = self.panel(KEYS, format!("{base} {} {} {menu} {page}", c.right, c.bottom), Duration::ZERO, |t| {
            let help = crate::keys::help(crate::config::get().skip_seconds, menu);
            let mut s = base;
            loop {
                let (canvas, pages) = ui::keys(t, s, &help, page, c.bottom - 2 * base);
                if s <= 9 || canvas.w as i32 <= c.right - 16 {
                    self.keys_pages.set(pages);
                    return canvas;
                }
                s -= 1;
            }
        });
        unsafe { place(tex, ((c.right - w) / 2, (c.bottom - h) / 2), (w, h)) };
    }

    /// The list's first row top and row height, as ui::list lays it out.
    fn choice_layout(&self, c: Rect, rows: usize) -> (i32, i32) {
        let (pad, title_h, row_h) = ui::list_layout(ui::base_size(c.bottom));
        let height = 2 * pad + title_h + row_h * rows as i32;
        ((c.bottom - height) / 2 + pad + title_h, row_h)
    }

    /// The list on a card in the middle, the selected row highlighted.
    unsafe fn choice_list(&self, c: Rect) {
        let Some((title, rows, selected)) = &self.choices else { return };
        let s = ui::base_size(c.bottom);
        let key = format!("{s} {selected} {title}\n{}", rows.join("\n"));
        let (tex, w, h) = self.panel(LIST, key, Duration::ZERO, |t| ui::list(t, s, title, rows, *selected));
        unsafe { place(tex, ((c.right - w) / 2, (c.bottom - h) / 2), (w, h)) };
    }

    /// The log over a darkened window; new lines redraw it at most four times a second.
    unsafe fn log(&self, c: Rect) {
        let s = ui::base_size(c.bottom);
        let rows = ui::log_rows(&mut self.ui.borrow_mut().text, s, c.bottom).2;
        self.log_rows.set(rows);
        let mut lines = crate::log::window(self.log_end, rows);
        if let Some(end) = self.log_end {
            // Scrolled back: say so on the bottom row, or it looks like the log stopped.
            lines.drain(..lines.len().saturating_sub(rows.saturating_sub(1)));
            lines.push(format!("-- {} newer lines below: scroll down --", crate::log::span().1 - end));
        }
        unsafe {
            glDisable(GL_TEXTURE_2D);
            glBlendFunc(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
            glColor4f(0.02, 0.02, 0.03, 0.85);
            glRecti(0, 0, c.right, c.bottom);
            glColor4f(1.0, 1.0, 1.0, 1.0); // textures are multiplied by the current colour
            glEnable(GL_TEXTURE_2D);
            glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
        }
        let key = format!("{s} {} {}\n{}", c.right, c.bottom, lines.join("\n"));
        let view = (self.log_end, c.right, c.bottom);
        let every = if self.log_view.replace(view) == view { Duration::from_millis(250) } else { Duration::ZERO };
        let (tex, w, h) = self.panel(LOG, key, every, |t| ui::log(t, s, (c.right, c.bottom), &lines));
        unsafe { place(tex, (0, 0), (w, h)) };
    }
}

/// The player's own graphics (ui.rs) and the panels' textures, with what each last showed.
struct Ui {
    text: ui::Text,
    panels: [Panel; 7],
}

struct Panel {
    tex: u32,
    size: (usize, usize),
    key: String,
    built: Option<Instant>,
}

const NOTE: usize = 0;
const STATUS: usize = 1;
const LIST: usize = 2;
const INFO: usize = 3;
const LOG: usize = 4;
const SPINNER: usize = 5;
const KEYS: usize = 6;

/// Draws texture `tex` at pixel size `(w, h)` with its top left at `(x, y)`.
unsafe fn place(tex: u32, (x, y): (i32, i32), (w, h): (i32, i32)) {
    unsafe { quad(tex, Rect { left: x, top: y, right: x + w, bottom: y + h }) };
}

impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe {
            wglMakeCurrent(ptr::null_mut(), ptr::null_mut());
            wglDeleteContext(self.context);
            PostMessageW(self.surface.hwnd, WM_APP_DESTROY, 0, 0);
        }
    }
}

/// Keeps the display and PC awake (`true`) or lets them sleep; per thread.
pub fn keep_awake(on: bool) {
    let state = if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED } else { ES_CONTINUOUS };
    unsafe { SetThreadExecutionState(state) };
}

/// Shows `message` in a modal error box.
pub fn error_box(title: &str, message: &str) {
    let (title, message) = (wide(title), wide(message));
    unsafe { MessageBoxW(ptr::null_mut(), message.as_ptr(), title.as_ptr(), MB_ICONERROR) };
}

/// Follows the mouse for cursor hiding: `moved` for a mouse move, else a timer tick.
unsafe fn update_cursor(hwnd: Handle, moved: bool) {
    let before = CURSOR.get();
    let mut at = Point { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut at) };
    let hide_after = CURSOR_AUTOHIDE.load(Relaxed).then(|| crate::config::get().cursor_hide).flatten();
    let c = before.step(at, moved, hide_after, Instant::now());
    if c.hidden != before.hidden {
        let hide = c.hidden;
        // The cursor is shared: set it only while it's over this window's picture.
        let mut client = at;
        let mut r = Rect::default();
        unsafe {
            ScreenToClient(hwnd, &mut client);
            GetClientRect(hwnd, &mut r);
            let inside = client.x >= r.left && client.y >= r.top && client.x < r.right && client.y < r.bottom;
            if inside && WindowFromPoint(at) == hwnd {
                SetCursor(if hide { ptr::null_mut() } else { LoadCursorW(ptr::null_mut(), IDC_ARROW) });
            }
        }
    }
    CURSOR.set(c);
}

/// Switches `hwnd` between its window and borderless fullscreen on its monitor.
unsafe fn toggle_fullscreen(hwnd: Handle) {
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        if let Some(placement) = WINDOWED.take() {
            SetWindowLongW(hwnd, GWL_STYLE, (style | WS_OVERLAPPEDWINDOW) as i32);
            SetWindowPlacement(hwnd, &placement);
            let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED;
            SetWindowPos(hwnd, ptr::null_mut(), 0, 0, 0, 0, keep);
            FULLSCREEN.store(false, Relaxed);
            eprintln!("[DISPLAY] windowed");
            return;
        }
        let mut placement = WindowPlacement { length: size_of::<WindowPlacement>() as u32, ..std::mem::zeroed() };
        let mut monitor = MonitorInfo { size: size_of::<MonitorInfo>() as u32, ..std::mem::zeroed() };
        let chosen = crate::config::get().fullscreen_monitor.and_then(|n| monitors().get(n - 1).copied());
        let on = chosen.unwrap_or_else(|| MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST));
        if GetWindowPlacement(hwnd, &mut placement) == 0 || GetMonitorInfoW(on, &mut monitor) == 0 {
            return;
        }
        SetWindowLongW(hwnd, GWL_STYLE, (style & !WS_OVERLAPPEDWINDOW) as i32);
        let m = monitor.monitor;
        let (w, h) = (m.right - m.left, m.bottom - m.top);
        SetWindowPos(hwnd, ptr::null_mut(), m.left, m.top, w, h, SWP_NOOWNERZORDER | SWP_FRAMECHANGED);
        WINDOWED.set(Some(placement));
        FULLSCREEN.store(true, Relaxed);
        eprintln!("[DISPLAY] fullscreen, {w}x{h}");
    }
}

/// Whether the window is fullscreen now.
static FULLSCREEN: AtomicBool = AtomicBool::new(false);

pub fn fullscreen() -> bool {
    FULLSCREEN.load(Relaxed)
}

/// The screens, left to right (then top to bottom).
fn monitors() -> Vec<Handle> {
    unsafe extern "system" fn add(monitor: Handle, _: Handle, r: *mut Rect, list: isize) -> i32 {
        let list = unsafe { &mut *(list as *mut Vec<(i32, i32, Handle)>) };
        let r = unsafe { *r };
        list.push((r.left, r.top, monitor));
        1
    }
    let mut list: Vec<(i32, i32, Handle)> = Vec::new();
    unsafe { EnumDisplayMonitors(ptr::null_mut(), ptr::null(), add, (&raw mut list) as isize) };
    list.sort_by_key(|&(x, y, _)| (x, y));
    list.into_iter().map(|(.., m)| m).collect()
}

/// The refresh rates (Hz, as Windows lists them) that show pictures `frame_us` apart
/// evenly, best first: the film's rate, then its multiples (1001 rates first for 23.976).
pub fn refresh_rates(frame_us: i64) -> &'static [u32] {
    match frame_us {
        41_688..=41_760 => &[23, 24, 119, 120, 143, 144, 239, 240, 71, 72, 47, 48],
        41_600..41_688 => &[24, 23, 120, 119, 144, 143, 240, 239, 72, 71, 48, 47],
        39_900..=40_100 => &[50, 25, 100, 200, 75],
        33_280..=33_420 | 16_630..=16_720 => &[59, 60, 119, 120, 179, 180, 239, 240, 29, 30],
        19_900..=20_100 => &[50, 100, 200],
        _ => &[],
    }
}

/// Set while we've changed a screen's refresh rate: (its device name, the rate).
static REFRESH: std::sync::Mutex<Option<([u16; 32], u32)>> = std::sync::Mutex::new(None);

impl Surface {
    /// Windows' open dialog for an ISO file or a disc folder's index.bdmv; None: cancelled.
    pub fn pick_disc(&self) -> Option<String> {
        let filter = wide("Blu-ray: an ISO file, or index.bdmv in a disc folder\0*.iso;index.bdmv\0");
        let title = wide("Open a Blu-ray");
        let folder = crate::config::get().open_folder.as_deref().map(wide);
        let mut file = [0u16; 1024];
        let mut ofn: OpenFileName = unsafe { std::mem::zeroed() };
        ofn.size = size_of::<OpenFileName>() as u32;
        ofn.owner = self.hwnd;
        ofn.filter = filter.as_ptr();
        ofn.file = file.as_mut_ptr();
        ofn.max_file = file.len() as u32;
        ofn.title = title.as_ptr();
        ofn.initial_dir = folder.as_ref().map_or(ptr::null(), |f| f.as_ptr());
        ofn.flags = 0x8_0000 | 0x1000 | 0x800 | 0x8; // OFN_EXPLORER, FILEMUSTEXIST, PATHMUSTEXIST, NOCHANGEDIR
        unsafe { CoInitializeEx(ptr::null_mut(), 2) }; // the dialog wants COM on this thread (apartment)
        if unsafe { GetOpenFileNameW(&mut ofn) } == 0 {
            return None;
        }
        let len = file.iter().position(|&c| c == 0).unwrap_or(file.len());
        Some(String::from_utf16_lossy(&file[..len]))
    }

    /// Switches the window's screen to a rate for pictures `frame_us` apart; None puts it
    /// back. Temporary (CDS_FULLSCREEN): Windows undoes it when the player exits.
    pub fn match_refresh(&self, frame_us: Option<i64>) {
        let mut changed = REFRESH.lock().unwrap();
        unsafe {
            if frame_us.is_none() {
                if let Some((device, _)) = changed.take() {
                    ChangeDisplaySettingsExW(device.as_ptr(), ptr::null(), ptr::null_mut(), 0, ptr::null_mut());
                    eprintln!("[DISPLAY] refresh rate back as it was");
                }
                return;
            }
            let mut info = MonitorInfoEx { info: MonitorInfo { size: size_of::<MonitorInfoEx>() as u32, ..std::mem::zeroed() }, device: [0; 32] };
            if GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), (&raw mut info).cast()) == 0 {
                return;
            }
            let device = info.device;
            let mut now: DevMode = std::mem::zeroed();
            now.size = size_of::<DevMode>() as u16;
            if EnumDisplaySettingsW(device.as_ptr(), ENUM_CURRENT_SETTINGS, &mut now) == 0 {
                return;
            }
            let fits = refresh_rates(frame_us.unwrap_or(0));
            if changed.is_none() && fits.contains(&now.frequency) {
                return; // already a rate that shows it evenly
            }
            let rates = display_rates(&device, &now);
            let Some(&hz) = fits.iter().find(|r| rates.contains(r)) else {
                eprintln!("[DISPLAY] no refresh rate for {} us pictures at {}x{} (has {rates:?} Hz)", frame_us.unwrap_or(0), now.width, now.height);
                return;
            };
            if hz == now.frequency || changed.is_some_and(|(_, was)| was == hz) {
                return;
            }
            let mut want = now;
            want.fields = DM_DISPLAYFREQUENCY;
            want.frequency = hz;
            let result = ChangeDisplaySettingsExW(device.as_ptr(), &want, ptr::null_mut(), CDS_FULLSCREEN, ptr::null_mut());
            eprintln!("[DISPLAY] refresh rate {} Hz -> {hz} Hz: {}", now.frequency, if result == 0 { "done".to_string() } else { format!("failed ({result})") });
            if result == 0 && changed.is_none() {
                *changed = Some((device, hz));
            }
        }
    }
}

/// The progressive refresh rates `device` has at the resolution and depth of `now`.
unsafe fn display_rates(device: &[u16; 32], now: &DevMode) -> Vec<u32> {
    let mut rates = Vec::new();
    let mut mode: DevMode = unsafe { std::mem::zeroed() };
    mode.size = size_of::<DevMode>() as u16;
    let mut i = 0;
    while unsafe { EnumDisplaySettingsW(device.as_ptr(), i, &mut mode) } != 0 {
        if (mode.width, mode.height, mode.bits) == (now.width, now.height, now.bits) && mode.display_flags & DM_INTERLACED == 0 && !rates.contains(&mode.frequency) {
            rates.push(mode.frequency);
        }
        i += 1;
    }
    rates
}

/// DEVMODEW, the display fields named.
#[repr(C)]
#[derive(Clone, Copy)]
struct DevMode {
    name: [u16; 32],
    spec_version: u16,
    driver_version: u16,
    size: u16,
    driver_extra: u16,
    fields: u32,
    _printer: [u8; 92], // position, orientation and the printer fields
    bits: u32,
    width: u32,
    height: u32,
    display_flags: u32,
    frequency: u32,
    _rest: [u32; 8],
}

#[repr(C)]
struct MonitorInfoEx {
    info: MonitorInfo,
    device: [u16; 32],
}

/// (Re)fills texture `tex`, reallocating it when the size changes.
unsafe fn upload(tex: u32, size: &mut (usize, usize), bgra: &[u8], width: usize, height: usize) {
    unsafe {
        glBindTexture(GL_TEXTURE_2D, tex);
        glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
        let pixels = bgra.as_ptr().cast();
        let (w, h) = (width as i32, height as i32);
        if *size == (width, height) {
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, w, h, GL_BGRA, GL_UNSIGNED_BYTE, pixels);
        } else {
            glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8 as i32, w, h, 0, GL_BGRA, GL_UNSIGNED_BYTE, pixels);
            *size = (width, height);
        }
    }
}

unsafe fn quad(tex: u32, r: Rect) {
    unsafe {
        glBindTexture(GL_TEXTURE_2D, tex);
        rect(r);
    }
}

/// A rectangle with the whole texture on it.
unsafe fn rect(r: Rect) {
    let (l, t, rt, b) = (r.left as f32, r.top as f32, r.right as f32, r.bottom as f32);
    unsafe {
        glBegin(GL_QUADS);
        glTexCoord2f(0.0, 0.0);
        glVertex2f(l, t);
        glTexCoord2f(1.0, 0.0);
        glVertex2f(rt, t);
        glTexCoord2f(1.0, 1.0);
        glVertex2f(rt, b);
        glTexCoord2f(0.0, 1.0);
        glVertex2f(l, b);
        glEnd();
    }
}

/// The mipmap level (and its size) to sample a plane shown at `shown` pixels: at least
/// a texel per pixel, so the shader's 6x6 texels cover a shrinking filter.
fn mip_level(size: (usize, usize), shown: (f32, f32)) -> (u32, (f32, f32)) {
    // A minimized window shows 0 pixels; at least 1 ends the loop before the shift wraps.
    let shown = (shown.0.max(1.0), shown.1.max(1.0));
    let mut level = 0;
    while (size.0 >> (level + 1)) as f32 >= shown.0 && (size.1 >> (level + 1)) as f32 >= shown.1 {
        level += 1;
    }
    (level, ((size.0 >> level).max(1) as f32, (size.1 >> level).max(1) as f32))
}

/// Limited-range Y'CbCr (Y' 0..1, Cb and Cr -0.5..0.5) to R'G'B', column-major for GL.
fn to_rgb(matrix: Matrix) -> [f32; 9] {
    // Each standard is defined by its red and blue luma weights; the rest follows.
    let (kr, kb) = match matrix {
        Matrix::Bt601 => (0.299, 0.114),
        Matrix::Bt709 => (0.2126, 0.0722),
        Matrix::Bt2020 => (0.2627, 0.0593),
    };
    let kg = 1.0 - kr - kb;
    let (r_cr, b_cb) = (2.0 * (1.0 - kr), 2.0 * (1.0 - kb));
    let (g_cb, g_cr) = (b_cb * kb / kg, r_cr * kr / kg);
    [1.0, 1.0, 1.0, 0.0, -g_cb, b_cb, r_cr, -g_cr, 0.0]
}

const YUV_VERTEX: &CStr = c"#version 110
void main() {
    gl_TexCoord[0] = gl_MultiTexCoord0;
    gl_Position = ftransform();
}";

/// Y'CbCr planes to the screen's RGB: each plane scaled from 6x6 texels (Spline36 up,
/// Hermite down, as mpv), HDR10 tone-mapped with BT.2390's curve on the brightest
/// channel, then dithered to 8 bits.
const YUV_FRAGMENT: &CStr = c"#version 110
uniform sampler2D tex_y, tex_u, tex_v;
uniform float scale;
uniform vec4 levels;
uniform bool interleaved;
uniform bool pq;
uniform bool wide; // SDR in BT.2020's colours
uniform int kernel; // 0 Spline36, 1 Catmull-Rom, 2 bilinear
uniform bool dither;
uniform float white_scale; // 10000 nits over the nits shown as white (203: HDR's reference white)
uniform mat3 to_rgb;
uniform vec2 chroma_shift;
uniform vec2 size_y, size_c;   // texels, at the mipmap level sampled
uniform vec2 ratio_y, ratio_c; // screen pixels per texel there
const mat3 bt2020_to_bt709 = mat3(1.6605, -0.1246, -0.0182, -0.5876, 1.1329, -0.1006, -0.0728, -0.0083, 1.1187);

vec3 pq_to_light(vec3 e) {
    vec3 p = pow(clamp(e, 0.0, 1.0), vec3(1.0 / 78.84375));
    return pow(max(p - 0.8359375, 0.0) / (18.8515625 - 18.6875 * p), vec3(1.0 / 0.1593017578125)) * white_scale;
}

uniform vec2 peaks; // PQ signal of white (the screen's peak) and of the video's peak

// Light in units of white back to its PQ signal.
float light_to_pq(float x) {
    float p = pow(x / white_scale, 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);
}

// BT.2390's EETF: PQ signal e of video peaking at peaks.y onto a screen peaking at peaks.x,
// bent in PQ steps from a knee up so highlights stay apart.
float eetf(float e) {
    float top = peaks.x / peaks.y; // the screen's peak, as a share of the video's
    float knee = max(1.5 * top - 0.5, 0.0);
    float n = e / peaks.y;
    if (knee >= 1.0 || n <= knee) return e;
    float t = (min(n, 1.0) - knee) / (1.0 - knee), t2 = t * t, t3 = t2 * t;
    return ((2.0 * t3 - 3.0 * t2 + 1.0) * knee + (t3 - 2.0 * t2 + t) * (1.0 - knee) + (3.0 * t2 - 2.0 * t3) * top) * peaks.y;
}

float weight(float d, float ratio) {
    float x = abs(d);
    if (kernel == 2) {
        x *= min(ratio, 1.0);
        return max(1.0 - x, 0.0);
    }
    if (ratio < 1.0) {
        x *= ratio;
        return x < 1.0 ? (2.0 * x - 3.0) * x * x + 1.0 : 0.0;
    }
    if (kernel == 1) {
        if (x < 1.0) return (1.5 * x - 2.5) * x * x + 1.0;
        if (x < 2.0) return ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0;
        return 0.0;
    }
    if (x < 1.0) return ((13.0 / 11.0 * x - 453.0 / 209.0) * x - 3.0 / 209.0) * x + 1.0;
    if (x < 2.0) { x -= 1.0; return ((-6.0 / 11.0 * x + 270.0 / 209.0) * x - 156.0 / 209.0) * x; }
    if (x < 3.0) { x -= 2.0; return ((1.0 / 11.0 * x - 45.0 / 209.0) * x + 26.0 / 209.0) * x; }
    return 0.0;
}

vec4 filtered(sampler2D tex, vec2 t, vec2 size, vec2 ratio) {
    vec2 pos = t * size - 0.5;
    vec2 base = floor(pos);
    vec2 f = pos - base;
    vec4 sum = vec4(0.0);
    float total = 0.0;
    for (int j = -2; j <= 3; j++) {
        float wy = weight(float(j) - f.y, ratio.y);
        for (int i = -2; i <= 3; i++) {
            float w = weight(float(i) - f.x, ratio.x) * wy;
            sum += w * texture2D(tex, (base + vec2(float(i), float(j)) + 0.5) / size);
            total += w;
        }
    }
    return sum / total;
}

float bayer2(vec2 a) {
    a = floor(a);
    return fract(a.x / 2.0 + a.y * a.y * 0.75);
}

// 16x16 Bayer matrix, 0..255/256: each 2x2 step nests the next.
float bayer16(vec2 a) {
    return bayer2(a) + bayer2(a * 0.5) / 4.0 + bayer2(a * 0.25) / 16.0 + bayer2(a * 0.125) / 64.0;
}

void main() {
    vec2 t = gl_TexCoord[0].st;
    vec2 tc = t + chroma_shift;
    vec4 u = filtered(tex_u, tc, size_c, ratio_c);
    vec2 c = interleaved ? u.ra : vec2(u.r, filtered(tex_v, tc, size_c, ratio_c).r);
    vec3 ycc = vec3(filtered(tex_y, t, size_y, ratio_y).r, c) * scale;
    vec3 rgb = to_rgb * vec3((ycc.x - levels.x) * levels.z, (ycc.yz - levels.y) * levels.w);
    if (pq) {
        vec3 light = max(bt2020_to_bt709 * pq_to_light(rgb), 0.0);
        float peak = max(max(light.r, light.g), max(light.b, 0.000001));
        rgb = pow(clamp(light * (pq_to_light(vec3(eetf(light_to_pq(peak)))).r / peak), 0.0, 1.0), vec3(1.0 / 2.4));
    } else if (wide) {
        rgb = pow(clamp(bt2020_to_bt709 * pow(clamp(rgb, 0.0, 1.0), vec3(2.4)), 0.0, 1.0), vec3(1.0 / 2.4));
    }
    gl_FragColor = vec4(clamp(rgb, 0.0, 1.0) + (dither ? (bayer16(gl_FragCoord.xy) - 0.5) / 255.0 : 0.0), 1.0);
}";

/// The peak HDR video is tone-mapped from, in nits, and its source: HDR10+, MaxCLL, else 1000.
pub fn video_peak(scene_nits: Option<u32>, content_nits: Option<u32>) -> (u32, &'static str) {
    // A bogus or tiny value (some discs give 0-50) would make everything look clipped.
    match (scene_nits, content_nits.filter(|&n| n >= 400)) {
        (Some(n), _) => (n.min(10000), "this scene"),
        (None, Some(n)) => (n.min(10000), "the film"),
        _ => (1000, "assumed"),
    }
}

/// The PQ signal (SMPTE ST 2084) for light of `nits`.
fn pq_signal(nits: f32) -> f32 {
    let p = (nits / 10000.0).clamp(0.0, 1.0).powf(0.159_301_76);
    ((0.8359375 + 18.851_563 * p) / (1.0 + 18.6875 * p)).powf(78.84375)
}

/// The video shader and where its uniforms are.
struct YuvShader {
    program: u32,
    scale: i32,
    levels: i32,
    interleaved: i32,
    pq: i32,
    wide: i32,
    white_scale: i32,
    peaks: i32,
    kernel: i32,
    dither: i32,
    to_rgb: i32,
    chroma_shift: i32,
    size_y: i32,
    size_c: i32,
    ratio_y: i32,
    ratio_c: i32,
}

impl YuvShader {
    unsafe fn compile(gl: &Gl2) -> Result<YuvShader, String> {
        let log = |text: &[c_char]| unsafe { CStr::from_ptr(text.as_ptr()) }.to_string_lossy().into_owned();
        let shader = |kind, source: &CStr| unsafe {
            let shader = (gl.create_shader)(kind);
            (gl.shader_source)(shader, 1, &source.as_ptr(), ptr::null());
            (gl.compile_shader)(shader);
            let (mut ok, mut text) = (0, [0 as c_char; 1024]);
            (gl.get_shader_iv)(shader, GL_COMPILE_STATUS, &mut ok);
            if ok == 0 {
                (gl.get_shader_info_log)(shader, text.len() as i32, ptr::null_mut(), text.as_mut_ptr());
                return Err(format!("video shader: {}", log(&text)));
            }
            Ok(shader)
        };
        unsafe {
            let program = (gl.create_program)();
            (gl.attach_shader)(program, shader(GL_VERTEX_SHADER, YUV_VERTEX)?);
            (gl.attach_shader)(program, shader(GL_FRAGMENT_SHADER, YUV_FRAGMENT)?);
            (gl.link_program)(program);
            let mut ok = 0;
            (gl.get_program_iv)(program, GL_LINK_STATUS, &mut ok);
            if ok == 0 {
                return Err("video shader: linking failed".into());
            }
            let at = |name: &CStr| (gl.get_uniform_location)(program, name.as_ptr());
            (gl.use_program)(program);
            for (unit, name) in [c"tex_y", c"tex_u", c"tex_v"].into_iter().enumerate() {
                (gl.uniform1i)(at(name), unit as i32);
            }
            (gl.use_program)(0);
            Ok(YuvShader {
                program,
                scale: at(c"scale"),
                levels: at(c"levels"),
                interleaved: at(c"interleaved"),
                pq: at(c"pq"),
                wide: at(c"wide"),
                white_scale: at(c"white_scale"),
                peaks: at(c"peaks"),
                kernel: at(c"kernel"),
                dither: at(c"dither"),
                to_rgb: at(c"to_rgb"),
                chroma_shift: at(c"chroma_shift"),
                size_y: at(c"size_y"),
                size_c: at(c"size_c"),
                ratio_y: at(c"ratio_y"),
                ratio_c: at(c"ratio_c"),
            })
        }
    }
}

/// OpenGL 2.0 calls: opengl32.dll exports only 1.1, so they come from the driver.
struct Gl2 {
    create_shader: unsafe extern "system" fn(u32) -> u32,
    shader_source: unsafe extern "system" fn(u32, i32, *const *const c_char, *const i32),
    compile_shader: unsafe extern "system" fn(u32),
    get_shader_iv: unsafe extern "system" fn(u32, u32, *mut i32),
    get_shader_info_log: unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char),
    create_program: unsafe extern "system" fn() -> u32,
    attach_shader: unsafe extern "system" fn(u32, u32),
    link_program: unsafe extern "system" fn(u32),
    get_program_iv: unsafe extern "system" fn(u32, u32, *mut i32),
    use_program: unsafe extern "system" fn(u32),
    get_uniform_location: unsafe extern "system" fn(u32, *const c_char) -> i32,
    uniform1i: unsafe extern "system" fn(i32, i32),
    uniform1f: unsafe extern "system" fn(i32, f32),
    uniform2f: unsafe extern "system" fn(i32, f32, f32),
    uniform4f: unsafe extern "system" fn(i32, f32, f32, f32, f32),
    uniform_matrix3fv: unsafe extern "system" fn(i32, i32, u8, *const f32),
    active_texture: unsafe extern "system" fn(u32),
    generate_mipmap: Option<unsafe extern "system" fn(u32)>, // GL 3.0 or EXT_framebuffer_object
    fbo: Option<Fbo>,                                        // for screenshots at the video's size
}

/// Framebuffer objects (GL 3.0 or EXT_framebuffer_object): drawing off screen.
struct Fbo {
    create: unsafe extern "system" fn(i32, *mut u32),
    bind: unsafe extern "system" fn(u32, u32),
    texture: unsafe extern "system" fn(u32, u32, u32, u32, i32),
    delete: unsafe extern "system" fn(i32, *const u32),
}

impl Gl2 {
    /// Needs the GL context current.
    unsafe fn load() -> Option<Gl2> {
        fn get<T: Copy>(name: &CStr) -> Option<T> {
            let p = unsafe { wglGetProcAddress(name.as_ptr()) };
            // Some drivers return 1, 2, 3 or -1 instead of NULL for "no such function".
            ((p as isize) > 3).then(|| unsafe { std::mem::transmute_copy(&p) })
        }
        Some(Gl2 {
            create_shader: get(c"glCreateShader")?,
            shader_source: get(c"glShaderSource")?,
            compile_shader: get(c"glCompileShader")?,
            get_shader_iv: get(c"glGetShaderiv")?,
            get_shader_info_log: get(c"glGetShaderInfoLog")?,
            create_program: get(c"glCreateProgram")?,
            attach_shader: get(c"glAttachShader")?,
            link_program: get(c"glLinkProgram")?,
            get_program_iv: get(c"glGetProgramiv")?,
            use_program: get(c"glUseProgram")?,
            get_uniform_location: get(c"glGetUniformLocation")?,
            uniform1i: get(c"glUniform1i")?,
            uniform1f: get(c"glUniform1f")?,
            uniform2f: get(c"glUniform2f")?,
            uniform4f: get(c"glUniform4f")?,
            uniform_matrix3fv: get(c"glUniformMatrix3fv")?,
            active_texture: get(c"glActiveTexture")?,
            generate_mipmap: get(c"glGenerateMipmap").or_else(|| get(c"glGenerateMipmapEXT")),
            fbo: (|| Some(Fbo { create: get(c"glGenFramebuffers")?, bind: get(c"glBindFramebuffer")?, texture: get(c"glFramebufferTexture2D")?, delete: get(c"glDeleteFramebuffers")? }))().or_else(
                || Some(Fbo { create: get(c"glGenFramebuffersEXT")?, bind: get(c"glBindFramebufferEXT")?, texture: get(c"glFramebufferTexture2DEXT")?, delete: get(c"glDeleteFramebuffersEXT")? }),
            ),
        })
    }
}

/// Two presses of a key closer than this are a double press (Windows' double-click time).
const DOUBLE_PRESS: Duration = Duration::from_millis(500);

/// The key's code, with keys::DOUBLE when it's the second of two quick presses.
fn double_press(vk: u32) -> u32 {
    thread_local!(static LAST: Cell<Option<(u32, Instant)>> = const { Cell::new(None) });
    let now = Instant::now();
    match LAST.get() {
        Some((last, at)) if last == vk && now - at < DOUBLE_PRESS => {
            LAST.set(None); // a third press starts again
            vk | crate::keys::DOUBLE
        }
        _ => {
            LAST.set(Some((vk, now)));
            vk
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: Handle, msg: u32, wparam: usize, lparam: isize) -> isize {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    let event = match msg {
        // Hidden at once; destroyed once the playback thread is done drawing on it.
        WM_CLOSE => {
            unsafe { ShowWindow(hwnd, SW_HIDE) };
            Event::Close
        }
        WM_APP_DESTROY => {
            unsafe { DestroyWindow(hwnd) };
            return 0;
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        WM_PAINT => {
            let mut ps: PaintStruct = unsafe { std::mem::zeroed() };
            unsafe {
                BeginPaint(hwnd, &mut ps);
                EndPaint(hwnd, &ps);
            }
            Event::Paint // the playback thread redraws the frame
        }
        WM_SIZE => Event::Paint,
        WM_SIZING if crate::config::get().keep_aspect => {
            let (mut window, mut client) = (Rect::default(), Rect::default());
            unsafe {
                GetWindowRect(hwnd, &mut window);
                GetClientRect(hwnd, &mut client);
                let border = (window.right - window.left - client.right, window.bottom - window.top - client.bottom);
                keep_aspect(&mut *(lparam as *mut Rect), wparam, border);
            }
            return 1;
        }
        WM_ERASEBKGND if DRAWN.load(Relaxed) => return 1, // every draw covers the whole client area
        WM_KEYDOWN | WM_SYSKEYDOWN if !(0x10..=0x12).contains(&wparam) => {
            // Alt combinations go to Windows first (Alt+F4, Alt+Space); bound ones also act here.
            let windows = (msg == WM_SYSKEYDOWN).then(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) });
            let held = |vk| unsafe { GetKeyState(vk) } < 0;
            let modifiers = [(0x11, crate::keys::CTRL), (0x10, crate::keys::SHIFT), (0x12, crate::keys::ALT)];
            let vk = modifiers.into_iter().filter(|&(k, _)| held(k)).fold(wparam as u32, |vk, (_, bit)| vk | bit);
            let event = if crate::keys::is(vk, crate::keys::Action::Fullscreen) {
                unsafe { toggle_fullscreen(hwnd) };
                None
            } else if lparam & (1 << 30) != 0 {
                Some(Event::Key(vk)) // held down: repeats
            } else {
                Some(Event::Key(double_press(vk)))
            };
            if let Some(event) = event {
                EVENTS.with_borrow(|tx| tx.as_ref().map(|tx| tx.send(event)));
            }
            return windows.unwrap_or(0);
        }
        WM_TIMER if wparam == CURSOR_TIMER => {
            unsafe { update_cursor(hwnd, false) };
            return 0;
        }
        WM_SETCURSOR if CURSOR.get().hidden && (lparam & 0xFFFF) as u32 == HTCLIENT => {
            unsafe { SetCursor(ptr::null_mut()) };
            return 1;
        }
        WM_MOUSEMOVE => {
            unsafe { update_cursor(hwnd, true) };
            Event::MouseMove(x, y)
        }
        WM_LBUTTONDOWN => Event::Click(x, y),
        WM_MOUSEWHEEL => Event::Wheel((wparam >> 16) as u16 as i16 as i32),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    };
    EVENTS.with_borrow(|tx| tx.as_ref().map(|tx| tx.send(event)));
    0
}

/// Reshapes the window rect being dragged by `edge` so its client area stays 16:9.
fn keep_aspect(r: &mut Rect, edge: usize, border: (i32, i32)) {
    let (w, h) = (r.right - r.left - border.0, r.bottom - r.top - border.1);
    match edge {
        WMSZ_LEFT | WMSZ_RIGHT => r.bottom = r.top + w * 9 / 16 + border.1,
        WMSZ_TOP | WMSZ_BOTTOM => r.right = r.left + h * 16 / 9 + border.0,
        WMSZ_TOPLEFT | WMSZ_TOPRIGHT => r.top = r.bottom - w * 9 / 16 - border.1, // corners: the width leads
        _ => r.bottom = r.top + w * 9 / 16 + border.1,
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

// ── Win32 ────────────────────────────────────────────────────────────────────

const WM_DESTROY: u32 = 0x0002;
const WM_SIZE: u32 = 0x0005;
const WM_PAINT: u32 = 0x000F;
const WM_CLOSE: u32 = 0x0010;
const WM_ERASEBKGND: u32 = 0x0014;
const BLACK_BRUSH: i32 = 4;
const WM_KEYDOWN: u32 = 0x0100;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_TIMER: u32 = 0x0113;
const WM_SIZING: u32 = 0x0214;
const WMSZ_LEFT: usize = 1; // WM_SIZING's edges
const WMSZ_RIGHT: usize = 2;
const WMSZ_TOP: usize = 3;
const WMSZ_TOPLEFT: usize = 4;
const WMSZ_TOPRIGHT: usize = 5;
const WMSZ_BOTTOM: usize = 6;
const WM_SETCURSOR: u32 = 0x0020;
const HTCLIENT: u32 = 1;
const WM_APP_DESTROY: u32 = 0x8000; // WM_APP: the playback thread is done with the window
const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const CW_USEDEFAULT: i32 = 0x8000_0000_u32 as i32;
const CS_VREDRAW: u32 = 0x1;
const CS_HREDRAW: u32 = 0x2;
const CS_OWNDC: u32 = 0x20;
const IDC_ARROW: *const u16 = 32512 as *const u16;
const SM_CXICON: i32 = 11;
const SM_CXSMICON: i32 = 49;
const IMAGE_ICON: u32 = 1;
const LOGPIXELSX: i32 = 88;
const SPI_GETWORKAREA: u32 = 0x30;
const HWND_TOPMOST: Handle = -1isize as Handle;
const ENUM_CURRENT_SETTINGS: u32 = 0xFFFF_FFFF;
const DM_DISPLAYFREQUENCY: u32 = 0x40_0000;
const DM_INTERLACED: u32 = 0x2;
const CDS_FULLSCREEN: u32 = 0x4;
const GWL_STYLE: i32 = -16;
const SWP_NOSIZE: u32 = 0x1;
const SWP_NOMOVE: u32 = 0x2;
const SWP_NOZORDER: u32 = 0x4;
const SWP_FRAMECHANGED: u32 = 0x20;
const SWP_NOOWNERZORDER: u32 = 0x200;
const MONITOR_DEFAULTTONEAREST: u32 = 2;
const SW_HIDE: i32 = 0;
const MB_ICONERROR: u32 = 0x10;
const ES_SYSTEM_REQUIRED: u32 = 0x1;
const ES_DISPLAY_REQUIRED: u32 = 0x2;
const ES_CONTINUOUS: u32 = 0x8000_0000;
const PFD_DOUBLEBUFFER: u32 = 0x1;
const PFD_DRAW_TO_WINDOW: u32 = 0x4;
const PFD_SUPPORT_OPENGL: u32 = 0x20;

#[repr(C)]
struct WndClassExW {
    size: u32,
    style: u32,
    wndproc: Option<unsafe extern "system" fn(Handle, u32, usize, isize) -> isize>,
    cls_extra: i32,
    wnd_extra: i32,
    instance: Handle,
    icon: Handle,
    cursor: Handle,
    background: Handle,
    menu_name: *const u16,
    class_name: *const u16,
    icon_small: Handle,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: Handle,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: Point,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WindowPlacement {
    length: u32,
    flags: u32,
    show_cmd: u32,
    min_position: Point,
    max_position: Point,
    normal_position: Rect,
}

#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}

#[repr(C)]
struct PaintStruct {
    hdc: Handle,
    erase: i32,
    paint: Rect,
    restore: i32,
    inc_update: i32,
    reserved: [u8; 32],
}

#[repr(C)]
struct PixelFormatDescriptor {
    size: u16,
    version: u16,
    flags: u32,
    pixel_type: u8, // 0: RGBA
    color_bits: u8,
    channel_bits_and_shifts: [u8; 6], // red, green, blue
    alpha_bits: u8,
    alpha_shift: u8,
    accum_bits: [u8; 5],
    depth_bits: u8,
    stencil_bits: u8,
    aux_buffers: u8,
    layer_type: u8, // 0: main plane
    reserved: u8,
    layer_mask: u32,
    visible_mask: u32,
    damage_mask: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn SetThreadExecutionState(flags: u32) -> u32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassExW(wc: *const WndClassExW) -> u16;
    fn CreateWindowExW(ex_style: u32, class: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: Handle, menu: Handle, instance: Handle, param: *mut c_void) -> Handle;
    fn DefWindowProcW(hwnd: Handle, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: Handle, min: u32, max: u32) -> i32;
    fn PostMessageW(hwnd: Handle, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn DestroyWindow(hwnd: Handle) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostQuitMessage(code: i32);
    fn AdjustWindowRect(rect: *mut Rect, style: u32, menu: i32) -> i32;
    fn GetClientRect(hwnd: Handle, rect: *mut Rect) -> i32;
    fn GetWindowRect(hwnd: Handle, rect: *mut Rect) -> i32;
    fn GetDC(hwnd: Handle) -> Handle;
    fn ReleaseDC(hwnd: Handle, hdc: Handle) -> i32;
    fn SetProcessDPIAware() -> i32;
    fn SystemParametersInfoW(action: u32, param: u32, data: *mut c_void, ini: u32) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn LoadImageW(instance: Handle, name: *const u16, kind: u32, w: i32, h: i32, flags: u32) -> Handle;
    fn BeginPaint(hwnd: Handle, ps: *mut PaintStruct) -> Handle;
    fn EndPaint(hwnd: Handle, ps: *const PaintStruct) -> i32;
    fn LoadCursorW(instance: Handle, name: *const u16) -> Handle;
    fn GetWindowLongW(hwnd: Handle, index: i32) -> i32;
    fn SetWindowLongW(hwnd: Handle, index: i32, value: i32) -> i32;
    fn GetWindowPlacement(hwnd: Handle, placement: *mut WindowPlacement) -> i32;
    fn SetWindowPlacement(hwnd: Handle, placement: *const WindowPlacement) -> i32;
    fn SetWindowPos(hwnd: Handle, after: Handle, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
    fn MonitorFromWindow(hwnd: Handle, flags: u32) -> Handle;
    fn GetMonitorInfoW(monitor: Handle, info: *mut MonitorInfo) -> i32;
    fn EnumDisplayMonitors(hdc: Handle, clip: *const Rect, callback: unsafe extern "system" fn(Handle, Handle, *mut Rect, isize) -> i32, data: isize) -> i32;
    fn EnumDisplaySettingsW(device: *const u16, mode: u32, devmode: *mut DevMode) -> i32;
    fn ChangeDisplaySettingsExW(device: *const u16, devmode: *const DevMode, hwnd: Handle, flags: u32, param: *mut c_void) -> i32;
    fn ShowWindow(hwnd: Handle, cmd: i32) -> i32;
    fn MessageBoxW(hwnd: Handle, text: *const u16, caption: *const u16, kind: u32) -> i32;
    fn SetTimer(hwnd: Handle, id: usize, ms: u32, func: *const c_void) -> usize;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn SetCursor(cursor: Handle) -> Handle;
    fn WindowFromPoint(point: Point) -> Handle;
    fn ScreenToClient(hwnd: Handle, point: *mut Point) -> i32;
    fn GetKeyState(vk: i32) -> i16;
}

#[repr(C)]
struct OpenFileName {
    size: u32,
    owner: Handle,
    instance: Handle,
    filter: *const u16,
    custom_filter: *mut u16,
    max_custom_filter: u32,
    filter_index: u32,
    file: *mut u16,
    max_file: u32,
    file_title: *mut u16,
    max_file_title: u32,
    initial_dir: *const u16,
    title: *const u16,
    flags: u32,
    file_offset: u16,
    extension_offset: u16,
    default_extension: *const u16,
    custom_data: isize,
    hook: *const c_void,
    template: *const u16,
    reserved: *mut c_void,
    reserved2: u32,
    flags_ex: u32,
}

#[link(name = "comdlg32")]
unsafe extern "system" {
    fn GetOpenFileNameW(ofn: *mut OpenFileName) -> i32;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, model: u32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn GetDeviceCaps(hdc: Handle, index: i32) -> i32;
    fn GetStockObject(object: i32) -> Handle;
    fn ChoosePixelFormat(hdc: Handle, pfd: *const PixelFormatDescriptor) -> i32;
    fn SetPixelFormat(hdc: Handle, format: i32, pfd: *const PixelFormatDescriptor) -> i32;
    fn SwapBuffers(hdc: Handle) -> i32;
}

// ── OpenGL 1.1 (plus constants from 1.2/1.4 that every driver has) ───────────

const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_LINEAR: i32 = 0x2601;
const GL_LINEAR_MIPMAP_LINEAR: i32 = 0x2703;
const GL_NEAREST: i32 = 0x2600;
const GL_NEAREST_MIPMAP_NEAREST: i32 = 0x2700;
const GL_TEXTURE_MIN_LOD: u32 = 0x813A;
const GL_TEXTURE_MAX_LOD: u32 = 0x813B;
const GL_TEXTURE_MAX_LEVEL: u32 = 0x813D;
const GL_CLAMP_TO_EDGE: i32 = 0x812F;
const GL_GENERATE_MIPMAP: u32 = 0x8191;
const GL_RGBA8: u32 = 0x8058;
const GL_BGRA: u32 = 0x80E1;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
const GL_PACK_ALIGNMENT: u32 = 0x0D05;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_BLEND: u32 = 0x0BE2;
const GL_ONE: u32 = 1;
const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
const GL_QUADS: u32 = 0x0007;
const GL_SRC_ALPHA: u32 = 0x0302;
const GL_PROJECTION: u32 = 0x1701;
const GL_LUMINANCE: u32 = 0x1909;
const GL_LUMINANCE_ALPHA: u32 = 0x190A;
const GL_LUMINANCE8: u32 = 0x8040;
const GL_LUMINANCE16: u32 = 0x8042;
const GL_LUMINANCE8_ALPHA8: u32 = 0x8045;
const GL_LUMINANCE16_ALPHA16: u32 = 0x8048;
const GL_UNSIGNED_SHORT: u32 = 0x1403;
const GL_TEXTURE0: u32 = 0x84C0;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;

#[link(name = "opengl32")]
unsafe extern "system" {
    fn wglCreateContext(hdc: Handle) -> Handle;
    fn wglMakeCurrent(hdc: Handle, context: Handle) -> i32;
    fn wglDeleteContext(context: Handle) -> i32;
    fn wglGetProcAddress(name: *const c_char) -> *mut c_void;
    fn glViewport(x: i32, y: i32, width: i32, height: i32);
    fn glMatrixMode(mode: u32);
    fn glLoadIdentity();
    fn glOrtho(left: f64, right: f64, bottom: f64, top: f64, near: f64, far: f64);
    fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    fn glClear(mask: u32);
    fn glEnable(cap: u32);
    fn glDisable(cap: u32);
    fn glBlendFunc(src: u32, dst: u32);
    fn glGenTextures(n: i32, textures: *mut u32);
    fn glBindTexture(target: u32, texture: u32);
    fn glTexParameteri(target: u32, name: u32, value: i32);
    fn glTexParameterf(target: u32, name: u32, value: f32);
    fn glPixelStorei(name: u32, value: i32);
    fn glTexImage2D(target: u32, level: i32, internal: i32, w: i32, h: i32, border: i32, format: u32, kind: u32, pixels: *const c_void);
    fn glTexSubImage2D(target: u32, level: i32, x: i32, y: i32, w: i32, h: i32, format: u32, kind: u32, pixels: *const c_void);
    fn glBegin(mode: u32);
    fn glEnd();
    fn glTexCoord2f(s: f32, t: f32);
    fn glVertex2f(x: f32, y: f32);
    fn glColor4f(r: f32, g: f32, b: f32, a: f32);
    fn glRecti(x1: i32, y1: i32, x2: i32, y2: i32);
    fn glPushMatrix();
    fn glPopMatrix();
    fn glTranslatef(x: f32, y: f32, z: f32);
    fn glRotatef(angle: f32, x: f32, y: f32, z: f32);
    fn glDeleteTextures(n: i32, textures: *const u32);
    fn glReadPixels(x: i32, y: i32, w: i32, h: i32, format: u32, kind: u32, pixels: *mut c_void);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_is_tone_mapped_from_the_best_peak_there_is() {
        assert!((pq_signal(203.0) - 0.5806).abs() < 1e-3 && (pq_signal(1000.0) - 0.7518).abs() < 1e-3);
        assert_eq!(pq_signal(10000.0), 1.0);
        assert_eq!(video_peak(Some(1799), Some(4000)), (1799, "this scene"));
        assert_eq!(video_peak(None, Some(4000)), (4000, "the film"));
        assert_eq!(video_peak(None, Some(50)), (1000, "assumed")); // bogus MaxCLL
        assert_eq!(video_peak(None, None), (1000, "assumed"));
    }

    #[test]
    fn devmode_is_the_size_windows_expects() {
        assert_eq!(size_of::<DevMode>(), 220);
        assert_eq!(std::mem::offset_of!(DevMode, frequency), 184);
    }

    #[test]
    fn refresh_rates_fit_the_film() {
        assert_eq!(refresh_rates(41_708)[0], 23, "23.976");
        assert_eq!(refresh_rates(41_667)[0], 24);
        assert_eq!(refresh_rates(40_000)[0], 50);
        assert_eq!(refresh_rates(16_683)[0], 59, "59.94: deinterlaced 1080i");
        let on_a_high_refresh_screen = [59, 60, 120, 144, 85, 165, 180];
        assert_eq!(refresh_rates(41_708).iter().find(|r| on_a_high_refresh_screen.contains(r)), Some(&120));
        assert!(refresh_rates(16_683).contains(&180), "180 Hz shows 59.94 as 3 refreshes a picture (near enough)");
        assert!(refresh_rates(10_000).is_empty());
    }

    #[test]
    fn the_main_screen_lists_its_own_rate() {
        unsafe {
            let mut now: DevMode = std::mem::zeroed();
            now.size = size_of::<DevMode>() as u16;
            assert_ne!(EnumDisplaySettingsW(ptr::null(), ENUM_CURRENT_SETTINGS, &mut now), 0);
            let mut info = MonitorInfoEx { info: MonitorInfo { size: size_of::<MonitorInfoEx>() as u32, ..std::mem::zeroed() }, device: [0; 32] };
            assert_ne!(GetMonitorInfoW(MonitorFromWindow(ptr::null_mut(), 1), (&raw mut info).cast()), 0); // 1: the main screen
            let rates = display_rates(&info.device, &now);
            eprintln!("RATES {}x{}: {rates:?}", now.width, now.height);
            assert!(rates.contains(&now.frequency), "{}", now.frequency);
        }
    }

    #[test]
    fn resizing_keeps_16_9() {
        let border = (16, 39); // frame and title bar
        let mut r = Rect { left: 100, top: 100, right: 100 + 1600 + 16, bottom: 100 + 500 + 39 };
        keep_aspect(&mut r, WMSZ_RIGHT, border);
        assert_eq!((r.right - r.left - 16, r.bottom - r.top - 39), (1600, 900));
        keep_aspect(&mut r, WMSZ_TOPLEFT, border);
        assert_eq!((r.top, r.bottom), (100, 100 + 900 + 39), "the bottom stays put");
        r.bottom = r.top + 720 + 39;
        keep_aspect(&mut r, WMSZ_BOTTOM, border);
        assert_eq!(r.right - r.left - 16, 1280);
    }

    #[test]
    fn shrinking_uses_the_level_that_leaves_one_to_two_texels_a_pixel() {
        assert_eq!(mip_level((1920, 1080), (2560.0, 1440.0)), (0, (1920.0, 1080.0)), "enlarging");
        assert_eq!(mip_level((3840, 2160), (1280.0, 720.0)), (1, (1920.0, 1080.0)));
        assert_eq!(mip_level((3840, 2160), (1920.0, 1080.0)), (1, (1920.0, 1080.0)), "exactly half");
        assert_eq!(mip_level((960, 540), (300.0, 169.0)), (1, (480.0, 270.0)));
        assert_eq!(mip_level((1920, 1080), (0.0, 0.0)).0, 10, "minimized: stops at 1x1");
    }

    #[test]
    fn colour_matrices_give_white_and_pure_red() {
        let apply = |m: [f32; 9], y: f32, cb: f32, cr: f32| {
            let v = [(y - 16.0) / 219.0, (cb - 128.0) / 224.0, (cr - 128.0) / 224.0];
            [0, 1, 2].map(|row| (0..3).map(|col| m[col * 3 + row] * v[col]).sum::<f32>())
        };
        for matrix in [Matrix::Bt601, Matrix::Bt709, Matrix::Bt2020] {
            for c in apply(to_rgb(matrix), 235.0, 128.0, 128.0) {
                assert!((c - 1.0).abs() < 1e-4, "{matrix:?} white: {c}");
            }
        }
        let red = apply(to_rgb(Matrix::Bt709), 63.0, 102.0, 240.0); // BT.709's code values for red
        assert!((red[0] - 1.0).abs() < 0.01 && red[1].abs() < 0.01 && red[2].abs() < 0.01, "{red:?}");
    }

    #[test]
    fn cursor_hides_when_resting_and_only_a_real_move_brings_it_back() {
        let t0 = Instant::now();
        let at = |x, y| Point { x, y };
        let ms = |n| t0 + Duration::from_millis(n);
        let mut c = Cursor { hidden: false, at: at(500, 500), moved: t0 };
        c = c.step(at(500, 500), false, Some(Duration::from_millis(1500)), ms(1000));
        assert!(!c.hidden, "not yet");
        c = c.step(at(503, 502), true, Some(Duration::from_millis(1500)), ms(1400)); // jitter isn't activity
        c = c.step(at(503, 502), false, Some(Duration::from_millis(1500)), ms(1600));
        assert!(c.hidden, "1.5 s after the last real move");
        c = c.step(at(510, 505), true, Some(Duration::from_millis(1500)), ms(1700));
        assert!(c.hidden, "a nudge of a few pixels");
        c = c.step(at(560, 530), true, Some(Duration::from_millis(1500)), ms(1800));
        assert!(!c.hidden, "a real move");
        c = c.step(at(560, 530), false, Some(Duration::from_millis(1500)), ms(3400));
        assert!(c.hidden);
        c = c.step(at(560, 530), false, None, ms(3500));
        assert!(!c.hidden, "a menu came up");
    }
}
