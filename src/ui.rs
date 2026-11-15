//! The player's own graphics (note, status, drive list, panels, spinner), drawn on the
//! CPU into premultiplied BGRA bitmaps for window.rs. Text from GDI; the spinner is stroked
//! from an SVG path.

use std::ffi::c_void;
use std::ptr;

/// A colour with straight alpha, each 0..1.
pub type Rgba = [f32; 4];

pub const TEXT: Rgba = [0.95, 0.95, 0.96, 1.0];
pub const DIM: Rgba = [0.64, 0.65, 0.70, 1.0];
/// What's off in the info panel (frames dropped, A/V out of sync).
const AMBER: Rgba = [1.0, 0.76, 0.28, 1.0];
const CARD: Rgba = [0.06, 0.06, 0.08, 0.80];
const SELECTED: Rgba = [1.0, 1.0, 1.0, 0.14];

/// A premultiplied BGRA bitmap, top row first.
pub struct Canvas {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Canvas {
    pub fn new(w: usize, h: usize) -> Canvas {
        let (w, h) = (w.max(1), h.max(1));
        Canvas { w, h, px: vec![0; w * h * 4] }
    }

    /// Lays `color` over pixel (x, y) at coverage `a` (0..1).
    fn blend(&mut self, x: usize, y: usize, color: Rgba, a: f32) {
        let a = (a * color[3]).clamp(0.0, 1.0);
        if a <= 0.0 || x >= self.w || y >= self.h {
            return;
        }
        let i = (y * self.w + x) * 4;
        let keep = 1.0 - a;
        for (c, v) in [(0, color[2]), (1, color[1]), (2, color[0]), (3, 1.0)] {
            self.px[i + c] = (v * a * 255.0 + self.px[i + c] as f32 * keep + 0.5) as u8;
        }
    }

    /// A rectangle at (x, y, w, h), corners `r` round, with a `border`-wide `edge`.
    fn round_rect(&mut self, (x, y, w, h): (f32, f32, f32, f32), r: f32, fill: Rgba, border: f32, edge: Rgba) {
        let (hx, hy) = (w / 2.0, h / 2.0);
        let (cx, cy, r) = (x + hx, y + hy, r.min(hx).min(hy));
        for py in y.max(0.0) as usize..((y + h).ceil() as usize).min(self.h) {
            for px in x.max(0.0) as usize..((x + w).ceil() as usize).min(self.w) {
                let qx = (px as f32 + 0.5 - cx).abs() - (hx - r);
                let qy = (py as f32 + 0.5 - cy).abs() - (hy - r);
                let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r; // < 0 inside
                let outer = (0.5 - d).clamp(0.0, 1.0);
                let inner = (0.5 - d - border).clamp(0.0, 1.0);
                self.blend(px, py, fill, inner);
                self.blend(px, py, edge, outer - inner);
            }
        }
    }

    /// The card everything sits on: the whole canvas, its corners `r` round.
    fn card(&mut self, s: i32) {
        self.round_rect((0.0, 0.0, self.w as f32, self.h as f32), corner(s), CARD, 0.0, CARD);
    }

