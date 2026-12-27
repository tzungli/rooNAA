//! DSF and DFF files, and DSD as PCM for the cases in which the DAC cannot get DSD.

use std::f64::consts::PI;
use std::io::{Read, Seek, SeekFrom};

use super::decode::{Failure, Info, Source};

/// What an idle DSD line looks like.
const SILENCE: u8 = 0x69;

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn u64le(b: &[u8]) -> u64 {
    u32le(b) as u64 | (u32le(&b[4..]) as u64) << 32
}

fn u64be(b: &[u8]) -> u64 {
    b[..8].iter().fold(0, |v, x| v << 8 | *x as u64)
}

pub struct DsdFile<R> {
    input: R,
    info: Info,
    channels: usize,
    lsb_first: bool,
    /// Bytes of one channel that stand together.
    block: usize,
    data_at: u64,
    /// Bytes of one channel.
    total: u64,
    pos: u64,
    /// Bytes to leave out after a jump.
    skip: usize,
    buf: Vec<u8>,
}

impl<R: Read + Seek> DsdFile<R> {
    /// The file begins with `head`, which was read already.
    pub fn open(mut input: R, head: [u8; 4]) -> Result<Self, Failure> {
        let (channels, rate, lsb_first, block, data_at, total, tags_at);
        if &head == b"DSD " {
            let mut h = [0u8; 88];
            input.read_exact(&mut h)?;
            // Positions in the file are 4 more than in `h`
            let format = u64le(&h[28..]);
            if &h[24..28] != b"fmt " || !(52..=4096).contains(&format) || u32le(&h[40..]) != 0 {
                return Err(Failure::Format("DSF".into()));
            }
            channels = u32le(&h[48..]) as usize;
            rate = u32le(&h[52..]);
            lsb_first = u32le(&h[56..]) == 1;
            let samples = u64le(&h[60..]);
            block = u32le(&h[68..]) as usize;
            let (id, size) = (h[76..80].to_vec(), u64le(&h[80..]));
            if id != b"data" || !(4..=1 << 20).contains(&block) || block % 4 != 0 {
                return Err(Failure::Format("DSF".into()));
            }
            data_at = 92;
            tags_at = Some(u64le(&h[16..])).filter(|p| *p > data_at);
            let held = size.saturating_sub(12) / channels.max(1) as u64;
            total = samples.div_ceil(8).min(held);
        } else {
            let mut h = [0u8; 12];
            input.read_exact(&mut h)?;
            if &h[8..] != b"DSD " {
                return Err(Failure::Format("DFF".into()));
            }
            let (mut at, mut found) = (16u64, (0usize, 0u32));
            loop {
                let mut c = [0u8; 12];
                input.read_exact(&mut c)?;
                at += 12;
                let size = u64be(&c[4..]);
                match &c[..4] {
                    b"PROP" if size <= 1 << 20 => {
                        let mut p = vec![0u8; size as usize];
                        input.read_exact(&mut p)?;
                        let mut i = 4;
                        while i + 12 <= p.len() {
                            let n = u64be(&p[i + 4..]).min(1 << 20) as usize;
                            let d = p.get(i + 12..i + 12 + n).unwrap_or(&[]);
                            match &p[i..i + 4] {
                                b"FS  " if n >= 4 => found.1 = u32::from_be_bytes([d[0], d[1], d[2], d[3]]),
                                b"CHNL" if n >= 2 => found.0 = u16::from_be_bytes([d[0], d[1]]) as usize,
                                b"CMPR" if n >= 4 && &d[..4] != b"DSD " => return Err(Failure::Format("DST".into())),
                                _ => {}
                            }
                            i += 12 + n + n % 2;
                        }
                    }
                    b"DSD " => {
                        (channels, rate) = found;
                        data_at = at;
                        total = size / channels.max(1) as u64;
                        break;
                    }
                    b"DST " => return Err(Failure::Format("DST".into())),
                    _ => {
                        let next = (at + size).saturating_add(size % 2);
                        input.seek(SeekFrom::Start(next))?;
                        at = next;
                        continue;
                    }
                }
                at += size;
                if size % 2 == 1 {
                    input.read_exact(&mut [0u8])?;
                    at += 1;
                }
            }
            (lsb_first, block) = (false, 1);
            let size = total * channels as u64;
            tags_at = Some(data_at.saturating_add(size + size % 2));
        }
        if !(1..=2).contains(&channels) {
            return Err(Failure::Channels(channels));
        }
        if rate < 1_000_000 || total == 0 {
            return Err(Failure::Format(format!("DSD {rate}")));
        }
        let info = Info { dsd: true, rate, bits: 1, codec: if block == 1 { "DFF" } else { "DSF" }, duration: Some(total as f64 * 8.0 / rate as f64), tags: None, tags_at };
        Ok(Self { input, info, channels, lsb_first, block, data_at, total, pos: 0, skip: 0, buf: Vec::new() })
    }
}

