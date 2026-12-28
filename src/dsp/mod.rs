//! Upsampling on this device: PCM of 44.1 to 96 kHz becomes PCM of up to 384 kHz or DSD of up to
//! DSD512. It sits between the stream and the thread that feeds the DAC. While it is switched off, and
//! for every other format, nothing here runs and the samples go on untouched.

pub mod filter;
mod cut;
pub mod modulator;
mod simd;
pub mod speed;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;

use self::filter::{Filter, Second, Upsampler};
use self::modulator::{Kind, Modulator};
use crate::alsa::SampleFormat;
use crate::audio::{Device, Plan};
use crate::settings::{Family, Mode, Settings, Upsampling};
use crate::stream::{Encoding, Fade, Format, Stream};
use crate::{locked, log, App, Origin};

/// Finished audio that is kept ready for the DAC, and how much of it there must be to begin.
const READY_MS: u64 = 250;
/// A live source is only a little ahead, so less must do.
const READY_LIVE_MS: u64 = 60;
/// The end of the audio is only completed when this little is left, because more may still follow.
const LAST_MS: u64 = 120;
const BLOCK_MS: u32 = 10;
const FULL: u32 = 65536;
/// Above this the modulators bend the peaks.
const KNEE: f64 = 0.65;
/// Rate that the first step makes on the way to DSD, as a multiple of 44.1 or 48 kHz.
const BEFORE_SECOND: u32 = 8;
/// Rate of the samples that the modulators get, as a multiple of 44.1 or 48 kHz.
const BEFORE_BITS: u32 = 32;

/// What is made of a source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Target {
    pub filter: Filter,
    /// First step: how many samples it makes of one.
    pub ratio: u32,
    pub format: Format,
    pub kind: Option<Kind>,
    /// Bits that arrive at the DAC, for PCM.
    pub bits: u16,
    /// From 48 kHz to a multiple of 44.1 kHz.
    pub cross: bool,
    pub headroom_db: f32,
}

impl Target {
    /// Multiple of 44.1 or 48 kHz.
    pub fn multiple(&self) -> u32 {
        self.format.rate / if self.format.rate % 44_100 == 0 { 44_100 } else { 48_000 }
    }
}

/// Which target the settings ask for, or the next lower one that the DAC takes and this device can
/// calculate. `None` leaves the audio as it is.
pub fn target(settings: &Settings, device: &Device, speeds: Option<&speed::Report>, source: &Format) -> Option<(Target, Plan)> {
    let u = &settings.upsampling;
    if u.mode == Mode::Off || source.encoding.is_dsd() || source.channels != 2 {
        return None;
    }
    // 44.1 or 48 kHz, and the source as a multiple of it
    let (base, times) = match source.rate {
        44_100 | 48_000 => (source.rate, 1),
        88_200 | 96_000 => (source.rate / 2, 2),
        _ => return None,
    };
    let filter = if speeds.is_none_or(|s| s.fits_filter(u.filter, times)) { u.filter } else { Filter::PreciseLinear };
    let make = |encoding, rate, ratio, cross| {
        let format = Format { encoding, rate, channels: 2 };
        let plan = device.plan(&format, 32, settings.dsd)?;
        let bits = match plan.format {
            SampleFormat::S16Le => 16,
            SampleFormat::S24Le | SampleFormat::S24Le3 => 24,
            _ => 32,
        };
        let kind = encoding.is_dsd().then_some(u.modulator);
        Some((Target { filter, ratio, format, kind, bits, cross, headroom_db: u.headroom_db }, plan))
    };
    if u.mode == Mode::Pcm {
        return [8, 4, 2].into_iter().filter(|r| *r <= u.pcm && *r > times).find_map(|r| make(Encoding::S32Le, base * r, r / times, false));
    }
    let families: &[u32] = match (base, u.family) {
        (48_000, Family::Own) => &[48_000, 44_100],
        _ => &[44_100],
    };
    [512, 256, 128, 64]
        .into_iter()
        .filter(|m| *m <= u.dsd && speeds.is_none_or(|s| s.fits(u.modulator, *m)))
        .find_map(|m| families.iter().find_map(|f| make(Encoding::DsdU32Be, f * m, BEFORE_SECOND / times, base != *f)))
}

/// How much later the sender's audio is heard because of the upsampling. It has to be there on top of
/// the buffer that was set.
pub fn delay_ms(u: &Upsampling) -> u32 {
    if u.mode == Mode::Off { 0 } else { READY_MS as u32 + BLOCK_MS + u.filter.delay_ms() }
}

