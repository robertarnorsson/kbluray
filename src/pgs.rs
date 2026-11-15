//! PG (bitmap) subtitles: a display set's segments (PCS, WDS, PDS, ODS, END) build a
//! composition, shown when the video reaches its PCS's PTS.

use crate::bluray::BdPaletteEntry;
use std::collections::HashMap;
use std::sync::Arc;

const PDS: u8 = 0x14; // palette definition
const ODS: u8 = 0x15; // object definition: a run-length coded bitmap, maybe in parts
const PCS: u8 = 0x16; // presentation composition: what shows, where, from which palette
const END: u8 = 0x80; // end of display set
// WDS (0x17), the windows objects may be drawn in, only bounds them: not needed to draw.

const EPOCH_START: u8 = 0x80; // PCS composition state: the decoder starts afresh
const ACQUISITION_POINT: u8 = 0x40; // ...or everything shown is sent again
const CROPPED: u8 = 0x80; // PCS object flags
const FORCED: u8 = 0x40; // shown even with subtitles off (signs, foreign dialogue)
/// PG is at most 1920x1080: bigger sizes are corrupt data, not something to allocate.
const MAX_SIZE: (usize, usize) = (3840, 2160);

pub type Palette = [BdPaletteEntry; 256];
/// A part of an object: x, y, width, height.
type Crop = (usize, usize, usize, usize);

/// A decoded bitmap: palette indexes, `width` x `height`.
pub struct Object {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

/// An object as a composition places it.
#[derive(Clone)]
pub struct Placed {
    pub object: Arc<Object>,
    pub x: usize,
    pub y: usize,
    pub crop: Crop, // the part shown
    pub forced: bool,
}

/// What the subtitle plane shows from `pts_us` on: no objects clears it.
#[derive(Clone)]
pub struct Composition {
    pub pts_us: i64,
    pub width: usize, // the video's size
    pub height: usize,
    pub palette: Arc<Palette>,
    pub objects: Vec<Placed>,
}

impl Composition {
    /// Draws it as premultiplied BGRA into `out`, only forced objects unless `all`.
    /// False when nothing shows.
    pub fn draw(&self, out: &mut Vec<u8>, all: bool, color: impl Fn(&BdPaletteEntry) -> [u8; 4]) -> bool {
        out.clear();
        out.resize(self.width * self.height * 4, 0);
        let colors: Vec<[u8; 4]> = self.palette.iter().map(color).collect();
        let mut any = false;
        for p in self.objects.iter().filter(|p| all || p.forced) {
            let (cx, cy, cw, ch) = p.crop;
            let o = &p.object;
            let w = cw.min(o.width.saturating_sub(cx)).min(self.width.saturating_sub(p.x));
            if w == 0 {
                continue; // cropped to nothing, or off the plane
            }
            for row in 0..ch.min(o.height.saturating_sub(cy)).min(self.height.saturating_sub(p.y)) {
                let src = &o.pixels[(cy + row) * o.width..][..o.width];
                let dst = &mut out[((p.y + row) * self.width + p.x) * 4..][..w * 4];
                for (d, &i) in dst.as_chunks_mut::<4>().0.iter_mut().zip(&src[cx..cx + w]) {
                    d.copy_from_slice(&colors[i as usize]);
                }
            }
            any = true;
        }
        any
    }
}

/// An object whose parts are still coming (ODS segments carry 64 KB at most).
struct Partial {
    width: usize,
    height: usize,
    rle: Vec<u8>,
}

/// The PCS of the display set being read.
struct Pending {
    pts_us: i64,
    width: usize,
    height: usize,
    palette: u8,
    objects: Vec<(u16, usize, usize, Option<Crop>, bool)>, // id, x, y, crop, forced
}

#[derive(Default)]
pub struct Decoder {
    palettes: HashMap<u8, Arc<Palette>>,
    objects: HashMap<u16, Arc<Object>>,
    partial: HashMap<u16, Partial>,
    pending: Option<Pending>,
    /// An epoch start or acquisition point came since the last jump: sets before one
    /// only update a composition this decoder hasn't got.
    synced: bool,
}

impl Decoder {
    /// Forgets everything, for a jump: the next epoch start brings all that's needed.
    pub fn reset(&mut self) {
        *self = Decoder::default();
    }

    /// Takes one PES (one or more segments); returns the composition a display set ends with.
    pub fn push(&mut self, pts_us: i64, mut data: &[u8]) -> Option<Composition> {
        let mut done = None;
        while data.len() >= 3 {
            let len = u16::from_be_bytes([data[1], data[2]]) as usize;
            let Some(seg) = data.get(3..3 + len) else { break }; // cut off: ignored
            match data[0] {
                PCS => self.pcs(pts_us, seg),
                PDS => self.pds(seg),
                ODS => self.ods(seg),
                END => done = self.end(),
                _ => {}
            }
            data = &data[3 + len..];
        }
        done
    }