    /// Strokes the lines `segs` (pixels) `width` wide, with round ends and joins.
    fn stroke(&mut self, segs: &[Seg], width: f32, color: Rgba) {
        let half = width / 2.0;
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &((ax, ay), (bx, by)) in segs {
            (x0, y0, x1, y1) = (x0.min(ax).min(bx), y0.min(ay).min(by), x1.max(ax).max(bx), y1.max(ay).max(by));
        }
        if segs.is_empty() {
            return;
        }
        let (x0, y0) = ((x0 - half - 1.0).max(0.0) as usize, (y0 - half - 1.0).max(0.0) as usize);
        let (x1, y1) = (((x1 + half + 2.0) as usize).min(self.w), ((y1 + half + 2.0) as usize).min(self.h));
        for py in y0..y1 {
            for px in x0..x1 {
                let p = (px as f32 + 0.5, py as f32 + 0.5);
                let d = segs.iter().map(|&s| distance(p, s)).fold(f32::MAX, f32::min);
                self.blend(px, py, color, half + 0.5 - d);
            }
        }
    }
}

type Seg = ((f32, f32), (f32, f32));

fn distance((px, py): (f32, f32), ((ax, ay), (bx, by)): Seg) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 { (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
    (px - ax - t * dx).hypot(py - ay - t * dy)
}

// ── Icons ────────────────────────────────────────────────────────────────────

/// An icon: its SVG paths on a 24-unit grid.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Icon(&'static [&'static str]);

const LOADER: Icon = Icon(&["M12 3a9 9 0 1 1-9 9"]); // three quarters of a circle, from the top

/// Strokes `icon` into `canvas`, `size` pixels square with its top left at (x, y).
fn icon(canvas: &mut Canvas, icon: Icon, (x, y): (f32, f32), size: f32, color: Rgba) {
    let k = size / 24.0;
    let mut segs = Vec::new();
    for d in icon.0 {
        for line in flatten(d) {
            segs.extend(line.windows(2).map(|w| ((x + w[0].0 * k, y + w[0].1 * k), (x + w[1].0 * k, y + w[1].1 * k))));
            if let [only] = line.as_slice() {
                segs.push(((x + only.0 * k, y + only.1 * k), (x + only.0 * k, y + only.1 * k)));
            }
        }
    }
    canvas.stroke(&segs, 2.0 * k, color);
}

/// An SVG path's subpaths as polylines (M L H V C Q A Z); stops at anything else.
fn flatten(d: &str) -> Vec<Vec<(f32, f32)>> {
    let mut lines: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut t = Tokens(d.as_bytes(), 0);
    let (mut cur, mut start, mut cmd) = ((0.0f32, 0.0f32), (0.0f32, 0.0f32), b'M');
    loop {
        let before = t.1;
        let Some(next) = t.command() else { break };
        cmd = next.unwrap_or(cmd); // a number repeats the last command
        let rel = cmd.is_ascii_lowercase();
        let at = |p: (f32, f32), cur: (f32, f32)| if rel { (cur.0 + p.0, cur.1 + p.1) } else { p };
        let to = |lines: &mut Vec<Vec<(f32, f32)>>, p: (f32, f32)| lines.last_mut().map(|l| l.push(p));
        let Some(()) = (|| {
            match cmd.to_ascii_uppercase() {
                b'M' => {
                    cur = at(t.point()?, cur);
                    start = cur;
                    lines.push(vec![cur]);
                    cmd = if rel { b'l' } else { b'L' }; // further pairs are lines
                }
                b'L' => {
                    cur = at(t.point()?, cur);
                    to(&mut lines, cur);
                }
                b'H' => {
                    let x = t.number()?;
                    cur = (if rel { cur.0 + x } else { x }, cur.1);
                    to(&mut lines, cur);
                }
                b'V' => {
                    let y = t.number()?;
                    cur = (cur.0, if rel { cur.1 + y } else { y });
                    to(&mut lines, cur);
                }
                b'C' => {
                    let (c1, c2, p) = (at(t.point()?, cur), at(t.point()?, cur), at(t.point()?, cur));
                    for i in 1..=12 {
                        let s = i as f32 / 12.0;
                        let u = 1.0 - s;
                        let b = |a: f32, b: f32, c: f32, d: f32| u * u * u * a + 3.0 * u * u * s * b + 3.0 * u * s * s * c + s * s * s * d;
                        to(&mut lines, (b(cur.0, c1.0, c2.0, p.0), b(cur.1, c1.1, c2.1, p.1)));
                    }
                    cur = p;
                }
                b'Q' => {
                    let (c, p) = (at(t.point()?, cur), at(t.point()?, cur));
                    for i in 1..=10 {
                        let s = i as f32 / 10.0;
                        let u = 1.0 - s;
                        to(&mut lines, (u * u * cur.0 + 2.0 * u * s * c.0 + s * s * p.0, u * u * cur.1 + 2.0 * u * s * c.1 + s * s * p.1));
                    }
                    cur = p;
                }
                b'A' => {
                    let (rx, ry, phi, large, sweep) = (t.number()?, t.number()?, t.number()?, t.number()? != 0.0, t.number()? != 0.0);
                    let p = at(t.point()?, cur);
                    for q in arc(cur, (rx, ry), phi, large, sweep, p) {
                        to(&mut lines, q);
                    }
                    cur = p;
                }
                b'Z' => {
                    cur = start;
                    to(&mut lines, cur);
                }
                _ => return None,
            }
            Some(())
        })() else {
            break;
        };
        if lines.is_empty() || t.1 == before {
            break; // drawing before any M, or a number after Z: not a path we know
        }
    }
    lines
}

/// The points along an SVG arc from `from` to `to` (the SVG spec, appendix B.2.4).
fn arc(from: (f32, f32), (rx, ry): (f32, f32), phi: f32, large: bool, sweep: bool, to: (f32, f32)) -> Vec<(f32, f32)> {
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    if from == to || rx == 0.0 || ry == 0.0 {
        return vec![to];
    }
    let (sin, cos) = phi.to_radians().sin_cos();
    let (dx, dy) = ((from.0 - to.0) / 2.0, (from.1 - to.1) / 2.0);
    let (x1, y1) = (cos * dx + sin * dy, -sin * dx + cos * dy);
    let grow = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
    if grow > 1.0 {
        (rx, ry) = (rx * grow.sqrt(), ry * grow.sqrt());
    }
    let num = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1;
    let den = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let k = (num / den).max(0.0).sqrt() * if large == sweep { -1.0 } else { 1.0 };
    let (cx1, cy1) = (k * rx * y1 / ry, -k * ry * x1 / rx);
    let (cx, cy) = (cos * cx1 - sin * cy1 + (from.0 + to.0) / 2.0, sin * cx1 + cos * cy1 + (from.1 + to.1) / 2.0);
    let angle = |(ux, uy): (f32, f32), (vx, vy): (f32, f32)| (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    let u = ((x1 - cx1) / rx, (y1 - cy1) / ry);
    let start = angle((1.0, 0.0), u);
    let mut delta = angle(u, ((-x1 - cx1) / rx, (-y1 - cy1) / ry));
    if !sweep && delta > 0.0 {
        delta -= std::f32::consts::TAU;
    } else if sweep && delta < 0.0 {
        delta += std::f32::consts::TAU;
    }
    let steps = ((delta.abs() / (std::f32::consts::PI / 16.0)).ceil() as usize).max(2);
    (1..=steps)
        .map(|i| {
            let (s, c) = (start + delta * i as f32 / steps as f32).sin_cos();
            (cx + rx * c * cos - ry * s * sin, cy + rx * c * sin + ry * s * cos)
        })
        .collect()
}

/// An SVG path's commands and numbers, in order.
struct Tokens<'a>(&'a [u8], usize);

impl Tokens<'_> {
    fn skip(&mut self) {
        while self.1 < self.0.len() && (self.0[self.1].is_ascii_whitespace() || self.0[self.1] == b',') {
            self.1 += 1;
        }
    }

    /// None at the end; Some(Some(letter)) for a command, Some(None) before a number.
    fn command(&mut self) -> Option<Option<u8>> {
        self.skip();
        let &c = self.0.get(self.1)?;
        if c.is_ascii_alphabetic() {
            self.1 += 1;
            Some(Some(c))
        } else {
            Some(None)
        }
    }

    fn number(&mut self) -> Option<f32> {
        self.skip();
        let start = self.1;
        let mut dot = false;
        while let Some(&c) = self.0.get(self.1) {
            let sign = (c == b'-' || c == b'+') && self.1 == start;
            if !(c.is_ascii_digit() || sign || (c == b'.' && !dot)) {
                break;
            }
            dot |= c == b'.';
            self.1 += 1;
        }
        std::str::from_utf8(&self.0[start..self.1]).ok()?.parse().ok()
    }

    fn point(&mut self) -> Option<(f32, f32)> {
        Some((self.number()?, self.number()?))
    }
}

// ── Text ─────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
pub struct Font {
    pub px: i32,
    pub bold: bool,
    pub mono: bool,
}

/// GDI text drawn white on black, its coverage then laid over a canvas in any colour.
pub struct Text {
    dc: Handle,
    dib: Handle,
    bits: *mut u8,
    size: (i32, i32),
    fonts: Vec<(Font, Handle)>,
}

impl Text {
    pub fn new() -> Text {
        unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, 0x00FF_FFFF);
            Text { dc, dib: ptr::null_mut(), bits: ptr::null_mut(), size: (0, 0), fonts: Vec::new() }
        }
    }

    fn select(&mut self, f: Font) {
        let font = match self.fonts.iter().find(|(k, _)| *k == f) {
            Some(&(_, font)) => font,
            None => {
                let face: Vec<u16> = if f.mono { "Consolas" } else { "Segoe UI" }.encode_utf16().chain([0]).collect();
                let weight = if f.bold { 600 } else { 400 };
                let font = unsafe { CreateFontW(-f.px, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_TT_PRECIS, 0, ANTIALIASED_QUALITY, 0, face.as_ptr()) };
                self.fonts.push((f, font));
                font
            }
        };
        unsafe { SelectObject(self.dc, font) };
    }

    /// Width and height of `s` in `f`, in pixels.
    pub fn measure(&mut self, s: &str, f: Font) -> (i32, i32) {
        self.select(f);
        let wide: Vec<u16> = s.encode_utf16().collect();
        let mut size = [0i32; 2];
        unsafe { GetTextExtentPoint32W(self.dc, wide.as_ptr(), wide.len() as i32, &mut size) };
        if wide.is_empty() {
            unsafe { GetTextExtentPoint32W(self.dc, [b' ' as u16].as_ptr(), 1, &mut size) };
            size[0] = 0;
        }
        (size[0], size[1])
    }

    /// Draws `s` in `f` and `color` with its top left at (x, y).
    fn draw(&mut self, canvas: &mut Canvas, (x, y): (i32, i32), s: &str, f: Font, color: Rgba) {
        let (w, h) = self.measure(s, f);
        let (w, h) = (w + 4, h); // room for overhangs either side
        if w > self.size.0 || h > self.size.1 {
            self.bitmap((w.max(self.size.0).max(512), h.max(self.size.1).max(64)));
        }
        if self.bits.is_null() {
            return;
        }
        let stride = self.size.0 as usize * 4;
        let wide: Vec<u16> = s.encode_utf16().collect();
        unsafe {
            ptr::write_bytes(self.bits, 0, stride * h as usize);
            TextOutW(self.dc, 2, 0, wide.as_ptr(), wide.len() as i32);
            GdiFlush();
            let bits = std::slice::from_raw_parts(self.bits, stride * h as usize);
            for py in 0..h as usize {
                for px in 0..w as usize {
                    let (cx, cy) = (x + px as i32 - 2, y + py as i32);
                    if cx >= 0 && cy >= 0 {
                        canvas.blend(cx as usize, cy as usize, color, bits[py * stride + px * 4 + 1] as f32 / 255.0);
                    }
                }
            }
        }
    }

    fn bitmap(&mut self, (w, h): (i32, i32)) {
        let info = BitmapInfo { size: 40, width: w, height: -h, planes: 1, bit_count: 32, compression: 0, size_image: 0, x_ppm: 0, y_ppm: 0, clr_used: 0, clr_important: 0, colors: [0] };
        let mut bits = ptr::null_mut();
        unsafe {
            let dib = CreateDIBSection(self.dc, &info, 0, &mut bits, ptr::null_mut(), 0);
            if dib.is_null() {
                return;
            }
            SelectObject(self.dc, dib);
            if !self.dib.is_null() {
                DeleteObject(self.dib);
            }
            (self.dib, self.bits, self.size) = (dib, bits.cast(), (w, h));
        }
    }
}