impl<R: Read + Seek + Send> Source for DsdFile<R> {
    fn info(&self) -> &Info {
        &self.info
    }

    fn next(&mut self, out: &mut Vec<u8>) -> Result<bool, Failure> {
        out.clear();
        let left = self.total - self.pos;
        if left == 0 {
            return Ok(false);
        }
        // Whole blocks of every channel. DFF alternates byte by byte
        let per_channel = if self.block == 1 { 4096 } else { self.block };
        self.buf.resize(per_channel * self.channels, 0);
        let mut n = 0;
        while n < self.buf.len() {
            let k = self.input.read(&mut self.buf[n..])?;
            if k == 0 {
                break;
            }
            n += k;
        }
        let mut have = if self.block == 1 { n / self.channels } else if n == self.buf.len() { self.block } else { 0 };
        have = have.min(left as usize);
        if have == 0 {
            self.pos = self.total;
            return Ok(false);
        }
        self.pos += have as u64;
        let byte = |c: usize, i: usize| {
            if i >= have {
                return SILENCE;
            }
            let c = c.min(self.channels - 1);
            let b = if self.block == 1 { self.buf[i * self.channels + c] } else { self.buf[c * self.block + i] };
            if self.lsb_first { b.reverse_bits() } else { b }
        };
        for at in (self.skip..have).step_by(4) {
            for c in 0..2 {
                out.extend((0..4).map(|i| byte(c, at + i)));
            }
        }
        self.skip = 0;
        Ok(true)
    }

    fn seek(&mut self, seconds: f64) -> Result<f64, Failure> {
        let byte = ((seconds * self.info.rate as f64 / 32.0) as u64 * 4).min(self.total);
        let step = if self.block == 1 { 4 } else { self.block as u64 };
        let start = byte / step * step;
        self.input.seek(SeekFrom::Start(self.data_at + start * self.channels as u64))?;
        self.pos = start;
        self.skip = (byte - start) as usize;
        Ok(byte as f64 * 8.0 / self.info.rate as f64)
    }
}

/// Low-pass with the sum 1. `cutoff` is where it reaches half, as a part of the sample rate.
fn low_pass(taps: usize, cutoff: f64) -> Vec<f64> {
    let middle = (taps - 1) as f64 / 2.0;
    let mut h: Vec<f64> = (0..taps)
        .map(|i| {
            let x = i as f64 - middle;
            let sinc = if x == 0.0 { 2.0 * cutoff } else { (2.0 * PI * cutoff * x).sin() / (PI * x) };
            let p = 2.0 * PI * i as f64 / (taps - 1) as f64;
            // Blackman-Harris
            sinc * (0.35875 - 0.48829 * p.cos() + 0.14128 * (2.0 * p).cos() - 0.01168 * (3.0 * p).cos())
        })
        .collect();
    let sum: f64 = h.iter().sum();
    h.iter_mut().for_each(|v| *v /= sum);
    h
}

/// Turns DSD into PCM, first to eight times the base rate, then to the rate wanted.
pub struct ToPcm {
    inner: Box<dyn Source>,
    info: Info,
    /// DSD bytes for one step of the first filter.
    step: usize,
    /// The first filter: for every byte of its length the sum for each of the 256 values.
    table: Vec<[f32; 256]>,
    second: Vec<f32>,
    ratio: usize,
    bytes: [Vec<u8>; 2],
    middle: [Vec<f32>; 2],
    buf: Vec<u8>,
}

impl ToPcm {
    /// Rates that a DSD rate can become, best first.
    pub fn rates(dsd: u32) -> [u32; 3] {
        let base = if dsd % 44_100 == 0 { 44_100 } else { 48_000 };
        [base * 4, base * 2, base]
    }