    fn pcs(&mut self, pts_us: i64, s: &[u8]) {
        if s.len() < 11 {
            return;
        }
        let be = |i: usize| u16::from_be_bytes([s[i], s[i + 1]]) as usize;
        if !fits(be(0), be(2)) {
            self.pending = None;
            return;
        }
        self.synced |= s[7] & (EPOCH_START | ACQUISITION_POINT) != 0;
        if !self.synced {
            self.pending = None;
            return;
        }
        if s[7] & EPOCH_START != 0 {
            self.palettes.clear();
            self.objects.clear();
            self.partial.clear();
        }
        let mut objects = Vec::new();
        let mut i = 11;
        for _ in 0..s[10] {
            let Some(o) = s.get(i..i + 8) else { break };
            let flags = o[3];
            let crop = if flags & CROPPED != 0 {
                let Some(c) = s.get(i + 8..i + 16) else { break };
                let be = |j: usize| u16::from_be_bytes([c[j], c[j + 1]]) as usize;
                i += 8;
                Some((be(0), be(2), be(4), be(6)))
            } else {
                None
            };
            let (x, y) = (u16::from_be_bytes([o[4], o[5]]) as usize, u16::from_be_bytes([o[6], o[7]]) as usize);
            objects.push((u16::from_be_bytes([o[0], o[1]]), x, y, crop, flags & FORCED != 0));
            i += 8;
        }
        self.pending = Some(Pending { pts_us, width: be(0), height: be(2), palette: s[9], objects });
    }

    fn pds(&mut self, s: &[u8]) {
        let Some(&id) = s.first() else { return };
        // Within an epoch a palette is updated: entries not listed keep their values.
        let mut palette = self.palettes.get(&id).map_or([BdPaletteEntry::default(); 256], |p| **p);
        for e in s.get(2..).unwrap_or_default().as_chunks::<5>().0 {
            palette[e[0] as usize] = BdPaletteEntry { y: e[1], cr: e[2], cb: e[3], t: e[4] };
        }
        self.palettes.insert(id, Arc::new(palette));
    }

    fn ods(&mut self, s: &[u8]) {
        if s.len() < 4 {
            return;
        }
        let id = u16::from_be_bytes([s[0], s[1]]);
        let (first, last) = (s[3] & 0x80 != 0, s[3] & 0x40 != 0);
        if first {
            let Some(size) = s.get(7..11) else { return };
            let (width, height) = (u16::from_be_bytes([size[0], size[1]]) as usize, u16::from_be_bytes([size[2], size[3]]) as usize);
            if !fits(width, height) {
                self.partial.remove(&id);
                return;
            }
            self.partial.insert(id, Partial { width, height, rle: s[11..].to_vec() });
        } else if let Some(p) = self.partial.get_mut(&id) {
            // A run codes at least one pixel in at most 4 bytes, plus 2 per line: more is corrupt.
            if p.rle.len() + s.len() > (p.width + 2) * p.height * 4 {
                self.partial.remove(&id);
                return;
            }
            p.rle.extend_from_slice(&s[4..]);
        }
        if last && let Some(p) = self.partial.remove(&id) {
            let pixels = decode_rle(&p.rle, p.width, p.height);
            self.objects.insert(id, Arc::new(Object { width: p.width, height: p.height, pixels }));
        }
    }