impl Drop for Text {
    fn drop(&mut self) {
        unsafe {
            DeleteDC(self.dc); // first: it holds the font and the bitmap selected
            for (_, font) in &self.fonts {
                DeleteObject(*font);
            }
            if !self.dib.is_null() {
                DeleteObject(self.dib);
            }
        }
    }
}

// ── The panels ───────────────────────────────────────────────────────────────

/// The base text size for a window `height` pixels tall.
pub fn base_size(height: i32) -> i32 {
    (height / 42).clamp(13, 28)
}

fn font(px: i32) -> Font {
    Font { px, bold: false, mono: false }
}

/// The panels' corner radius: slight, as on a TV's own menus.
fn corner(s: i32) -> f32 {
    s as f32 * 0.2
}

/// A short line top left (volume, track, position, "Paused").
pub fn note(text: &mut Text, s: i32, msg: &str) -> Canvas {
    let f = font(s);
    let (tw, th) = text.measure(msg, f);
    let (h, pad) = (s * 2, s * 2 / 3);
    let mut c = Canvas::new((pad + tw + pad) as usize, h as usize);
    c.card(s);
    text.draw(&mut c, (pad, (h - th) / 2), msg, f, TEXT);
    c
}

/// The status card, its lines centred and wrapped to `max_w`.
pub fn status(text: &mut Text, s: i32, msg: &str, max_w: i32) -> Canvas {
    let f = font(s);
    let pad = s;
    let lines = wrap(text, msg, f, (max_w - 2 * pad).max(s * 8));
    let line_h = text.measure("Ag", f).1 * 5 / 4;
    let tw = lines.iter().map(|l| text.measure(l, f).0).max().unwrap_or(0);
    let (w, h) = (pad + tw + pad, line_h * lines.len() as i32 + pad * 3 / 2);
    let mut c = Canvas::new(w as usize, h as usize);
    c.card(s);
    let top = (h - line_h * lines.len() as i32) / 2 + (line_h - text.measure("Ag", f).1) / 2;
    for (n, line) in lines.iter().enumerate() {
        let x = (w - text.measure(line, f).0) / 2;
        text.draw(&mut c, (x, top + n as i32 * line_h), line, f, TEXT);
    }
    c
}