    pub fn new(inner: Box<dyn Source>, rate: u32) -> Self {
        let from = inner.info();
        let base = if from.rate % 44_100 == 0 { 44_100 } else { 48_000 };
        let step = (from.rate / (base * 8) / 8).max(1) as usize;
        let ratio = (base * 8 / rate) as usize;
        let first = low_pass(step * 96, 1.0 / (step as f64 * 16.0));
        let table = first
            .chunks_exact(8)
            .map(|h| std::array::from_fn(|b| h.iter().enumerate().map(|(i, h)| if b >> (7 - i) & 1 == 1 { *h } else { -*h }).sum::<f64>() as f32))
            .collect::<Vec<_>>();
        // Half at 40 kHz or, for the lower rates, just below half the rate
        let cutoff = 40_000f64.min(rate as f64 * 0.46);
        let second: Vec<f32> = low_pass(32 * ratio, cutoff / (base as f64 * 8.0)).into_iter().map(|v| v as f32).collect();
        let info = Info { dsd: false, rate, bits: 24, codec: from.codec, duration: from.duration, tags: from.tags.clone(), tags_at: from.tags_at };
        let mut s = Self { inner, info, step, table, second, ratio, bytes: Default::default(), middle: Default::default(), buf: Vec::new() };
        s.reset();
        s
    }

    fn reset(&mut self) {
        for c in 0..2 {
            self.bytes[c] = vec![SILENCE; self.table.len() - self.step];
            self.middle[c] = vec![0.0; self.second.len() - self.ratio];
        }
    }
}

impl Source for ToPcm {
    fn info(&self) -> &Info {
        &self.info
    }

    fn next(&mut self, out: &mut Vec<u8>) -> Result<bool, Failure> {
        out.clear();
        if !self.inner.next(&mut self.buf)? {
            return Ok(false);
        }
        let mut done: [Vec<f32>; 2] = Default::default();
        for c in 0..2 {
            let bytes = &mut self.bytes[c];
            bytes.extend(self.buf.chunks_exact(8).flat_map(|f| &f[c * 4..c * 4 + 4]));
            let mut at = 0;
            while at + self.table.len() <= bytes.len() {
                let sum: f32 = self.table.iter().zip(&bytes[at..]).map(|(t, b)| t[*b as usize]).sum();
                self.middle[c].push(sum);
                at += self.step;
            }
            bytes.drain(..at);
            let middle = &mut self.middle[c];
            let mut at = 0;
            while at + self.second.len() <= middle.len() {
                done[c].push(self.second.iter().zip(&middle[at..]).map(|(h, v)| h * v).sum());
                at += self.ratio;
            }
            middle.drain(..at);
        }
        for (l, r) in done[0].iter().zip(&done[1]) {
            for v in [l, r] {
                out.extend_from_slice(&((*v as f64 * 2_147_483_648.0) as i32).to_le_bytes());
            }
        }
        Ok(true)
    }

    fn seek(&mut self, seconds: f64) -> Result<f64, Failure> {
        self.reset();
        self.inner.seek(seconds)
    }
}

/// DSD that travels in PCM samples (DoP), given back as DSD.
pub struct FromDop {
    inner: Box<dyn Source>,
    info: Info,
    buf: Vec<u8>,
    rest: Vec<u8>,
}

impl FromDop {
    /// `true` if these PCM frames hold DSD. The marker in the upper byte changes with every frame.
    pub fn is_dop(rate: u32, frames: &[u8]) -> bool {
        let marks: Vec<[u8; 2]> = frames.chunks_exact(8).take(256).map(|f| [f[3], f[7]]).collect();
        rate >= 176_400 && marks.len() >= 64 && marks.iter().enumerate().all(|(i, m)| m[0] == m[1] && matches!(m[0], 0x05 | 0xFA) && (i == 0 || m[0] != marks[i - 1][0]))
    }

    pub fn new(inner: Box<dyn Source>) -> Self {
        let i = inner.info();
        let info = Info { dsd: true, rate: i.rate * 16, bits: 1, codec: "DoP", duration: i.duration, tags: i.tags.clone(), tags_at: i.tags_at };
        Self { inner, info, buf: Vec::new(), rest: Vec::new() }
    }
}

impl Source for FromDop {
    fn info(&self) -> &Info {
        &self.info
    }

    fn next(&mut self, out: &mut Vec<u8>) -> Result<bool, Failure> {
        out.clear();
        if !self.inner.next(&mut self.buf)? {
            return Ok(false);
        }
        self.rest.extend_from_slice(&self.buf);
        let whole = self.rest.len() / 16 * 16;
        for f in self.rest[..whole].chunks_exact(16) {
            for c in [0, 4] {
                for s in [&f[c..c + 4], &f[c + 8..c + 12]] {
                    let ok = matches!(s[3], 0x05 | 0xFA);
                    out.extend_from_slice(&if ok { [s[2], s[1]] } else { [SILENCE; 2] });
                }
            }
        }
        self.rest.drain(..whole);
        Ok(true)
    }

