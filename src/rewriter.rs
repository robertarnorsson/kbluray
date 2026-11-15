//! Shifts PCR/PTS/DTS in libbluray's 192-byte BDAV packets so the decoder sees one
//! continuous clock: libbluray passes each clip's timestamps through, so they jump
//! wherever clips meet (a looping menu jumps back every loop).
//!
//! A play item running into the next joins as the playlist says (`item_follows`).
//! Elsewhere, an arrival-timestamp (ATS) jump marks a new clip: its packets are held
//! until its first PCR, and the offset changes if that PCR doesn't follow on.

use std::collections::VecDeque;

const PACKET: usize = 192;
const SYNC: u8 = 0x47;
const TS_MASK: u64 = 0x1_FFFF_FFFF; // PCR base, PTS and DTS: 33 bits at 90 kHz
const ATS_MASK: u64 = 0x3FFF_FFFF; // arrival timestamps: 30 bits at 27 MHz
const MAX_ATS_STEP: u64 = 27_000_000; // 1s; within a clip packets arrive <=100ms apart
const MAX_PCR_STEP: u64 = 90_000; // 1s; PCRs come <=100ms apart
const PCR_GAP: u64 = 3_600; // 40ms from the last PCR sent to a new clip's first
const MAX_HELD: usize = 16384 * PACKET; // ~3MB; PCRs come <=100ms apart, and UHD peaks at ~16MB/s
const VIDEO_PID: u16 = 0x1011;
const SEGMENT_ICS: u8 = 0x18; // interactive composition: a menu display set's first segment
const SPANS: usize = 8;
const SPAN_MARGIN: u64 = 90_000; // 1s around a span's video, for what's timed beside it

#[derive(Default)]
pub struct TimestampRewriter {
    offset: u64, // 90 kHz ticks, added mod 2^33
    last_pcr_out: Option<u64>,
    last_ats: Option<u64>,
    holding: bool,
    held: Vec<u8>,
    carry: Vec<u8>,                // start of a packet split across reads
    ics_pts: Option<u64>,          // newest menu composition sent, until taken
    awaiting_start: bool,          // a playlist started, its first video PTS not yet through
    start_pts: Option<u64>,        // that first video PTS, until taken
    video_pts: Option<(u64, u64)>, // the newest video PTS: from the disc, and sent
    next_item: Option<(u64, u64)>, // the coming join's out-time and in-time (see item_follows)
    cc: Vec<Counter>,              // per PID, from its first packet (see run_on)
    spans: VecDeque<Span>,         // the offsets lately in use, newest last
}

/// An offset, and the disc's video PTS it was used for.
struct Span {
    offset: u64,
    first: u64,
    last: u64,
}

/// A PID's continuity counter: the last sent, and what's added to the disc's.
#[derive(Clone, Copy, Default)]
struct Counter {
    last: Option<u8>,
    shift: u8,
    rejoin: bool, // a seamless join: run on from `last` next
}

/// When menu graphics libbluray just drew belong on screen.
#[derive(Debug, PartialEq)]
pub enum MenuTime {
    /// At this presentation time, in µs of the rewritten clock.
    At(i64),
    /// Now: libbluray times its page effects, animations and timeouts on the wall clock.
    Now,
    /// Once the new playlist's first frame has come through: ask again after the next read.
    NotYet,
}

impl TimestampRewriter {
    /// A playlist starts with the next packets. Its menu, when preloaded from a sub-path
    /// (most discs), is drawn right away and belongs with its first frame.
    pub fn playlist_started(&mut self) {
        self.awaiting_start = true;
        self.start_pts = None;
    }

    /// The next join is a play item running from `in_time` on from one played to
    /// `out_time` (90 kHz). More exact than the PCRs, which lead the pictures unevenly.
    pub fn item_follows(&mut self, out_time: u64, in_time: u64) {
        self.next_item = Some((out_time, in_time));
    }

    /// A seek or a new playlist: the next join is guessed from the PCRs again.
    pub fn jumped(&mut self) {
        self.next_item = None;
    }

    /// For menu graphics libbluray just drew: a menu composition that came through in
    /// the stream since the last call, else a playlist start not yet claimed, else now.
    pub fn take_menu_time(&mut self) -> MenuTime {
        let us = |t: u64| MenuTime::At((t * 100 / 9) as i64);
        if let Some(t) = self.ics_pts.take() {
            return us(t);
        }
        if self.awaiting_start {
            return MenuTime::NotYet;
        }
        self.start_pts.take().map_or(MenuTime::Now, us)
    }