/// `msg`'s lines, each broken between words to fit `max_w`.
fn wrap(text: &mut Text, msg: &str, f: Font, max_w: i32) -> Vec<String> {
    let mut out = Vec::new();
    for para in msg.split('\n') {
        let mut line = String::new();
        for word in para.split(' ') {
            let longer = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
            if !line.is_empty() && text.measure(&longer, f).0 > max_w {
                out.push(std::mem::replace(&mut line, word.to_string()));
            } else {
                line = longer;
            }
        }
        out.push(line);
    }
    out
}

/// The drive list's layout: padding, the title's height and a row's height.
pub fn list_layout(s: i32) -> (i32, i32, i32) {
    (s * 3 / 4, s * 5 / 2, s * 9 / 4)
}

/// The drive list, the selected row on a lighter bar; a row's " - " part dimmer.
pub fn list(text: &mut Text, s: i32, title: &str, rows: &[String], selected: usize) -> Canvas {
    let (pad, title_h, row_h) = list_layout(s);
    let (f, bold) = (font(s), Font { px: s, bold: true, mono: false });
    let inset = s * 3 / 4;
    let row_w = rows.iter().map(|r| text.measure(r, f).0).max().unwrap_or(0);
    let w = (pad + inset + row_w + inset + pad).max(text.measure(title, bold).0 + 2 * (pad + inset));
    let h = pad + title_h + row_h * rows.len() as i32 + pad;
    let mut c = Canvas::new(w as usize, h as usize);
    c.card(s);
    let th = text.measure(title, bold).1;
    text.draw(&mut c, (pad + inset, pad + (title_h - th) / 2), title, bold, TEXT);
    for (i, row) in rows.iter().enumerate() {
        let top = pad + title_h + i as i32 * row_h;
        if i == selected {
            c.round_rect((pad as f32, top as f32, (w - 2 * pad) as f32, row_h as f32), corner(s), SELECTED, 0.0, SELECTED);
        }
        let (name, state) = row.rsplit_once(" - ").map_or((row.as_str(), ""), |(n, st)| (n, st));
        let (x, ty) = (pad + inset, top + (row_h - text.measure(row, f).1) / 2);
        text.draw(&mut c, (x, ty), name, f, TEXT);
        if !state.is_empty() {
            let after = text.measure(&format!("{name} - "), f).0;
            text.draw(&mut c, (x + after, ty), state, f, DIM);
        }
    }
    c
}