    fn seek(&mut self, seconds: f64) -> Result<f64, Failure> {
        self.rest.clear();
        self.inner.seek(seconds)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Cursor;

    /// A tone as DSD, second-order modulator.
    pub fn tone(rate: f64, hz: f64, level: f64, bytes: usize) -> Vec<u8> {
        let (mut a, mut b, mut n) = (0.0, 0.0, 0u64);
        (0..bytes)
            .map(|_| {
                (0..8).fold(0u8, |v, _| {
                    let x = level * (2.0 * PI * hz * n as f64 / rate).sin();
                    n += 1;
                    let y: f64 = if b >= 0.0 { 1.0 } else { -1.0 };
                    a += x - y;
                    b += a - y;
                    v << 1 | (y > 0.0) as u8
                })
            })
            .collect()
    }

    pub fn dsf(rate: u32, l: &[u8], r: &[u8], lsb: bool) -> Vec<u8> {
        let blocks = l.len().div_ceil(4096);
        let data = (blocks * 8192) as u64;
        let mut f = b"DSD ".to_vec();
        for v in [28, 92 + data, 0] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        f.extend_from_slice(b"fmt ");
        f.extend_from_slice(&52u64.to_le_bytes());
        for v in [1, 0, 2, 2, rate, if lsb { 1 } else { 8 }] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        f.extend_from_slice(&(l.len() as u64 * 8).to_le_bytes());
        f.extend_from_slice(&4096u32.to_le_bytes());
        f.extend_from_slice(&[0; 4]);
        f.extend_from_slice(b"data");
        f.extend_from_slice(&(data + 12).to_le_bytes());
        for i in 0..blocks {
            for c in [l, r] {
                let mut b: Vec<u8> = c[i * 4096..c.len().min((i + 1) * 4096)].iter().map(|b| if lsb { b.reverse_bits() } else { *b }).collect();
                b.resize(4096, 0);
                f.extend(b);
            }
        }
        f
    }

    pub fn dff(rate: u32, l: &[u8], r: &[u8]) -> Vec<u8> {
        let chunk = |id: &[u8], d: &[u8]| [id, &(d.len() as u64).to_be_bytes(), d].concat();
        let prop = [&b"SND "[..], &chunk(b"FS  ", &rate.to_be_bytes()), &chunk(b"CHNL", b"\0\x02SLFTSRGT"), &chunk(b"CMPR", b"DSD \x0enot compressed\0")].concat();
        let data: Vec<u8> = l.iter().zip(r).flat_map(|(a, b)| [*a, *b]).collect();
        let body = [&b"DSD "[..], &chunk(b"FVER", &[1, 5, 0, 0]), &chunk(b"PROP", &prop), &chunk(b"DSD ", &data)].concat();
        chunk(b"FRM8", &body)
    }

    pub fn all(s: &mut dyn Source) -> Vec<u8> {
        let (mut all, mut out) = (Vec::new(), Vec::new());
        while s.next(&mut out).unwrap() {
            all.extend_from_slice(&out);
        }
        all
    }

    fn open(f: Vec<u8>) -> DsdFile<Cursor<Vec<u8>>> {
        let head = [f[0], f[1], f[2], f[3]];
        let mut c = Cursor::new(f);
        c.set_position(4);
        DsdFile::open(c, head).unwrap()
    }

    #[test]
    fn every_container_gives_the_same_bits() {
        let l: Vec<u8> = (0..10_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        let r: Vec<u8> = l.iter().rev().copied().collect();
        let want: Vec<u8> = l.chunks(4).zip(r.chunks(4)).flat_map(|(a, b)| [a, b].concat()).collect();
        for f in [dsf(2_822_400, &l, &r, true), dsf(2_822_400, &l, &r, false), dff(2_822_400, &l, &r)] {
            let mut s = open(f);
            assert_eq!((s.info.rate, s.info.duration), (2_822_400, Some(80_000.0 / 2_822_400.0)));
            assert!(all(&mut s) == want);
            // To the middle of a block
            let at = s.seek(5000.0 * 8.0 / 2_822_400.0 + 1e-9).unwrap();
            assert!((at - 40_000.0 / 2_822_400.0).abs() < 1e-9);
            assert!(all(&mut s) == want[10_000..]);
        }
    }

    #[test]
    fn dop_is_recognised_and_undone() {
        let l = tone(2_822_400.0, 1000.0, 0.5, 4096);
        let r = tone(2_822_400.0, 700.0, 0.5, 4096);
        let mut pcm = Vec::new();
        for (i, (a, b)) in l.chunks(2).zip(r.chunks(2)).enumerate() {
            let mark = if i % 2 == 0 { 0x05 } else { 0xFA };
            pcm.extend_from_slice(&[0, a[1], a[0], mark, 0, b[1], b[0], mark]);
        }
        assert!(FromDop::is_dop(176_400, &pcm) && !FromDop::is_dop(44_100, &pcm) && !FromDop::is_dop(176_400, &[0; 4096]));
        struct Once(Option<Vec<u8>>, Info);
        impl Source for Once {
            fn info(&self) -> &Info {
                &self.1
            }
            fn next(&mut self, out: &mut Vec<u8>) -> Result<bool, Failure> {
                *out = self.0.take().unwrap_or_default();
                Ok(!out.is_empty())
            }
            fn seek(&mut self, _: f64) -> Result<f64, Failure> {
                Ok(0.0)
            }
        }
        let info = Info { dsd: false, rate: 176_400, bits: 24, codec: "WAV", duration: None, tags: None, tags_at: None };
        let mut d = FromDop::new(Box::new(Once(Some(pcm), info)));
        assert_eq!(d.info().rate, 2_822_400);
        let want: Vec<u8> = l.chunks(4).zip(r.chunks(4)).flat_map(|(a, b)| [a, b].concat()).collect();
        assert!(all(&mut d) == want);
    }

    /// Level of a frequency in dB of full scale.
    fn level(v: &[f64], rate: f64, hz: f64) -> f64 {
        let n = v.len() as f64;
        let (mut re, mut im) = (0.0, 0.0);
        for (i, x) in v.iter().enumerate() {
            let w = 1.0 - (2.0 * PI * i as f64 / n).cos();
            let p = 2.0 * PI * hz * i as f64 / rate;
            re += x * w * p.cos();
            im += x * w * p.sin();
        }
        20.0 * (2.0 * (re * re + im * im).sqrt() / n).log10()
    }

    /// cargo test --release -- --ignored --nocapture speed
    #[test]
    #[ignore]
    fn speed() {
        let l = tone(22_579_200.0, 1000.0, 0.5, 22_579_200 / 8 * 4);
        let mut s = ToPcm::new(Box::new(open(dsf(22_579_200, &l, &l, true))), 176_400);
        let began = std::time::Instant::now();
        all(&mut s);
        println!("DSD512 as PCM: {:.1} times as fast as it plays", 4.0 / began.elapsed().as_secs_f64());
    }

    #[test]
    fn dsd_as_pcm_keeps_level_and_channels() {
        for (rate, out) in [(2_822_400u32, 176_400u32), (22_579_200, 176_400), (24_576_000, 192_000), (5_644_800, 88_200), (2_822_400, 44_100)] {
            let bytes = rate as usize / 8 / 10 / 4 * 4;
            let l = tone(rate as f64, 1000.0, 0.5, bytes);
            let r = tone(rate as f64, 15_000.0, 0.25, bytes);
            let mut s = ToPcm::new(Box::new(open(dsf(rate, &l, &r, true))), out);
            assert_eq!(s.info().rate, out);
            let pcm = all(&mut s);
            let take = |c: usize| -> Vec<f64> { pcm.chunks_exact(8).skip(out as usize / 100).map(|f| i32::from_le_bytes([f[c], f[c + 1], f[c + 2], f[c + 3]]) as f64 / 2_147_483_648.0).take(out as usize / 20).collect() };
            let (a, b) = (take(0), take(4));
            assert!((level(&a, out as f64, 1000.0) + 6.02).abs() < 0.05, "{rate} {out}: {}", level(&a, out as f64, 1000.0));
            assert!((level(&b, out as f64, 15_000.0) + 12.04).abs() < 0.1, "{rate} {out}: {}", level(&b, out as f64, 15_000.0));
            assert!(level(&a, out as f64, 15_000.0) < -80.0);
            let frames = pcm.len() / 8;
            assert!(frames.abs_diff(out as usize / 10) <= 2, "{frames}");
        }
    }
}