    /// A timestamp from the disc as the rewriter sent it out, in µs: shifted as the video
    /// around it was, so a subtitle at a clip join keeps its own clip's offset.
    pub fn stream_us(&self, pts: i64) -> i64 {
        let pts = pts as u64 & TS_MASK;
        let around = |s: &&Span| s.first.saturating_sub(SPAN_MARGIN) <= pts && pts <= s.last + SPAN_MARGIN;
        let offset = self.spans.iter().rev().find(around).map_or(self.offset, |s| s.offset);
        ((pts.wrapping_add(offset) & TS_MASK) * 100 / 9) as i64
    }

    fn note_video_pts(&mut self, disc_pts: u64) {
        match self.spans.back_mut() {
            Some(span) if span.offset == self.offset => {
                span.first = span.first.min(disc_pts);
                span.last = span.last.max(disc_pts);
            }
            _ => {
                if self.spans.len() == SPANS {
                    self.spans.pop_front();
                }
                self.spans.push_back(Span { offset: self.offset, first: disc_pts, last: disc_pts });
            }
        }
    }

    /// The newest video PTS through: as on the disc (90 kHz), and as sent (µs).
    pub fn video_pts(&self) -> Option<(u64, i64)> {
        self.video_pts.map(|(disc, out)| (disc, (out * 100 / 9) as i64))
    }

    /// Rewrites `data` in place and passes it to `emit`, in order (held packets later).
    pub fn process(&mut self, data: &mut [u8], emit: &mut impl FnMut(&[u8])) {
        let mut pos = 0;
        // libbluray's reads needn't end on packet boundaries; finish the split one first.
        if !self.carry.is_empty() {
            pos = (PACKET - self.carry.len()).min(data.len());
            self.carry.extend_from_slice(&data[..pos]);
            if self.carry.len() < PACKET {
                return;
            }
            let mut packet = std::mem::take(&mut self.carry);
            if self.accept(&mut packet, emit) {
                emit(&packet);
            }
            packet.clear();
            self.carry = packet; // keep the allocation
        }
        let mut run_start = pos;
        while pos + PACKET <= data.len() {
            if !self.accept(&mut data[pos..pos + PACKET], emit) {
                if pos > run_start {
                    emit(&data[run_start..pos]);
                }
                run_start = pos + PACKET;
            }
            pos += PACKET;
        }
        if pos > run_start {
            emit(&data[run_start..pos]);
        }
        self.carry.extend_from_slice(&data[pos..]);
    }

    /// Rewrites one packet in place, or returns false if it was held back (copied) instead.
    fn accept(&mut self, pkt: &mut [u8], emit: &mut impl FnMut(&[u8])) -> bool {
        let valid = pkt[4] == SYNC;
        if valid {
            let ats = ats(pkt);
            if self.last_ats.is_some_and(|last| (ats.wrapping_sub(last) & ATS_MASK) > MAX_ATS_STEP) {
                self.holding = true;
            }
            self.last_ats = Some(ats);
        }
        let pcr_at = if valid { pcr_at(pkt) } else { None };
        if self.holding {
            if pcr_at.is_none() && self.held.len() < MAX_HELD {
                self.held.extend_from_slice(pkt);
                return false;
            }
            self.holding = false;
            if let Some(i) = pcr_at {
                match self.next_item.take() {
                    Some(join) => self.join(join),
                    None => self.resync_to(read_pcr(pkt, i)),
                }
            }
            let mut held = std::mem::take(&mut self.held);
            for p in held.as_chunks_mut::<PACKET>().0 {
                self.rewrite(p);
            }
            if !held.is_empty() {
                emit(&held);
            }
            held.clear();
            self.held = held; // keep the allocation
        } else if let Some(i) = pcr_at {
            self.resync_to(read_pcr(pkt, i));
        }
        self.rewrite(pkt);
        true
    }

    /// Changes the offset only if `pcr` wouldn't follow on from the last PCR sent.
    fn resync_to(&mut self, pcr: u64) {
        let Some(last) = self.last_pcr_out else { return };
        if (pcr.wrapping_add(self.offset).wrapping_sub(last) & TS_MASK) <= MAX_PCR_STEP {
            return;
        }
        if let Some(join) = self.next_item.take() {
            return self.join(join);
        }
        self.offset = last.wrapping_add(PCR_GAP).wrapping_sub(pcr) & TS_MASK;
    }