/// The info panel, from main's info_text: the time large, the health line (what's off in
/// amber), then "Label  value" rows with the labels dim in their own column.
pub fn info(text: &mut Text, s: i32, msg: &str) -> Canvas {
    let (f, big) = (font(s * 9 / 10), Font { px: s * 3 / 2, bold: true, mono: false });
    let line_h = text.measure("Ag", f).1 * 13 / 10;
    let (pad, gap) = (s * 4 / 5, s);
    let mut head = None;
    let mut health: Vec<(&str, bool)> = Vec::new();
    let mut rows: Vec<(&str, &str)> = Vec::new();
    for line in msg.lines() {
        if let Some(t) = line.strip_prefix("# ") {
            head = Some(t);
        } else if let Some(h) = line.strip_prefix("! ") {
            health = h.split('\t').map(|p| p.strip_prefix('*').map_or((p, false), |p| (p, true))).collect();
        } else {
            rows.push(line.split_once("  ").map_or(("", line.trim()), |(k, v)| (k.trim(), v.trim())));
        }
    }
    let label_w = rows.iter().map(|(k, _)| text.measure(k, f).0).max().unwrap_or(0);
    let value_w = rows.iter().map(|(_, v)| text.measure(v, f).0).max().unwrap_or(0);
    let head_h = head.map_or(0, |t| text.measure(t, big).1 + s / 4);
    let parts_w = |text: &mut Text| health.iter().map(|(p, _)| text.measure(p, f).0).sum::<i32>() + gap * 3 / 2 * (health.len() as i32 - 1).max(0);
    let health_h = if health.is_empty() { 0 } else { line_h + s / 2 };
    let w = pad + (label_w + gap + value_w).max(head.map_or(0, |t| text.measure(t, big).0)).max(parts_w(text)) + pad;
    let h = pad + head_h + health_h + line_h * rows.len() as i32 + pad * 3 / 4;
    let mut c = Canvas::new(w as usize, h as usize);
    c.card(s);
    let mut y = pad;
    if let Some(t) = head {
        text.draw(&mut c, (pad, y), t, big, TEXT);
        y += head_h;
    }
    if !health.is_empty() {
        let mut x = pad;
        for (part, off) in &health {
            text.draw(&mut c, (x, y), part, f, if *off { AMBER } else { TEXT });
            x += text.measure(part, f).0 + gap * 3 / 2;
        }
        y += health_h;
    }
    for (k, v) in rows {
        text.draw(&mut c, (pad, y), k, f, DIM);
        text.draw(&mut c, (pad + label_w + gap, y), v, f, TEXT);
        y += line_h;
    }
    c
}

