//! The buffer between the network and the DAC. Audio is addressed by its position in the stream, so
//! packets may arrive twice or in any order without changing what is played.

use crate::wire::{State, MAX_MISSING};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    S16Le,
    S24Le3,
    S32Le,
    /// 32 bits of each channel in turn, oldest bit first.
    DsdU32Be,
}

impl Encoding {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "s16le" => Self::S16Le,
            "s24le3" => Self::S24Le3,
            "s32le" => Self::S32Le,
            "dsd_u32be" => Self::DsdU32Be,
            _ => return None,
        })
    }

    pub fn is_dsd(self) -> bool {
        self == Self::DsdU32Be
    }

    pub fn sample_bytes(self) -> usize {
        match self {
            Self::S16Le => 2,
            Self::S24Le3 => 3,
            Self::S32Le | Self::DsdU32Be => 4,
        }
    }

    pub fn silence(self) -> u8 {
        if self.is_dsd() { 0x69 } else { 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub encoding: Encoding,
    /// Samples per second of one channel; for DSD the bit rate.
    pub rate: u32,
    pub channels: u16,
}

impl Format {
    pub fn frame_bytes(&self) -> usize {
        self.encoding.sample_bytes() * self.channels as usize
    }

    /// Frames per second. A DSD frame has 32 bits of each channel.
    pub fn frame_rate(&self) -> u32 {
        if self.encoding.is_dsd() { self.rate / 32 } else { self.rate }
    }
}

/// How loud a fade is at step `i` of `len`, from 0 to 1.
pub fn swell(i: u64, len: u64) -> f64 {
    0.5 - 0.5 * (std::f64::consts::PI * (i as f64 + 0.5) / len as f64).cos()
}

/// Avoids the click where music is cut or comes back. Everything else goes on untouched.
pub struct Fade {
    len: u64,
    /// From 0, silent, to `len`, untouched.
    at: u64,
}

impl Fade {
    pub fn new(format: &Format) -> Self {
        // DSD cannot be scaled
        let len = if format.encoding.is_dsd() { 0 } else { format.rate as u64 / 100 };
        Self { len, at: len }
    }

    /// How many of `n` frames may still be taken while it is paused.
    pub fn left(&self, n: u64) -> u64 {
        n.min(self.at)
    }

    pub fn jump(&mut self, silent: bool) {
        self.at = if silent { 0 } else { self.len };
    }

    pub fn is_silent(&self) -> bool {
        self.at == 0
    }

    pub fn is_open(&self) -> bool {
        self.at == self.len
    }

    /// Scales the next frames on the way to silence or back.
    pub fn run(&mut self, frames: &mut [u8], encoding: Encoding, down: bool) {
        if !down && self.is_open() {
            return;
        }
        let size = encoding.sample_bytes();
        let shift = 8 * (4 - size as u32);
        for f in frames.chunks_exact_mut(size * 2) {
            if down {
                self.at = self.at.saturating_sub(1);
            }
            if self.is_open() {
                return;
            }
            let g = swell(self.at, self.len);
            if !down {
                self.at += 1;
            }
            for s in f.chunks_exact_mut(size) {
                let mut b = [0u8; 4];
                b[4 - size..].copy_from_slice(s);
                let v = ((i32::from_le_bytes(b) >> shift) as f64 * g).round() as i32;
                s.copy_from_slice(&(v << shift).to_le_bytes()[4 - size..]);
            }
        }
    }
}

pub struct Stream {
    pub id: u32,
    pub format: Format,
    ring: Vec<u8>,
    cap: u64,
    read: u64,
    contiguous: u64,
    /// What arrived beyond a gap, sorted, not touching each other.
    islands: Vec<(u64, u64)>,
    /// The sender has sent everything before this.
    announced: u64,
    pub end: Option<u64>,
    pub paused: bool,
    fade: Fade,
    playing: bool,
    ended: bool,
    /// The upsampling takes from this stream: enough has come in to begin.
    flowing: bool,
    /// The upsampling has completed the end, so nothing can follow in this stream.
    sealed: bool,
    pub start_frames: u64,
    pub underruns: u32,
    pub played: u64,
    pub played_at_us: u64,
    pub duplicates: u64,
    pub overflows: u64,
    pub fec_recovered: u64,
}

impl Stream {
    pub fn new(id: u32, format: Format, cap: u64, start_frames: u64) -> Self {
        Self {
            id,
            format,
            ring: vec![0; cap as usize * format.frame_bytes()],
            cap,
            read: 0,
            contiguous: 0,
            islands: Vec::new(),
            announced: 0,
            end: None,
            paused: false,
            fade: Fade::new(&format),
            playing: false,
            ended: false,
            flowing: false,
            sealed: false,
            start_frames: start_frames.min(cap / 2),
            underruns: 0,
            played: 0,
            played_at_us: 0,
            duplicates: 0,
            overflows: 0,
            fec_recovered: 0,
        }
    }

    pub fn state(&self) -> State {
        if self.ended {
            State::Ended
        } else if self.paused {
            State::Paused
        } else if self.playing {
            State::Playing
        } else {
            State::Buffering
        }
    }

    pub fn contiguous(&self) -> u64 {
        self.contiguous
    }

    pub fn read_position(&self) -> u64 {
        self.read
    }

    pub fn buffered(&self) -> u64 {
        self.contiguous - self.read
    }

    /// Returns `true` if a new gap became visible.
    pub fn insert(&mut self, offset: u64, payload: &[u8]) -> bool {
        let fb = self.format.frame_bytes();
        let end = offset.saturating_add((payload.len() / fb) as u64);
        let known = self.announced;
        // Positions that no sender can have reached yet come from a mistake
        if end > self.read + self.cap {
            self.overflows += 1;
            return false;
        }
        self.announced = self.announced.max(end);
        let start = offset.max(self.contiguous);
        if start >= end {
            self.duplicates += (payload.len() >= fb) as u64;
            return offset > known;
        }
        let mut src = &payload[(start - offset) as usize * fb..(end - offset) as usize * fb];
        let mut at = (start % self.cap) as usize * fb;
        while !src.is_empty() {
            let n = src.len().min(self.ring.len() - at);
            self.ring[at..at + n].copy_from_slice(&src[..n]);
            src = &src[n..];
            at = 0;
        }
        self.add_range(start, end);
        offset > known
    }

    fn add_range(&mut self, mut start: u64, mut end: u64) {
        if start <= self.contiguous {
            self.contiguous = self.contiguous.max(end);
            while self.islands.first().is_some_and(|i| i.0 <= self.contiguous) {
                self.contiguous = self.contiguous.max(self.islands.remove(0).1);
            }
            return;
        }
        let first = self.islands.partition_point(|i| i.1 < start);
        let last = self.islands.partition_point(|i| i.0 <= end);
        if first < last {
            let total = end - start;
            let held: u64 = self.islands[first..last].iter().map(|i| i.1.min(end).saturating_sub(i.0.max(start))).sum();
            self.duplicates += (held == total) as u64;
            start = start.min(self.islands[first].0);
            end = end.max(self.islands[last - 1].1);
        }
        self.islands.splice(first..last, [(start, end)]);
    }

    /// Frames that can be written now.
    pub fn room(&self) -> u64 {
        self.cap - self.buffered()
    }

    /// Takes back everything from this position on, unless playing got there already.
    pub fn truncate(&mut self, at: u64) -> bool {
        if self.read > at || self.ended || self.sealed {
            return false;
        }
        self.contiguous = self.contiguous.min(at);
        self.announced = self.contiguous;
        self.islands.clear();
        self.end = None;
        true
    }

    /// Lets more audio follow after an end that was set. `false` if it is too late for that.
    pub fn reopen(&mut self) -> bool {
        if self.sealed || self.ended {
            return false;
        }
        self.end = None;
        true
    }

    /// `true` if nothing can follow in this stream any more.
    pub fn is_closed(&self) -> bool {
        self.sealed || self.ended
    }

    fn complete(&self) -> bool {
        self.end.is_some_and(|e| self.contiguous >= e)
    }

    /// Copies the next frames, as many as there are.
    fn copy(&mut self, out: &mut [u8]) -> u64 {
        let fb = self.format.frame_bytes();
        let limit = self.end.unwrap_or(u64::MAX).min(self.contiguous);
        let n = ((out.len() / fb) as u64).min(limit.saturating_sub(self.read));
        let mut done = 0;
        let mut at = (self.read % self.cap) as usize * fb;
        let bytes = n as usize * fb;
        while done < bytes {
            let k = (bytes - done).min(self.ring.len() - at);
            out[done..done + k].copy_from_slice(&self.ring[at..at + k]);
            done += k;
            at = 0;
        }
        self.read += n;
        n
    }

    /// The next frames for the upsampling, which works ahead of the DAC. Returns how many there were.
    pub fn take(&mut self, out: &mut [u8]) -> u64 {
        self.flowing |= self.buffered() >= self.start_frames.max(1) || self.complete();
        let n = if self.flowing { self.copy(out) } else { 0 };
        self.fade.run(&mut out[..n as usize * self.format.frame_bytes()], self.format.encoding, false);
        n
    }

    /// For a stream that begins in the middle of a song.
    pub fn begin_softly(&mut self) {
        if self.read == 0 {
            self.fade.jump(true);
        }
    }

    /// Something is heard that would be cut.
    pub fn is_sounding(&self) -> bool {
        self.playing && !self.ended
    }

    /// DSD in PCM samples (DoP) must not be scaled. It has two markers in turn in the highest byte.
    fn holds_dop(&self) -> bool {
        let (size, fb) = (self.format.encoding.sample_bytes(), self.format.frame_bytes() as u64);
        let n = self.buffered().min(32);
        let mark = |i: u64, c: u64| self.ring[(((self.read + i) % self.cap) * fb + c * size as u64) as usize + size - 1];
        size > 2 && n >= 2 && (0..n).all(|i| mark(i, 0) == mark(i, 1) && mark(i, 0) == mark(0, 0) ^ if i % 2 == 1 { 0xFF } else { 0 }) && matches!(mark(0, 0), 0x05 | 0xFA)
    }

    /// Marks the end as final if all of it was taken.
    pub fn seal(&mut self) -> bool {
        self.sealed |= self.end.is_some_and(|e| self.read >= e);
        self.sealed
    }

    /// Goes back to a position whose audio is still here.
    pub fn rewind(&mut self, to: u64) -> bool {
        let newest = self.announced.max(self.contiguous);
        if to > self.read || newest - to > self.cap || self.is_closed() {
            return false;
        }
        self.read = to;
        self.flowing = false;
        self.playing = false;
        self.fade.jump(true);
        true
    }

    /// For the DAC while the upsampling runs: whether to play now. `ready` says that enough is finished.
    pub fn may_play(&mut self, ready: bool) -> bool {
        self.playing |= !self.paused && !self.ended && ready;
        self.playing && !self.paused
    }

    /// Nothing finished was left, because the stream is over or because it came too late.
    pub fn ran_out(&mut self, over: bool) {
        self.playing = false;
        if over {
            self.ended = true;
        } else {
            self.flowing = false;
            self.underruns += 1;
        }
    }

    pub fn announced_gap(&self) -> bool {
        self.announced > self.contiguous
    }

    fn has_range(&self, start: u64, end: u64) -> bool {
        if end <= self.contiguous {
            return true;
        }
        if start < self.contiguous {
            return self.islands.first().is_some_and(|&(s, e)| s <= self.contiguous && e >= end);
        }
        let idx = self.islands.partition_point(|i| i.1 < end);
        self.islands.get(idx).is_some_and(|&(s, e)| s <= start && e >= end)
    }

    fn xor_range_into(&self, start: u64, frames: usize, dst: &mut [u8]) {
        let fb = self.format.frame_bytes();
        let total = frames * fb;
        debug_assert_eq!(dst.len(), total);
        let mut at = (start % self.cap) as usize * fb;
        let mut done = 0;
        while done < total {
            let n = (total - done).min(self.ring.len() - at);
            let src = &self.ring[at..at + n];
            for (d, &s) in dst[done..done + n].iter_mut().zip(src.iter()) {
                *d ^= s;
            }
            done += n;
            at = 0;
        }
    }

    /// Zero-RTT single-packet XOR Forward Error Correction recovery using frames already stored
    /// in the ring buffer. Returns `true` if a missing packet was reconstructed and inserted.
    pub fn recover_fec(
        &mut self,
        base_offset: u64,
        group_count: u8,
        payload: &[u8],
        scratch: &mut Vec<u8>,
    ) -> bool {
        if !(2..=16).contains(&group_count) || payload.len() < 4 {
            return false;
        }
        let frames_per_pkt = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as u64;
        let fb = self.format.frame_bytes();
        let pkt_bytes = (frames_per_pkt as usize).saturating_mul(fb);
        if frames_per_pkt == 0 || payload.len() != 4 + pkt_bytes {
            return false;
        }
        let group_end = base_offset.saturating_add(frames_per_pkt * group_count as u64);
        // If all frames in this group are already behind `contiguous`, or outside the ring window
        // (would overlap already-overwritten slots), we cannot/need not recover.
        if group_end <= self.contiguous || group_end > self.read.saturating_add(self.cap) {
            return false;
        }
        let newest = self.announced.max(self.contiguous);
        if newest.saturating_sub(base_offset) >= self.cap {
            return false;
        }
        let mut missing_idx: Option<u8> = None;
        for i in 0..group_count {
            let s = base_offset + frames_per_pkt * i as u64;
            let e = s + frames_per_pkt;
            if !self.has_range(s, e) {
                if missing_idx.is_some() {
                    return false; // 2+ packets missing in this group -> fall back to ARQ resend
                }
                missing_idx = Some(i);
            }
        }
        let Some(miss_i) = missing_idx else {
            return false;
        };
        let miss_start = base_offset + frames_per_pkt * miss_i as u64;
        if miss_start < self.read {
            return false;
        }
        scratch.clear();
        scratch.extend_from_slice(&payload[4..]);
        for i in 0..group_count {
            if i == miss_i {
                continue;
            }
            let s = base_offset + frames_per_pkt * i as u64;
            self.xor_range_into(s, frames_per_pkt as usize, scratch);
        }
        self.insert(miss_start, scratch);
        self.fec_recovered += 1;
        true
    }

    pub fn missing(&self) -> Vec<(u64, u32)> {
        let mut out = Vec::new();
        let mut from = self.contiguous;
        for (start, end) in self.islands.iter().copied().chain([(self.announced, self.announced)]) {
            if start > from {
                out.push((from, (start - from).min(u32::MAX as u64) as u32));
                if out.len() == MAX_MISSING {
                    break;
                }
            }
            from = from.max(end);
        }
        out
    }

    /// Fills `out` with the next frames, or with silence where nothing may be played. Returns the
    /// number of frames of audio. After a pause began, there are a few more, which become silent.
    pub fn pull(&mut self, out: &mut [u8]) -> u64 {
        let fb = self.format.frame_bytes();
        let want = (out.len() / fb) as u64;
        let complete = self.complete();
        if !self.playing && !self.paused && !self.ended && (self.buffered() >= self.start_frames.max(1) || complete) {
            self.playing = true;
        }
        let mut n = 0;
        let encoding = self.format.encoding;
        if self.playing && (if self.paused { self.fade.is_open() } else { self.fade.is_silent() }) && self.holds_dop() {
            self.fade.jump(self.paused);
        }
        if self.playing && self.paused {
            n = self.fade.left(want);
            let part = &mut out[..n as usize * fb];
            let got = self.copy(part);
            self.fade.run(&mut part[..got as usize * fb], encoding, true);
            if got < n {
                self.fade.jump(true);
            }
            n = got;
        } else if self.playing {
            n = self.copy(out);
            self.fade.run(&mut out[..n as usize * fb], encoding, false);
            if n < want {
                self.playing = false;
                if complete {
                    self.ended = true;
                } else {
                    self.underruns += 1;
                }
            }
        }
        out[n as usize * fb..].fill(self.format.encoding.silence());
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FMT: Format = Format { encoding: Encoding::S16Le, rate: 44_100, channels: 2 };

    fn data(from: u64, n: u64) -> Vec<u8> {
        (from..from + n).flat_map(|f| ((f as u32).wrapping_mul(2_654_435_761) | 1).to_le_bytes()).collect()
    }

    #[test]
    fn any_order_with_losses_and_repeats_plays_the_same_samples() {
        let mut s = Stream::new(1, FMT, 1000, 100);
        let mut rng = 12345u64;
        let mut rand = |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % n
        };
        let (mut sent, mut got) = (0u64, Vec::new());
        let total = 50_000;
        s.end = Some(total);
        while s.state() != State::Ended {
            for _ in 0..4 {
                let n = (1 + rand(60)).min(total - sent);
                if sent + n <= s.read_position() + 900 {
                    if rand(4) != 0 {
                        s.insert(sent, &data(sent, n));
                    }
                    sent += n;
                }
            }
            s.insert(sent, &[]);
            for (at, n) in s.missing() {
                assert!(at + n as u64 <= sent);
                if rand(2) == 0 {
                    s.insert(at, &data(at, n as u64));
                }
            }
            let mut out = vec![0; 40 * 4];
            let n = s.pull(&mut out) as usize;
            got.extend_from_slice(&out[..n * 4]);
            assert!(out[n * 4..].iter().all(|b| *b == 0));
        }
        assert_eq!(got.len(), total as usize * 4);
        assert!(got == data(0, total));
    }

    #[test]
    fn audio_that_was_not_played_can_be_taken_back() {
        let mut s = Stream::new(1, FMT, 100, 10);
        s.insert(0, &data(0, 60));
        let mut out = vec![0; 20 * 4];
        s.pull(&mut out);
        assert!(!s.truncate(10) && s.truncate(30));
        assert_eq!((s.buffered(), s.room(), s.missing()), (10, 90, vec![]));
        s.insert(30, &data(500, 20));
        s.pull(&mut out);
        assert_eq!(out, [data(20, 10), data(500, 10)].concat());
    }

    #[test]
    fn pause_keeps_the_place_and_far_positions_are_refused() {
        // So slow that a fade has no length
        let mut s = Stream::new(1, Format { rate: 50, ..FMT }, 100, 10);
        s.insert(0, &data(0, 50));
        let mut out = vec![0; 20 * 4];
        assert_eq!(s.pull(&mut out), 20);
        s.paused = true;
        assert_eq!((s.pull(&mut out), s.state()), (0, State::Paused));
        s.paused = false;
        assert_eq!(s.pull(&mut out), 20);
        assert_eq!(out, data(20, 20));
        assert!(!s.insert(1 << 60, &data(0, 5)));
        assert_eq!((s.overflows, s.missing()), (1, vec![]));
        assert_eq!((s.pull(&mut out), s.state(), s.underruns), (10, State::Buffering, 1));
    }

    fn sine(from: u64, n: u64) -> Vec<u8> {
        (from..from + n).flat_map(|f| { let v = ((f as f64 * 0.05).sin() * 20_000.0) as i16; [v, v] }).flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn a_pause_is_soft_and_nothing_else_changes() {
        let mut s = Stream::new(1, FMT, 20_000, 10);
        s.insert(0, &sine(0, 10_000));
        let pull = |s: &mut Stream, times: usize| -> Vec<u8> {
            (0..times).flat_map(|_| { let mut o = vec![0; 100 * 4]; s.pull(&mut o); o }).collect()
        };
        let before = pull(&mut s, 10);
        // The start of a song is exact
        assert!(before == sine(0, 1000));
        s.paused = true;
        let end = pull(&mut s, 6);
        assert_eq!(s.read_position(), 1441);
        s.paused = false;
        let back = pull(&mut s, 10);
        assert_eq!(s.read_position(), 2441);
        let all: Vec<i32> = [before, end, back.clone()].concat().chunks(4).map(|b| i16::from_le_bytes([b[0], b[1]]) as i32).collect();
        // A sine of this kind moves 1000 at most
        assert!(all.windows(2).all(|w| (w[0] - w[1]).abs() <= 1010));
        assert!(all[1441..1600].iter().all(|v| *v == 0));
        assert!(back[441 * 4..] == sine(1441 + 441, 559)[..]);
    }

    #[test]
    fn a_start_inside_a_song_is_soft() {
        let mut s = Stream::new(1, FMT, 20_000, 10);
        s.begin_softly();
        s.insert(0, &[0xFF, 0x7F].repeat(4000));
        let mut out = vec![0; 1000 * 4];
        s.pull(&mut out);
        let v: Vec<i16> = out.chunks(4).map(|b| i16::from_le_bytes([b[2], b[3]])).collect();
        assert!(v[0] < 10 && v.windows(2).all(|w| w[0] <= w[1]) && v[440] > 32700 && v[441..].iter().all(|v| *v == 32767));
    }

    #[test]
    fn dsd_in_pcm_and_native_dsd_are_not_scaled() {
        let dop: Vec<u8> = (0..4000).flat_map(|i| { let m = if i % 2 == 0 { 0x05 } else { 0xFA }; [1, 2, m, 3, 4, m] }).collect();
        for (encoding, data) in [(Encoding::S24Le3, dop), (Encoding::DsdU32Be, vec![0x5A; 32_000])] {
            let f = Format { encoding, rate: 176_400, channels: 2 };
            let mut s = Stream::new(1, f, 20_000, 10);
            s.insert(0, &data);
            let fb = f.frame_bytes();
            let mut out = vec![0; 1001 * fb];
            s.pull(&mut out);
            s.paused = true;
            assert_eq!(s.pull(&mut out), 0);
            assert!(out.iter().all(|b| *b == encoding.silence()));
            s.paused = false;
            assert_eq!(s.pull(&mut out), 1001);
            assert!(out == data[1001 * fb..2002 * fb]);
        }
    }

    #[test]
    fn fec_recovers_any_single_dropped_packet_zero_rtt() {
        let mut s = Stream::new(1, FMT, 1000, 10);
        let k: u8 = 8;
        let fpp: u64 = 20;
        let fb = FMT.frame_bytes();
        let pkt_bytes = fpp as usize * fb;
        let pkts: Vec<Vec<u8>> = (0..k as u64).map(|i| data(i * fpp, fpp)).collect();

        // Build FEC payload: [fpp u32 BE][XOR of all k packets]
        let mut fec = Vec::with_capacity(4 + pkt_bytes);
        fec.extend_from_slice(&(fpp as u32).to_be_bytes());
        fec.resize(4 + pkt_bytes, 0);
        for p in &pkts {
            for (d, &b) in fec[4..].iter_mut().zip(p.iter()) {
                *d ^= b;
            }
        }

        // Drop packet #3 out of 0..8
        for (i, p) in pkts.iter().enumerate() {
            if i != 3 {
                s.insert(i as u64 * fpp, p);
            }
        }
        assert_eq!(s.missing(), vec![(3 * fpp, fpp as u32)]);
        let mut scratch = Vec::new();
        assert!(s.recover_fec(0, k, &fec, &mut scratch));
        assert_eq!(s.fec_recovered, 1);
        assert!(s.missing().is_empty());
        assert_eq!(s.contiguous(), k as u64 * fpp);

        let mut out = vec![0u8; k as usize * pkt_bytes];
        assert_eq!(s.pull(&mut out), k as u64 * fpp);
        assert_eq!(out, data(0, k as u64 * fpp));
    }
}