    fn end(&mut self) -> Option<Composition> {
        let p = self.pending.take()?;
        let palette = self.palettes.get(&p.palette).cloned().unwrap_or_else(|| Arc::new([BdPaletteEntry::default(); 256]));
        let objects = p
            .objects
            .into_iter()
            .filter_map(|(id, x, y, crop, forced)| {
                let object = self.objects.get(&id)?.clone();
                let crop = crop.unwrap_or((0, 0, object.width, object.height));
                Some(Placed { object, x, y, crop, forced })
            })
            .collect();
        Some(Composition { pts_us: p.pts_us, width: p.width, height: p.height, palette, objects })
    }
}

fn fits(width: usize, height: usize) -> bool {
    width <= MAX_SIZE.0 && height <= MAX_SIZE.1
}

/// PG's run-length code: a non-zero byte is one pixel of that colour; 0 then a flag
/// byte gives a run (00LLLLLL: L of colour 0, 01LLLLLL LLLLLLLL: a 14-bit L of colour
/// 0, 10LLLLLL C and 11LLLLLL LLLLLLLL C: of colour C), or 0 0 ends the line.
fn decode_rle(rle: &[u8], width: usize, height: usize) -> Vec<u8> {
    let mut out = vec![0u8; width * height];
    let (mut x, mut y, mut i) = (0, 0, 0);
    let mut put = |x: &mut usize, y: usize, len: usize, color: u8| {
        if y < height {
            let end = (*x + len).min(width);
            if *x < end {
                out[y * width + *x..y * width + end].fill(color);
            }
        }
        *x += len;
    };
    while i < rle.len() && y < height {
        let b = rle[i];
        i += 1;
        if b != 0 {
            put(&mut x, y, 1, b);
            continue;
        }
        let Some(&flag) = rle.get(i) else { break };
        i += 1;
        if flag == 0 {
            (x, y) = (0, y + 1);
            continue;
        }
        let mut len = (flag & 0x3F) as usize;
        if flag & 0x40 != 0 {
            let Some(&low) = rle.get(i) else { break };
            len = len << 8 | low as usize;
            i += 1;
        }
        let color = if flag & 0x80 != 0 {
            let Some(&c) = rle.get(i) else { break };
            i += 1;
            c
        } else {
            0
        };
        put(&mut x, y, len, color);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut s = vec![kind, (body.len() >> 8) as u8, body.len() as u8];
        s.extend_from_slice(body);
        s
    }

    #[test]
    fn run_lengths() {
        // Line 0: 1 pixel of 5, 3 of 0, 2 of 7. Line 1: 300 of 9 (cut to the width).
        let rle = [5, 0, 3, 0, 0x82, 7, 0, 0, 0, 0xC1, 0x2C, 9, 0, 0];
        let px = decode_rle(&rle, 6, 2);
        assert_eq!(&px[..6], &[5, 0, 0, 0, 7, 7]);
        assert_eq!(&px[6..], &[9; 6]);
    }

    #[test]
    fn a_display_set_becomes_a_composition() {
        let mut d = Decoder::default();
        // PCS: 1920x1080, epoch start, palette 0, one object (id 1, forced) at 100,900.
        let pcs = [0x07, 0x80, 0x04, 0x38, 0x10, 0, 1, EPOCH_START, 0, 0, 1, 0, 1, 0, FORCED, 0, 100, 0x03, 0x84];
        let pds = [0, 0, 1, 235, 128, 128, 255]; // entry 1: opaque white
        let mut ods = vec![0, 1, 0, 0xC0, 0, 0, 8, 0, 2, 0, 1]; // id 1, first and last, 2x1
        ods.extend_from_slice(&[1, 1, 0, 0]);
        let mut pes = segment(PCS, &pcs);
        pes.extend(segment(PDS, &pds));
        assert!(d.push(1_000_000, &pes).is_none(), "not until END");
        assert!(d.push(1_000_000, &segment(ODS, &ods)).is_none());
        let c = d.push(1_000_000, &segment(END, &[])).expect("composition");
        assert_eq!((c.pts_us, c.width, c.height, c.objects.len()), (1_000_000, 1920, 1080, 1));
        assert_eq!((c.objects[0].x, c.objects[0].y, c.objects[0].crop), (100, 900, (0, 0, 2, 1)));
        let white = |p: &BdPaletteEntry| [p.y, p.y, p.y, p.t];
        let mut plane = Vec::new();
        assert!(c.draw(&mut plane, false, white), "forced: shown with subtitles off");
        let at = (900 * 1920 + 100) * 4;
        assert_eq!(&plane[at..at + 8], &[235, 235, 235, 255, 235, 235, 235, 255]);
        assert_eq!(plane[at + 8..at + 12], [0; 4]);

        // A later set listing no objects clears the plane; the decoder keeps the epoch.
        let clear = [0x07, 0x80, 0x04, 0x38, 0x10, 0, 2, 0, 0, 0, 0];
        let mut pes = segment(PCS, &clear);
        pes.extend(segment(END, &[]));
        let c = d.push(3_000_000, &pes).expect("composition");
        assert!(c.objects.is_empty() && !c.draw(&mut plane, true, white));

        // After a jump, sets that only update the epoch are skipped until one starts it.
        d.reset();
        assert!(d.push(5_000_000, &pes).is_none(), "normal state: nothing to build on");

        // Corrupt sizes are dropped, not allocated: a 65535x65535 plane.
        let mut huge = pcs;
        huge[..4].copy_from_slice(&[0xFF; 4]);
        let mut pes = segment(PCS, &huge);
        pes.extend(segment(END, &[]));
        assert!(d.push(6_000_000, &pes).is_none(), "too big for a subtitle plane");

        // An object whose last part never comes stops growing: a 2x1 bitmap needs 24 bytes at most.
        d.push(7_000_000, &segment(ODS, &[0, 9, 0, 0x80, 0, 0, 8, 0, 2, 0, 1]));
        d.push(7_000_000, &segment(ODS, &[0, 9, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]));
        assert!(!d.partial.contains_key(&9), "corrupt: dropped");
    }
}