/// The log's font, and how many of its lines fit `height` pixels.
pub fn log_rows(text: &mut Text, s: i32, height: i32) -> (Font, i32, usize) {
    let f = Font { px: s * 9 / 10, bold: false, mono: true };
    let line_h = text.measure("Ag", f).1 + s / 6;
    (f, line_h, ((height - 2 * LOG_MARGIN) / line_h).max(0) as usize)
}

pub const LOG_MARGIN: i32 = 12;

/// The log's lines, newest at the bottom, at most `w` wide, for a window `h` tall.
pub fn log(text: &mut Text, s: i32, (w, h): (i32, i32), lines: &[String]) -> Canvas {
    let (f, line_h, _) = log_rows(text, s, h);
    let lines: Vec<String> = lines.iter().map(|l| l.replace('\t', "    ")).collect();
    let wide = lines.iter().map(|l| text.measure(l, f).0).max().unwrap_or(0) + 2 * LOG_MARGIN;
    let mut c = Canvas::new(wide.min(w) as usize, h as usize);
    for (i, line) in lines.iter().rev().enumerate() {
        let y = h - LOG_MARGIN - (i as i32 + 1) * line_h;
        if y < 0 {
            break;
        }
        let color = if line.starts_with("-- ") { DIM } else { [0.88, 0.88, 0.90, 1.0] };
        text.draw(&mut c, (LOG_MARGIN, y), line, f, color);
    }
    c
}

/// The keys overlay (K), page `page` (from 0) of as many as `max_h` pixels need: one
/// column, what each row does on the left and its key caps on the right, rows that do
/// nothing right now (menu or not) dimmed. Also returns the number of pages.
pub fn keys(text: &mut Text, s: i32, help: &crate::keys::Help, page: usize, max_h: i32) -> (Canvas, usize) {
    let (f, bold, head) = (font(s), Font { px: s * 6 / 5, bold: true, mono: false }, Font { px: s * 9 / 10, bold: true, mono: false });
    let (cap_f, small) = (font(s * 17 / 20), font(s * 17 / 20));
    let (pad, gap) = (s * 3 / 2, s * 4);
    let (cap_h, cap_pad, cap_gap, dot) = (s * 3 / 2, s * 9 / 20, s / 4, s * 3 / 5);
    let row_h = cap_h + s * 3 / 5;
    let cap_w = |text: &mut Text, (k, color): &(String, Option<Rgba>)| (text.measure(k, cap_f).0 + 2 * cap_pad + color.map_or(0, |_| dot + s / 4)).max(cap_h);
    let caps_w = |text: &mut Text, keys: &[(String, Option<Rgba>)]| keys.iter().map(|k| cap_w(text, k) + cap_gap).sum::<i32>() - cap_gap;
    let rows = help.groups.iter().flat_map(|(_, rows)| rows);
    let body_w = rows.map(|r| text.measure(&r.what, f).0 + gap + caps_w(text, &r.keys)).max().unwrap_or(0).max(s * 26);
    let title_h = text.measure("Keys", bold).1 + s;
    let head_h = text.measure("Ag", head).1 + s * 2 / 3;
    let group_gap = s * 2 / 3;
    let fixed = pad + title_h + pad * 2 / 3;
    let counts: Vec<usize> = help.groups.iter().map(|(_, rows)| rows.len()).collect();
    let pages = paginate(&counts, head_h, group_gap, row_h, max_h - fixed);
    let page = page.min(pages.len() - 1);
    let body_h = |p: &[(usize, usize, usize)]| p.iter().enumerate().map(|(i, &(_, from, to))| head_h + (to - from) as i32 * row_h + if i > 0 { group_gap } else { 0 }).sum::<i32>();
    let tallest = pages.iter().map(|p| body_h(p)).max().unwrap_or(0);
    let (w, h) = (2 * pad + body_w, fixed + tallest);
    let mut c = Canvas::new(w as usize, h as usize);
    let fill = [CARD[0], CARD[1], CARD[2], 0.96]; // over everything else: little shows through
    c.round_rect((0.0, 0.0, w as f32, h as f32), corner(s), fill, 0.0, fill);
    text.draw(&mut c, (pad, pad), "Keys", bold, TEXT);
    if pages.len() > 1 {
        let of = format!("{} / {}", page + 1, pages.len());
        let ((ow, oh), title_th) = (text.measure(&of, small), text.measure("Keys", bold).1);
        text.draw(&mut c, (w - pad - ow, pad + (title_th - oh) / 2), &of, small, DIM);
    }
    let mut y = pad + title_h;
    for (i, &(g, from, to)) in pages[page].iter().enumerate() {
        if i > 0 {
            y += group_gap;
        }
        text.draw(&mut c, (pad, y), help.groups[g].0, head, DIM);
        y += head_h;
        for r in &help.groups[g].1[from..to] {
            let (ink, edge, face) = if r.now { (TEXT, 0.28, 0.09) } else { (DIM, 0.12, 0.04) };
            let th = text.measure(&r.what, f).1;
            text.draw(&mut c, (pad, y + (cap_h - th) / 2), &r.what, f, ink);
            let mut kx = w - pad - caps_w(text, &r.keys);
            for key in &r.keys {
                let kw = cap_w(text, key);
                c.round_rect((kx as f32, y as f32, kw as f32, cap_h as f32), s as f32 * 0.25, [1.0, 1.0, 1.0, face], 1.0, [1.0, 1.0, 1.0, edge]);
                let (tw, th) = text.measure(&key.0, cap_f);
                let mut tx = kx + (kw - tw) / 2;
                if let Some(color) = key.1 {
                    let color = if r.now { color } else { [color[0], color[1], color[2], 0.45] };
                    tx = kx + cap_pad + dot + s / 4;
                    let d = dot as f32;
                    c.round_rect(((kx + cap_pad) as f32, (y + (cap_h - dot) / 2) as f32, d, d), d / 2.0, color, 0.0, color);
                }
                text.draw(&mut c, (tx, y + (cap_h - th) / 2), &key.0, cap_f, ink);
                kx += kw + cap_gap;
            }
            y += row_h;
        }
    }
    (c, pages.len())
}