/// PCM that is quantized with dither where the DAC takes less than 32 bits.
struct Quantizer {
    bits: u16,
    noise: u64,
}

impl Quantizer {
    fn run(&mut self, x: &[Vec<f64>; 2], out: &mut Vec<u8>) {
        let full = (1u64 << (self.bits - 1)) as f64;
        let from = out.len();
        out.resize(from + x[0].len() * 8, 0);
        let frames = out[from..].chunks_exact_mut(8).zip(x[0].iter().zip(&x[1]));
        if self.bits == 32 {
            for (out, (l, r)) in frames {
                // Stops at the largest value by itself
                out[..4].copy_from_slice(&((l * full).round() as i32).to_le_bytes());
                out[4..].copy_from_slice(&((r * full).round() as i32).to_le_bytes());
            }
            return;
        }
        let shift = 32 - self.bits as u32;
        for (out, (l, r)) in frames {
            for (out, x) in out.chunks_exact_mut(4).zip([l, r]) {
                // Two even distributions make a triangle of 2 steps
                self.noise = self.noise.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                let n = (self.noise >> 32) as u32;
                let v = x * full + ((n >> 16) as f64 - (n & 0xFFFF) as f64) / 65536.0;
                let v = v.round().clamp(-full, full - 1.0) as i32;
                out.copy_from_slice(&(v << shift).to_le_bytes());
            }
        }
    }
}

/// What a channel's thread works on. The buffers go back and forth, so that nothing has to be allocated.
#[derive(Default)]
struct Work {
    x: Vec<f64>,
    bits: Vec<u32>,
    busy: Duration,
}

struct Channel {
    to: Option<SyncSender<Work>>,
    from: Receiver<Work>,
    thread: Option<JoinHandle<()>>,
}