    /// The offset that shows the new item's in-time where the old one's out-time was.
    fn join(&mut self, (out_time, in_time): (u64, u64)) {
        self.offset = self.offset.wrapping_add(out_time).wrapping_sub(in_time) & TS_MASK;
        for c in &mut self.cc {
            c.rejoin = true;
        }
    }

    /// Keeps each PID's continuity counter running across a seamless join: FFmpeg drops
    /// the frame under way at a jump, and there that frame is whole.
    fn run_on(&mut self, pkt: &mut [u8]) {
        if self.cc.is_empty() {
            self.cc = vec![Counter::default(); 8192];
        }
        let pid = ((pkt[5] as usize & 0x1F) << 8) | pkt[6] as usize;
        let (cc, payload) = (pkt[7] & 0x0F, (pkt[7] >> 4) & 1); // only payload advances it
        let c = &mut self.cc[pid];
        if let (Some(last), true) = (c.last, c.rejoin) {
            c.shift = (last + payload).wrapping_sub(cc) & 0x0F;
        }
        let out = (cc + c.shift) & 0x0F;
        pkt[7] = (pkt[7] & 0xF0) | out;
        *c = Counter { last: Some(out), shift: c.shift, rejoin: false };
    }

    fn rewrite(&mut self, pkt: &mut [u8]) {
        if pkt[4] != SYNC {
            return;
        }
        self.run_on(pkt);
        if let Some(i) = pcr_at(pkt) {
            let out = (read_pcr(pkt, i) + self.offset) & TS_MASK;
            write_pcr(pkt, i, out);
            self.last_pcr_out = Some(out);
        }
        // PTS/DTS sit in the PES header at the start of the first packet of each PES.
        let flags = pkt[7];
        if (pkt[5] & 0x40) == 0 || (flags & 0x10) == 0 {
            return;
        }
        let p = if (flags & 0x20) != 0 { 9 + pkt[8] as usize } else { 8 };
        if p + 9 > PACKET || pkt[p..p + 3] != [0, 0, 1] {
            return;
        }
        if (pkt[p + 6] & 0xC0) != 0x80 {
            return; // stream type without a PES header extension
        }
        let pts_dts = (pkt[p + 7] >> 6) & 3;
        if (pts_dts & 2) != 0 && p + 14 <= PACKET {
            let pts = self.shift_timestamp(&mut pkt[p + 9..p + 14]);
            let pid = ((pkt[5] as u16 & 0x1F) << 8) | pkt[6] as u16;
            let ig = (0x1400..=0x141F).contains(&pid); // interactive graphics streams
            if ig && pkt.get(p + 9 + pkt[p + 8] as usize) == Some(&SEGMENT_ICS) {
                self.ics_pts = Some(pts);
            }
            if pid == VIDEO_PID {
                let disc_pts = pts.wrapping_sub(self.offset) & TS_MASK;
                self.video_pts = Some((disc_pts, pts));
                self.note_video_pts(disc_pts);
                if self.awaiting_start {
                    self.awaiting_start = false;
                    self.start_pts = Some(pts);
                }
            }
        }
        if pts_dts == 3 && p + 19 <= PACKET {
            self.shift_timestamp(&mut pkt[p + 14..p + 19]);
        }
    }

    /// Shifts one PTS/DTS field and returns the new value.
    fn shift_timestamp(&self, b: &mut [u8]) -> u64 {
        let ts = (((b[0] as u64 >> 1) & 7) << 30) | ((b[1] as u64) << 22) | ((b[2] as u64 >> 1) << 15) | ((b[3] as u64) << 7) | (b[4] as u64 >> 1);
        let v = (ts + self.offset) & TS_MASK;
        b[0] = (b[0] & 0xF1) | (((v >> 30) as u8) << 1) | 1;
        b[1] = (v >> 22) as u8;
        b[2] = ((v >> 14) as u8) | 1;
        b[3] = (v >> 7) as u8;
        b[4] = ((v << 1) as u8) | 1;
        v
    }
}

fn ats(p: &[u8]) -> u64 {
    ((p[0] as u64 & 0x3F) << 24) | ((p[1] as u64) << 16) | ((p[2] as u64) << 8) | p[3] as u64
}

/// Index of the 6-byte PCR field, if this packet carries one.
fn pcr_at(p: &[u8]) -> Option<usize> {
    let has_adaptation = (p[7] & 0x20) != 0;
    (has_adaptation && p[8] >= 7 && (p[9] & 0x10) != 0).then_some(10)
}