/// Splits groups of `counts` rows into pages `body_h` tall: (group, first row, end) on each.
/// A group starts a new page unless it all fits; one too long for any page goes on over
/// the next, under its heading again. Every page holds at least one row.
fn paginate(counts: &[usize], head_h: i32, group_gap: i32, row_h: i32, body_h: i32) -> Vec<Vec<(usize, usize, usize)>> {
    let mut pages = vec![Vec::new()];
    let mut used = 0;
    for (g, &n) in counts.iter().enumerate() {
        let mut from = 0;
        while from < n {
            let page = pages.last_mut().unwrap();
            let top = if page.is_empty() { head_h } else { group_gap + head_h };
            let fit = ((body_h - used - top) / row_h).max(0) as usize;
            let whole_fits_alone = head_h + (n - from) as i32 * row_h <= body_h;
            if !page.is_empty() && (fit == 0 || (from == 0 && fit < n && whole_fits_alone)) {
                pages.push(Vec::new());
                used = 0;
                continue;
            }
            let take = fit.max(1).min(n - from);
            page.push((g, from, from + take));
            used += top + take as i32 * row_h;
            from += take;
            if from < n {
                pages.push(Vec::new());
                used = 0;
            }
        }
    }
    pages
}

/// The spinner: an arc, `size` pixels square, drawn turning by window.rs.
pub fn spinner(size: i32) -> Canvas {
    let mut c = Canvas::new(size as usize, size as usize);
    icon(&mut c, LOADER, (0.0, 0.0), size as f32, [1.0, 1.0, 1.0, 0.9]);
    c
}

// ── GDI ──────────────────────────────────────────────────────────────────────

type Handle = *mut c_void;

const TRANSPARENT: i32 = 1;
const DEFAULT_CHARSET: u32 = 1;
const OUT_TT_PRECIS: u32 = 4;
const ANTIALIASED_QUALITY: u32 = 4;