impl Channel {
    /// Both channels have a processor core each, which they share only with the network and the DAC.
    fn start(index: usize, kind: Kind, target: &Target) -> Self {
        let (to, jobs) = sync_channel::<Work>(4);
        let (done, from) = sync_channel::<Work>(4);
        let (multiple, cross) = (target.multiple(), target.cross);
        let run = move || {
            crate::system::use_core(2 + index);
            let mut second = Second::new(cross);
            let mut modulator = Modulator::new(kind, multiple, 0x524F_4F4E_4100 + index as u64);
            let width = (multiple / BEFORE_BITS) as usize;
            let mut samples = Vec::new();
            for mut w in jobs {
                let began = Instant::now();
                second.run(&w.x, &mut samples);
                let whole = samples.len() / (32 / width) * (32 / width);
                w.bits.clear();
                modulator.run(&samples[..whole], width, &mut w.bits);
                samples.drain(..whole);
                w.busy = began.elapsed();
                if done.send(w).is_err() {
                    break;
                }
            }
        };
        let thread = std::thread::Builder::new().name(format!("dsd-{index}")).spawn(run).expect("threads can be started");
        Self { to: Some(to), from, thread: Some(thread) }
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.to = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

enum Last {
    Pcm(Quantizer),
    Dsd { channels: [Channel; 2], waiting: usize, spare: Vec<Work>, left: [Vec<u32>; 2] },
}

/// All steps from the samples of the source to the bytes for the DAC.
pub struct Chain {
    first: Upsampler,
    last: Last,
    limit: f64,
    x: [Vec<f64>; 2],
    /// What the modulators got lately.
    lately: Option<cut::Lately>,
    /// Peaks that were above what fits.
    pub limited: u64,
    /// Time that was spent on the first step, and by the slower channel on the rest.
    pub busy: [Duration; 2],
}

impl Chain {
    pub fn new(target: &Target) -> Self {
        let last = match target.kind {
            None => Last::Pcm(Quantizer { bits: target.bits, noise: 1 }),
            Some(kind) => Last::Dsd {
                channels: [0, 1].map(|i| Channel::start(i, kind, target)),
                waiting: 0,
                spare: Vec::new(),
                left: Default::default(),
            },
        };
        Self {
            first: Upsampler::new(filter::design(target.filter, target.ratio as usize)),
            last,
            limit: if target.kind.is_some() { KNEE } else { 1.0 },
            x: Default::default(),
            lately: target.kind.map(|_| Default::default()),
            limited: 0,
            busy: [Duration::ZERO; 2],
        }
    }

    /// Adds finished audio to `out`. The channels work on a block while the next one is prepared, so
    /// it comes a little later; `all` waits for it.
    pub fn run(&mut self, x: [&[f64]; 2], out: &mut Vec<u8>, all: bool) {
        let began = Instant::now();
        self.first.run(x, &mut self.x);
        self.limited += self.x.iter().flatten().filter(|v| v.abs() > self.limit).count() as u64;
        match &mut self.last {
            Last::Pcm(q) => {
                q.run(&self.x, out);
                self.busy[0] += began.elapsed();
            }
            Last::Dsd { channels, waiting, spare, left } => {
                self.busy[0] += began.elapsed();
                if !self.x[0].is_empty() {
                    if let Some(l) = &mut self.lately {
                        l.add(&self.x);
                    }
                    for (c, x) in channels.iter().zip(&mut self.x) {
                        let mut w = spare.pop().unwrap_or_default();
                        std::mem::swap(&mut w.x, x);
                        c.to.as_ref().expect("open until it is dropped").send(w).expect("the thread runs");
                    }
                    *waiting += 1;
                }
                while *waiting > if all { 0 } else { 1 } {
                    let mut busy = Duration::ZERO;
                    for (c, left) in channels.iter().zip(left.iter_mut()) {
                        let w = c.from.recv().expect("the thread runs");
                        left.extend_from_slice(&w.bits);
                        busy = busy.max(w.busy);
                        spare.push(w);
                    }
                    self.busy[1] += busy;
                    *waiting -= 1;
                }
                for (l, r) in left[0].iter().zip(&left[1]) {
                    out.extend_from_slice(&l.to_be_bytes());
                    out.extend_from_slice(&r.to_be_bytes());
                }
                left.iter_mut().for_each(|l| l.clear());
            }
        }
        self.x.iter_mut().for_each(|x| x.clear());
    }
}

/// Finished audio on its way to the DAC.
struct Ready {
    bytes: VecDeque<u8>,
    /// Frames that were taken.
    taken: u64,
    /// Nothing follows any more.
    complete: bool,
    /// For PCM.
    fade: Fade,
    /// For DSD.
    cut: cut::Cut,
}

/// What the web page shows.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub dsd: bool,
    pub rate: u32,
    pub filter: Filter,
    pub modulator: Option<Kind>,
    /// Part of the time that the busiest thread works.
    pub load: f32,
    pub limited: u64,
    pub too_slow: bool,
}

/// Upsampling of one stream.
pub struct Converter {
    pub id: u64,
    pub target: Target,
    source: Format,
    /// Where in the stream this began.
    origin: AtomicU64,
    ready_ms: u64,
    ready: Mutex<Ready>,
    stop: AtomicBool,
    load: AtomicU32,
    limited: AtomicU64,
    too_slow: AtomicBool,
}

static NEXT: AtomicU64 = AtomicU64::new(1);

impl Converter {
    fn new(target: Target, source: Format, ready_ms: u64) -> Self {
        let bytes = VecDeque::with_capacity((target.format.frame_rate() as u64 * (READY_MS + 150) / 1000) as usize * 8);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            target,
            source,
            origin: AtomicU64::new(0),
            ready_ms,
            ready: Mutex::new(Ready { bytes, taken: 0, complete: false, fade: Fade::new(&target.format), cut: Default::default() }),
            stop: AtomicBool::new(false),
            load: AtomicU32::new(0),
            limited: AtomicU64::new(0),
            too_slow: AtomicBool::new(false),
        }
    }

    pub fn status(&self) -> Status {
        Status {
            dsd: self.target.kind.is_some(),
            rate: self.target.format.rate,
            filter: self.target.filter,
            modulator: self.target.kind,
            load: self.load.load(Ordering::Relaxed) as f32 / 1000.0,
            limited: self.limited.load(Ordering::Relaxed),
            too_slow: self.too_slow.load(Ordering::Relaxed),
        }
    }

    fn frames(&self, ms: u64) -> u64 {
        self.target.format.frame_rate() as u64 * ms / 1000
    }