fn read_pcr(p: &[u8], i: usize) -> u64 {
    ((p[i] as u64) << 25) | ((p[i + 1] as u64) << 17) | ((p[i + 2] as u64) << 9) | ((p[i + 3] as u64) << 1) | (p[i + 4] as u64 >> 7)
}

/// Writes the 33-bit base; the 6 reserved bits and 9-bit extension stay as they were.
fn write_pcr(p: &mut [u8], i: usize, v: u64) {
    p[i] = (v >> 25) as u8;
    p[i + 1] = (v >> 17) as u8;
    p[i + 2] = (v >> 9) as u8;
    p[i + 3] = (v >> 1) as u8;
    p[i + 4] = (((v & 1) as u8) << 7) | (p[i + 4] & 0x7F);
}

#[cfg(test)]
mod tests {
    use super::*;

    // A BDAV packet on PID 0x1011, tagged with `id` in its last byte so order can be checked.
    fn packet(id: u8, ats: u64, pcr: Option<u64>, pts: Option<u64>) -> Vec<u8> {
        let mut p = vec![0u8; 192];
        p[..4].copy_from_slice(&(ats as u32).to_be_bytes());
        p[4] = 0x47;
        p[5] = if pts.is_some() { 0x50 } else { 0x10 };
        p[6] = 0x11;
        let mut i = 8;
        if let Some(pcr) = pcr {
            p[7] = 0x30;
            p[8] = 7;
            p[9] = 0x10;
            p[10] = (pcr >> 25) as u8;
            p[11] = (pcr >> 17) as u8;
            p[12] = (pcr >> 9) as u8;
            p[13] = (pcr >> 1) as u8;
            p[14] = (((pcr & 1) << 7) | 0x7E) as u8;
            i = 16;
        } else {
            p[7] = 0x10;
        }
        if let Some(pts) = pts {
            p[i + 2] = 1;
            p[i + 3] = 0xE0;
            p[i + 6] = 0x80;
            p[i + 7] = 0x80;
            p[i + 8] = 5;
            p[i + 9] = (0x21 | ((pts >> 29) & 0x0E)) as u8;
            p[i + 10] = (pts >> 22) as u8;
            p[i + 11] = ((pts >> 14) | 1) as u8;
            p[i + 12] = (pts >> 7) as u8;
            p[i + 13] = ((pts << 1) | 1) as u8;
        }
        p[191] = id;
        p
    }

    fn pcr_of(p: &[u8]) -> u64 {
        read_pcr(p, 10)
    }

    fn pts_of(p: &[u8]) -> u64 {
        let i = 8 + 9; // PES header right after the TS header, PTS after its 9 fixed bytes
        (((p[i] as u64 >> 1) & 7) << 30) | ((p[i + 1] as u64) << 22) | ((p[i + 2] as u64 >> 1) << 15) | ((p[i + 3] as u64) << 7) | (p[i + 4] as u64 >> 1)
    }

    fn run(packets: &[Vec<u8>], chunk: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut rewriter = TimestampRewriter::default();
        let mut all = packets.concat();
        for part in all.chunks_mut(chunk) {
            rewriter.process(part, &mut |b: &[u8]| out.extend_from_slice(b));
        }
        out.chunks(192).map(<[u8]>::to_vec).collect()
    }

    // Clip A, then clip B starting over at an earlier clock (like a menu loop restarting).
    fn loop_join() -> Vec<Vec<u8>> {
        vec![
            packet(0, 1_000, Some(1_000_000), None),
            packet(1, 2_000, None, Some(1_050_000)),
            packet(2, 3_000, Some(1_003_600), None),
            packet(3, 600_000_000, None, Some(60_000)), // first packet of B, before B's first PCR
            packet(4, 600_001_000, Some(10_000), None),
            packet(5, 600_002_000, None, Some(63_600)),
        ]
    }

    #[test]
    fn loop_join_keeps_pcr_continuous_and_shifts_held_packets() {
        let out = run(&loop_join(), usize::MAX);
        assert_eq!(out.iter().map(|p| p[191]).collect::<Vec<_>>(), [0, 1, 2, 3, 4, 5]);
        assert_eq!(pcr_of(&out[0]), 1_000_000);
        assert_eq!(pts_of(&out[1]), 1_050_000);
        let new_pcr = 1_003_600 + PCR_GAP; // last PCR sent + PCR_GAP
        assert_eq!(pcr_of(&out[4]), new_pcr);
        let offset = new_pcr - 10_000;
        assert_eq!(pts_of(&out[3]), 60_000 + offset); // held, then sent with B's offset
        assert_eq!(pts_of(&out[5]), 63_600 + offset);
    }