#[repr(C)]
struct BitmapInfo {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_ppm: i32,
    y_ppm: i32,
    clr_used: u32,
    clr_important: u32,
    colors: [u32; 1],
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: Handle) -> Handle;
    fn DeleteDC(hdc: Handle) -> i32;
    fn CreateDIBSection(hdc: Handle, info: *const BitmapInfo, usage: u32, bits: *mut *mut c_void, section: Handle, offset: u32) -> Handle;
    fn CreateFontW(
        height: i32, width: i32, escapement: i32, orientation: i32, weight: i32, italic: u32, underline: u32, strike_out: u32, charset: u32, out_precision: u32, clip_precision: u32, quality: u32,
        pitch_and_family: u32, face: *const u16,
    ) -> Handle;
    fn SelectObject(hdc: Handle, object: Handle) -> Handle;
    fn DeleteObject(object: Handle) -> i32;
    fn SetBkMode(hdc: Handle, mode: i32) -> i32;
    fn SetTextColor(hdc: Handle, color: u32) -> u32;
    fn TextOutW(hdc: Handle, x: i32, y: i32, text: *const u16, len: i32) -> i32;
    fn GetTextExtentPoint32W(hdc: Handle, text: *const u16, len: i32, size: *mut [i32; 2]) -> i32;
    fn GdiFlush() -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_keep_groups_together() {
        // Heading 10, gap 5, rows 10.
        assert_eq!(paginate(&[3, 2], 10, 5, 10, 100), [vec![(0, 0, 3), (1, 0, 2)]], "all on one");
        assert_eq!(paginate(&[3, 4], 10, 5, 10, 60), [vec![(0, 0, 3)], vec![(1, 0, 4)]], "the second group whole on the next");
        assert_eq!(paginate(&[7, 2], 10, 5, 10, 50), [vec![(0, 0, 4)], vec![(0, 4, 7)], vec![(1, 0, 2)]], "too long: goes on under its heading again");
        assert_eq!(paginate(&[2], 10, 5, 10, 5), [vec![(0, 0, 1)], vec![(0, 1, 2)]], "a row a page at least");
    }

    #[test]
    fn every_icon_parses_whole() {
        for i in [LOADER] {
            for d in i.0 {
                let lines = flatten(d);
                assert!(!lines.is_empty(), "{d}");
                // Every point stays on the 24-unit grid (a misread number would fly off).
                assert!(lines.iter().flatten().all(|&(x, y)| (-0.5..=24.5).contains(&x) && (-0.5..=24.5).contains(&y)), "{d}");
            }
        }
    }

    #[test]
    fn paths_read_relative_moves_lines_and_arcs() {
        assert_eq!(flatten("m2 2 20 20"), vec![vec![(2.0, 2.0), (22.0, 22.0)]]);
        assert_eq!(flatten("M17 11h-.5"), vec![vec![(17.0, 11.0), (16.5, 11.0)]]);
        // A full circle from two half arcs ends where it started, 10 from the centre all round.
        let ring = &flatten("M2 12a10 10 0 1 0 20 0a10 10 0 1 0-20 0")[0];
        assert!(ring.iter().all(|&(x, y)| ((x - 12.0).hypot(y - 12.0) - 10.0).abs() < 0.01));
        let last = ring.last().unwrap();
        assert!((last.0 - 2.0).abs() < 0.01 && (last.1 - 12.0).abs() < 0.01);
    }

    #[test]
    fn strokes_and_cards_are_anti_aliased() {
        let mut c = Canvas::new(24, 24);
        icon(&mut c, Icon(&["M10 3v18"]), (0.0, 0.0), 24.0, TEXT);
        let alpha = |c: &Canvas, x: usize, y: usize| c.px[(y * c.w + x) * 4 + 3];
        assert_eq!(alpha(&c, 10, 12), 255, "on the bar");
        assert_eq!(alpha(&c, 12, 12), 0, "beside it");
        let mut card = Canvas::new(40, 20);
        card.card(50); // a corner of 10
        assert_eq!(alpha(&card, 0, 0), 0, "the corner is cut");
        assert!(alpha(&card, 20, 10) > 150, "inside is shaded");
        assert!(card.px.iter().skip(3).step_by(4).any(|&a| a > 0 && a < 150), "edges are partial");
    }

    #[test]
    fn text_draws_and_wraps() {
        let mut t = Text::new();
        let f = font(20);
        let (w, h) = t.measure("Insert a Blu-ray.", f);
        assert!(w > 100 && h >= 20, "{w}x{h}");
        let mut c = Canvas::new(w as usize + 8, h as usize);
        t.draw(&mut c, (2, 0), "Insert a Blu-ray.", f, TEXT);
        assert!(c.px.iter().skip(3).step_by(4).any(|&a| a > 200), "glyphs drawn");
        assert!(c.px.iter().skip(3).step_by(4).any(|&a| a > 0 && a < 200), "and smoothed");
        let lines = wrap(&mut t, "The disc stopped playing: it couldn't be read.", f, 200);
        assert!(lines.len() >= 2 && lines.iter().all(|l| t.measure(l, f).0 <= 200 || !l.contains(' ')));
    }
}