    /// Fills `out` for the DAC like `Stream::pull`. Returns the frames of audio in it, and the frames that
    /// were taken before. In a pause this is less than asked for as soon as it is silent.
    pub fn pull(&self, stream: &mut Stream, out: &mut [u8]) -> (u64, u64) {
        const FRAME: usize = 8;
        let whole = (out.len() / FRAME) as u64;
        let mut r = locked(&self.ready);
        let there = r.bytes.len() / FRAME;
        let before = r.taken;
        let begin = there as u64 >= self.frames(self.ready_ms * 3 / 5) || r.complete;
        let mut n = 0;
        let paused = stream.paused;
        if stream.may_play(begin) || paused && stream.is_sounding() {
            let want = if self.target.kind.is_some() {
                let (taken, patience) = (r.taken, self.frames(cut::PATIENCE_MS));
                r.cut.allows(taken, whole, paused, patience)
            } else if paused {
                r.fade.left(whole)
            } else {
                whole
            } as usize;
            n = want.min(there);
            let (a, b) = r.bytes.as_slices();
            let k = a.len().min(n * FRAME);
            out[..k].copy_from_slice(&a[..k]);
            out[k..n * FRAME].copy_from_slice(&b[..n * FRAME - k]);
            r.bytes.drain(..n * FRAME);
            r.taken += n as u64;
            if self.target.kind.is_none() {
                r.fade.run(&mut out[..n * FRAME], Encoding::S32Le, paused);
            }
            if n < want && paused {
                r.fade.jump(true);
                r.cut = cut::Cut::hard(r.taken);
            } else if n < want {
                if !r.complete && stream.buffered() > self.source.rate as u64 / 20 {
                    self.too_slow.store(true, Ordering::Relaxed);
                }
                stream.ran_out(r.complete);
            }
        }
        out[n * FRAME..].fill(self.target.format.encoding.silence());
        (n as u64, before)
    }

    /// The position in the source that belongs to a number of finished frames.
    pub fn source_position(&self, frames: u64) -> u64 {
        let since = (frames as u128 * self.source.rate as u128).div_ceil(self.target.format.frame_rate() as u128) as u64;
        self.origin.load(Ordering::Relaxed) + since
    }

    fn finished_position(&self, frames: u64) -> u64 {
        (frames as u128 * self.target.format.frame_rate() as u128 / self.source.rate as u128) as u64
    }
}

/// Belongs to the stream. The threads end when it is dropped.
pub struct Handle(pub Arc<Converter>);

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::SeqCst);
    }
}

impl App {
    /// What becomes of a source: how the DAC gets it, and the upsampling if there is any. `held_ms` is
    /// how much audio the sender keeps here at most.
    pub fn choose(self: &Arc<Self>, from: Origin, source: &Format, bits: u16, held_ms: Option<u32>) -> Result<(Plan, Option<Handle>), &'static str> {
        let settings = locked(&self.settings).clone();
        let device = locked(&self.device).clone().ok_or("no_device")?;
        // Spotify has its own switch
        let wanted = from != Origin::Spotify || settings.spotify.upsampling;
        let chosen = if wanted { target(&settings, &device, locked(&self.speeds).as_ref(), source) } else { None };
        let Some((mut target, plan)) = chosen else {
            return Ok((device.plan(source, bits, settings.dsd).ok_or("format")?, None));
        };
        let mut ready_ms = READY_MS;
        let spare = held_ms.map_or(u32::MAX, |h| h.saturating_sub(settings.usb_buffer_ms));
        if spare < delay_ms(&settings.upsampling) {
            // A live source. A long filter would wait for audio that is never sent
            if target.filter.delay_ms() > spare / 4 {
                target.filter = Filter::PreciseLinear;
            }
            ready_ms = (spare as u64 / 2).clamp(READY_LIVE_MS, READY_MS);
        }
        let converter = Arc::new(Converter::new(target, *source, ready_ms));
        let (app, c) = (self.clone(), converter.clone());
        let started = std::thread::Builder::new().name("upsampling".into()).spawn(move || convert(app, c));
        if let Err(e) = started {
            log!("upsampling: {e}");
            return Ok((device.plan(source, bits, settings.dsd).ok_or("format")?, None));
        }
        log!("upsampling: {} Hz to {} Hz {}, {:?}{}", source.rate, target.format.rate, if target.kind.is_some() { "DSD" } else { "PCM" }, target.filter, target.kind.map_or(String::new(), |k| format!(", {k:?}")));
        Ok((plan, Some(Handle(converter))))
    }

    /// Lets changed settings count for what plays now, from the place that is heard.
    pub fn upsampling_changed(self: &Arc<Self>) {
        let Some((from, id, source, bits)) = locked(&self.stream).as_ref().map(|a| (a.from, a.stream.id, a.stream.format, a.bits)) else { return };
        let held = (from == Origin::Bridge).then(|| self.transport().buffer_ms);
        let Ok((plan, upsampling)) = self.choose(from, &source, bits, held) else { return };
        let mut s = locked(&self.stream);
        let Some(a) = s.as_mut().filter(|a| (a.from, a.stream.id) == (from, id)) else { return };
        if upsampling.is_none() && a.upsampling.is_none() {
            return;
        }
        let heard = a.stream.played;
        if a.stream.rewind(heard) {
            if let Some(u) = &upsampling {
                u.0.origin.store(heard, Ordering::Relaxed);
            }
            (a.plan, a.upsampling, a.silence) = (plan, upsampling, 0);
            a.restart = true;
        }
    }
}