    #[test]
    fn video_pts_pairs_the_disc_timestamp_with_the_sent_one() {
        let mut rewriter = TimestampRewriter::default();
        rewriter.process(&mut loop_join().concat(), &mut |_: &[u8]| {});
        let offset = 1_003_600 + PCR_GAP - 10_000;
        assert_eq!(rewriter.video_pts(), Some((63_600, ((63_600 + offset) * 100 / 9) as i64)));
    }

    #[test]
    fn subtitles_keep_their_own_clips_offset() {
        let mut rewriter = TimestampRewriter::default();
        rewriter.process(&mut loop_join().concat(), &mut |_: &[u8]| {});
        let offset = 1_003_600 + PCR_GAP - 10_000; // B's; A's was 0
        assert_eq!(rewriter.stream_us(1_040_000), 1_040_000 * 100 / 9, "the end of A, read after B began");
        assert_eq!(rewriter.stream_us(62_000), ((62_000 + offset) * 100 / 9) as i64);
        assert_eq!(rewriter.stream_us(9_000_000), ((9_000_000 + offset) * 100 / 9) as i64, "near no video: the current offset");
    }

    #[test]
    fn playlist_join_runs_on_from_the_out_time_and_the_counters() {
        let mut packets = loop_join();
        for (p, cc) in packets.iter_mut().zip([4, 5, 6, 9, 10, 11]) {
            p[7] |= cc; // B's counters jump, from 6 to 9
        }
        let mut rewriter = TimestampRewriter::default();
        let mut out = Vec::new();
        let mut emit = |b: &[u8]| out.extend_from_slice(b);
        rewriter.process(&mut packets[..3].concat(), &mut emit);
        rewriter.item_follows(1_053_600, 60_000); // A shown up to its last frame's end
        rewriter.process(&mut packets[3..].concat(), &mut emit);
        let out: Vec<_> = out.chunks(192).collect();
        assert_eq!(pts_of(out[3]), 1_053_600); // B's in-time where A's out-time was
        assert_eq!(pts_of(out[5]), 1_053_600 + 3_600);
        assert_eq!(out.iter().map(|p| p[7] & 0x0F).collect::<Vec<_>>(), [4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn packets_split_across_reads_come_out_the_same() {
        assert_eq!(run(&loop_join(), usize::MAX), run(&loop_join(), 100));
    }

    #[test]
    fn menu_time_is_the_menu_composition() {
        let mut ics = packet(2, 3_000, None, Some(1_080_000));
        ics[5] = 0x54; // PID 0x1400, the first IG stream
        ics[6] = 0x00;
        ics[22] = SEGMENT_ICS; // first payload byte, after the 5-byte PTS
        let mut stream = [packet(0, 1_000, Some(1_000_000), None), packet(1, 2_000, None, Some(1_050_000)), ics].concat();
        let mut rewriter = TimestampRewriter::default();
        rewriter.process(&mut stream, &mut |_| {});
        assert_eq!(rewriter.take_menu_time(), MenuTime::At(12_000_000));
        assert_eq!(rewriter.take_menu_time(), MenuTime::Now, "taken");
    }

    #[test]
    fn preloaded_menu_time_is_the_playlists_first_frame() {
        let mut rewriter = TimestampRewriter::default();
        rewriter.playlist_started();
        assert_eq!(rewriter.take_menu_time(), MenuTime::NotYet);
        let mut stream = [packet(0, 1_000, Some(1_000_000), None), packet(1, 2_000, None, Some(1_080_000))].concat();
        rewriter.process(&mut stream, &mut |_| {});
        assert_eq!(rewriter.take_menu_time(), MenuTime::At(12_000_000));
        assert_eq!(rewriter.take_menu_time(), MenuTime::Now, "taken");
    }

    #[test]
    fn continuous_stream_is_untouched() {
        let stream = vec![packet(0, 1_000, Some(1_000_000), None), packet(1, 2_000, None, Some(1_050_000)), packet(2, 3_000, Some(1_003_600), None)];
        assert_eq!(run(&stream, usize::MAX), stream);
    }
}