/// Little-endian samples as numbers from -1 to 1.
fn read(bytes: &[u8], encoding: Encoding, out: &mut [Vec<f64>; 2], gain: (f64, f64)) {
    let size = encoding.sample_bytes();
    let count = (bytes.len() / (2 * size)).max(1) as f64;
    out.iter_mut().for_each(|o| o.clear());
    for (i, f) in bytes.chunks_exact(2 * size).enumerate() {
        let g = gain.0 + (gain.1 - gain.0) * (i + 1) as f64 / count;
        for (s, out) in f.chunks_exact(size).zip(out.iter_mut()) {
            let mut b = [0; 4];
            b[4 - size..].copy_from_slice(s);
            out.push(i32::from_le_bytes(b) as f64 * g / 2_147_483_648.0);
        }
    }
}

/// Prepares the ends of a pause, if one was asked for. `false` if the stream is gone.
fn serve_cut(app: &App, c: &Converter, chain: &Chain) -> bool {
    let belongs = |a: &crate::Active| a.upsampling.as_ref().is_some_and(|u| u.0.id == c.id);
    // It goes from one to the other, never back
    if !locked(&app.stream).as_ref().is_some_and(belongs) && !locked(&app.leaving).as_ref().is_some_and(belongs) {
        return false;
    }
    if let Some(l) = &chain.lately {
        cut::serve(c, l);
    }
    true
}

/// The thread of one stream: takes from the stream, and fills what is ready for the DAC.
fn convert(app: Arc<App>, c: Arc<Converter>) {
    crate::system::prefer();
    let mut chain = Chain::new(&c.target);
    let level = 10f64.powf(c.target.headroom_db as f64 / 20.0);
    let block = (c.source.rate * BLOCK_MS / 1000) as usize;
    let (mut bytes, mut x, mut out) = (Vec::new(), <[Vec<f64>; 2]>::default(), Vec::new());
    let mut gain: Option<f64> = None;
    let (mut taken, mut made, mut sealed) = (0u64, 0u64, false);
    let mut measured = (Instant::now(), 0u64, [Duration::ZERO; 2]);
    let mut last = false;
    while !c.stop.load(Ordering::SeqCst) {
        let left = (locked(&c.ready).bytes.len() / 8) as u64;
        if !serve_cut(&app, &c, &chain) || last && left == 0 {
            break;
        }
        if last || left >= c.frames(c.ready_ms) {
            std::thread::sleep(Duration::from_millis(3));
            continue;
        }
        let (got, now) = {
            let mut s = locked(&app.stream);
            let Some(a) = s.as_mut().filter(|a| a.upsampling.as_ref().is_some_and(|u| u.0.id == c.id)) else {
                drop(s);
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            bytes.resize(block * c.source.frame_bytes(), 0);
            let got = a.stream.take(&mut bytes);
            // Only when nothing more came in time is this the end
            if got == 0 && !sealed && left < c.frames(LAST_MS.min(c.ready_ms / 2)) {
                sealed = a.stream.seal();
            }
            (got as usize, app.volume_of(a.from).load(Ordering::Relaxed) as f64 / FULL as f64 * level)
        };
        out.clear();
        if sealed {
            // Silence pushes out what the filter still holds
            let total = c.finished_position(taken);
            x.iter_mut().for_each(|x| {
                x.clear();
                x.resize(block, 0.0);
            });
            chain.run([&x[0], &x[1]], &mut out, true);
            out.truncate((total - made) as usize * 8);
            last = made + (out.len() / 8) as u64 == total;
        } else if got == 0 {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        } else {
            read(&bytes[..got * c.source.frame_bytes()], c.source.encoding, &mut x, (gain.unwrap_or(now), now));
            gain = Some(now);
            taken += got as u64;
            chain.run([&x[0], &x[1]], &mut out, false);
        }
        made += (out.len() / 8) as u64;
        {
            let mut r = locked(&c.ready);
            r.bytes.extend(&out);
            r.complete = last;
        }
        c.limited.store(chain.limited, Ordering::Relaxed);
        if measured.0.elapsed() > Duration::from_secs(1) || last {
            let audio = (taken - measured.1) as f64 / c.source.rate as f64;
            let busy = [0, 1].map(|i| (chain.busy[i] - measured.2[i]).as_secs_f64()).into_iter().fold(0.0, f64::max);
            if audio > 0.5 {
                c.load.store((busy / audio * 1000.0) as u32, Ordering::Relaxed);
            }
            measured = (Instant::now(), taken, chain.busy);
        }
    }
}

#[cfg(test)]
mod tests {
    use rustfft::num_complex::Complex;
    use rustfft::FftPlanner;

    use super::*;

    /// For a source of 44.1 or 48 kHz.
    fn target_of(filter: Filter, kind: Option<Kind>, rate: u32, cross: bool) -> Target {
        let encoding = if kind.is_some() { Encoding::DsdU32Be } else { Encoding::S32Le };
        Target { filter, ratio: 8, format: Format { encoding, rate, channels: 2 }, kind, bits: 32, cross, headroom_db: 0.0 }
    }

    /// For a source of 88.2 or 96 kHz.
    fn target_of_double(filter: Filter, kind: Option<Kind>, rate: u32, cross: bool) -> Target {
        Target { ratio: 4, ..target_of(filter, kind, rate, cross) }
    }

    /// The left channel after all steps, as numbers, as long as the source.
    fn render(target: &Target, x: &[f64]) -> Vec<f64> {
        let mut chain = Chain::new(target);
        let mut out = Vec::new();
        let zeros = vec![0.0; 441];
        for part in x.chunks(441) {
            chain.run([part, part], &mut out, false);
        }
        // What the filters still hold
        for _ in 0..90 {
            chain.run([&zeros, &zeros], &mut out, true);
        }
        let source = if target.format.rate % 44_100 == 0 && !target.cross { 44_100 } else { 48_000 } * 8 / target.ratio as usize;
        out.truncate(x.len() * target.format.frame_rate() as usize / source * 8);
        let left = out.chunks_exact(8).map(|f| u32::from_be_bytes([f[0], f[1], f[2], f[3]]));
        if target.kind.is_some() {
            left.flat_map(|w| (0..32).map(move |i| if w >> (31 - i) & 1 == 1 { 1.0 } else { -1.0 })).collect()
        } else {
            left.map(|w| w.swap_bytes() as i32 as f64 / 2_147_483_648.0).collect()
        }
    }

    /// Tone and everything else from 20 Hz to `top`, in dB of full scale, from the middle of the audio.
    fn analyse(y: &[f64], rate: f64, tone: f64, top: f64) -> (f64, f64) {
        let n = 1usize << (y.len() * 3 / 4).ilog2();
        let from = (y.len() - n) / 2;
        // A Kaiser window whose side lobes are 220 dB down
        let window: Vec<f64> = (0..n).map(|i| filter::bessel_i0(30.0 * (1.0 - (2.0 * i as f64 / n as f64 - 1.0).powi(2)).sqrt())).collect();
        let power: f64 = window.iter().map(|w| w * w).sum();
        let mut b: Vec<Complex<f64>> = window.iter().zip(&y[from..]).map(|(w, y)| Complex::new(y * w, 0.0)).collect();
        FftPlanner::new().plan_fft_forward(n).process(&mut b);
        let bin = |f: f64| f * n as f64 / rate;
        let (mut signal, mut rest) = (0.0, 0.0);
        for i in bin(20.0).ceil().max(11.0) as usize..(bin(top) as usize).min(n / 2) {
            let p = b[i].norm_sqr() * 4.0 / (power * n as f64);
            if (i as f64 - bin(tone)).abs() <= 11.0 { signal += p } else { rest += p }
        }
        (10.0 * signal.log10(), 10.0 * rest.max(1e-30).log10())
    }

    fn tone(rate: f64, f: f64, level: f64, seconds: f64) -> Vec<f64> {
        (0..(rate * seconds) as usize).map(|i| level * (std::f64::consts::TAU * f * i as f64 / rate).sin()).collect()
    }

    #[test]
    fn dsd_has_the_level_of_the_source_and_little_noise() {
        let x = tone(44_100.0, 1000.0, 0.5, 0.25);
        for (kind, multiple, noise) in [(Kind::Sdm5, 64, -120.0), (Kind::Sdm7, 64, -138.0), (Kind::Ec5, 64, -138.0), (Kind::Ec7, 64, -150.0), (Kind::Sdm7, 256, -170.0)] {
            let rate = 44_100 * multiple;
            let y = render(&target_of(Filter::PreciseLinear, Some(kind), rate, false), &x);
            let (level, rest) = analyse(&y, rate as f64, 1000.0, 20_000.0);
            let scale = if matches!(kind, Kind::Sdm5 | Kind::Ec5) { 0.5f64 } else { 0.48 };
            assert!((level - 20.0 * (0.5 * scale).log10()).abs() < 0.02, "{kind:?} {multiple}: {level}");
            assert!(rest < noise, "{kind:?} {multiple}: {rest}");
        }
    }

    #[test]
    fn both_families_of_rates_work() {
        let x = tone(48_000.0, 1000.0, 0.5, 0.25);
        for (rate, cross) in [(3_072_000, false), (2_822_400, true)] {
            let y = render(&target_of(Filter::PreciseLinear, Some(Kind::Sdm7), rate, cross), &x);
            let (level, rest) = analyse(&y, rate as f64, 1000.0, 20_000.0);
            assert!((level - 20.0 * 0.24f64.log10()).abs() < 0.02 && rest < -138.0, "{rate}: {level} {rest}");
        }
    }

    #[test]
    fn twice_the_rate_keeps_what_is_above_20_khz() {
        for (rate, cross, base) in [(11_289_600, false, 88_200.0), (12_288_000, false, 96_000.0), (11_289_600, true, 96_000.0)] {
            let t = target_of_double(Filter::PreciseLinear, Some(Kind::Sdm7), rate, cross);
            for f in [1000.0, 35_000.0] {
                let (level, rest) = analyse(&render(&t, &tone(base, f, 0.5, 0.25)), rate as f64, f, 40_000.0);
                assert!((level - 20.0 * 0.24f64.log10()).abs() < 0.02 && rest < -125.0, "{base} to {rate}, {f} Hz: {level} {rest}");
            }
        }
        for filter in Filter::ALL {
            let y = render(&target_of_double(filter, None, 384_000, false), &tone(96_000.0, 35_000.0, 0.5, 1.5));
            let (level, rest) = analyse(&y, 384_000.0, 35_000.0, 185_000.0);
            let below = if matches!(filter, Filter::SmoothLinear | Filter::SmoothMin) { -75.0 } else { -140.0 };
            assert!((level + 6.0206).abs() < 0.01 && rest < below, "{filter:?}: {level} {rest}");
        }
    }

    #[test]
    fn every_sample_keeps_its_place() {
        for filter in Filter::ALL {
            let mut x = vec![0.0; 3000];
            x[1000] = 0.5;
            let y = render(&target_of(filter, None, 352_800, false), &x);
            let at = (0..y.len()).max_by(|a, b| y[*a].total_cmp(&y[*b])).unwrap();
            let late = if matches!(filter, Filter::PreciseMin | Filter::SmoothMin) { 60 } else { 0 };
            assert!((8000..=8000 + late).contains(&at), "{filter:?}: {at}");
        }
    }

    #[test]
    fn a_dac_that_takes_less_gets_the_next_lower_rate() {
        use SampleFormat::*;
        let mut d = Device {
            card: 0,
            node: String::new(),
            name: String::new(),
            usb_id: String::new(),
            firmware: String::new(),
            formats: vec![(S32Le, vec![44_100, 48_000, 88_200, 96_000, 176_400, 192_000]), (DsdU32Be, vec![88_200, 176_400, 352_800, 96_000])],
        };
        let mut s = Settings::default();
        let source = |rate| Format { encoding: Encoding::S32Le, rate, channels: 2 };
        assert_eq!(target(&s, &d, None, &source(44_100)), None);
        s.upsampling.mode = Mode::Pcm;
        let rate = |s: &Settings, d: &Device, from| target(s, d, None, &source(from)).map(|t| (t.0.format.rate, t.0.cross));
        assert_eq!((rate(&s, &d, 44_100), rate(&s, &d, 48_000)), (Some((176_400, false)), Some((192_000, false))));
        let ratio = |s: &Settings, from| target(s, &d, None, &source(from)).map(|t| (t.0.format.rate, t.0.ratio, t.0.cross));
        assert_eq!((ratio(&s, 88_200), ratio(&s, 96_000)), (Some((176_400, 2, false)), Some((192_000, 2, false))));
        assert_eq!((ratio(&s, 176_400), ratio(&s, 192_000), ratio(&s, 32_000)), (None, None, None));
        // Nothing to do if the source has this rate already
        s.upsampling.pcm = 2;
        assert_eq!((ratio(&s, 48_000), ratio(&s, 88_200), ratio(&s, 96_000)), (Some((96_000, 2, false)), None, None));
        s.upsampling.pcm = 8;
        s.upsampling.mode = Mode::Dsd;
        s.upsampling.dsd = 512;
        assert_eq!((rate(&s, &d, 44_100), rate(&s, &d, 48_000)), (Some((11_289_600, false)), Some((11_289_600, true))));
        assert_eq!((ratio(&s, 88_200), ratio(&s, 96_000)), (Some((11_289_600, 4, false)), Some((11_289_600, 4, true))));
        s.upsampling.dsd = 64;
        assert_eq!(ratio(&s, 96_000), Some((3_072_000, 4, false)));
        assert_eq!(rate(&s, &d, 48_000), Some((3_072_000, false)));
        s.upsampling.family = Family::Cd;
        assert_eq!(rate(&s, &d, 48_000), Some((2_822_400, true)));
        let native = Format { encoding: Encoding::DsdU32Be, rate: 2_822_400, channels: 2 };
        assert_eq!(target(&s, &d, None, &native), None);
        d.formats.remove(1);
        s.dsd = crate::settings::DsdMode::Off;
        assert_eq!(rate(&s, &d, 44_100), None);
    }

    /// Prints the numbers for the documentation: `cargo test --release measure -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn measure() {
        // MEASURE=ec5 for one of them
        let only = std::env::var("MEASURE").unwrap_or_default();
        for kind in Kind::ALL.into_iter().filter(|k| format!("{k:?}").to_lowercase().contains(&only)) {
            for multiple in [64, 128, 256, 512] {
                let rate = 44_100 * multiple;
                let t = target_of(Filter::PreciseLinear, Some(kind), rate, false);
                let (s, n) = analyse(&render(&t, &tone(44_100.0, 1000.0, 0.5, 0.4)), rate as f64, 1000.0, 20_000.0);
                let (_, high) = analyse(&render(&t, &tone(44_100.0, 1000.0, 0.5, 0.4)), rate as f64, 1000.0, 50_000.0);
                let (_, quiet) = analyse(&render(&t, &tone(44_100.0, 1000.0, 0.0, 0.4)), rate as f64, 1000.0, 20_000.0);
                println!("{kind:?} DSD{multiple}: SNR {:.1} dB, to 50 kHz {:.1} dB, silence {quiet:.1} dBFS", s - n, s - high);
                // As loud as the modulators take it unbent, very quiet, and two tones at the upper end
                let snr = |level: f64| { let (s, n) = analyse(&render(&t, &tone(44_100.0, 1000.0, level, 0.4)), rate as f64, 1000.0, 20_000.0); s - n };
                let two: Vec<f64> = tone(44_100.0, 18_000.0, 0.3, 0.4).iter().zip(tone(44_100.0, 19_000.0, 0.3, 0.4)).map(|(a, b)| a + b).collect();
                let (_, between) = analyse(&render(&t, &two), rate as f64, 1000.0, 17_000.0);
                println!("{kind:?} DSD{multiple}: loud {:.1} dB, -80 dB tone {:.1} dB, two tones leave {between:.1} dBFS below 17 kHz", snr(0.64), snr(0.0001));
            }
        }
        for filter in Filter::ALL {
            let y = render(&target_of(filter, None, 352_800, false), &tone(44_100.0, 19_000.0, 0.5, 2.0));
            let (s, n) = analyse(&y, 352_800.0, 19_000.0, 170_000.0);
            println!("{filter:?}: 19 kHz at {:.4} dB, images and noise {:.1} dB lower", s + 6.0206, s - n);
        }
    }
}
