//! Makes upsampled DSD silent for a pause, and lets it come back, without a click. Bits cannot be
//! scaled, so a short piece is made again from the samples before the modulator, and it takes the
//! place of the finished one. All other bits stay as they are.

use std::collections::VecDeque;

use super::filter::Second;
use super::modulator::{Kind, Modulator};
use super::{Converter, Target, BEFORE_BITS};
use crate::locked;
use crate::stream::swell;

/// All pieces begin and end at a multiple of so many samples, which is a whole number of DSD frames.
const GRAIN: usize = 640;
/// 11 ms
const FADE: usize = 6 * GRAIN;
/// Before and after the fade there are two ways to say the same, the old bits and the new ones. The
/// best place to change over is somewhere in here.
const OVERLAP: usize = 2 * GRAIN;
const PIECE: usize = OVERLAP + FADE + OVERLAP;
/// For the modulator to get to the state that belongs to the music.
const WARM: usize = 4 * GRAIN;
/// More than what the filter before the modulator looks ahead.
const AHEAD: usize = 64;
const SILENCE: u32 = 0x6969_6969;
/// How many bits a sum of sums may last until it counts as much as a sum.
const REACH: f64 = 64.0;
const KEPT: usize = 176_400;
/// Time to make a piece before the DAC gets there.
const LEAD_MS: u64 = 60;
/// Then the cut comes without it.
pub const PATIENCE_MS: u64 = 220;

/// Samples of 8 times the source's rate, as they go to the modulators.
#[derive(Default)]
pub struct Lately {
    x: [VecDeque<f32>; 2],
    /// Place of the first one.
    first: usize,
}

impl Lately {
    pub fn add(&mut self, x: &[Vec<f64>; 2]) {
        for (held, x) in self.x.iter_mut().zip(x) {
            held.extend(x.iter().map(|v| *v as f32));
        }
        let old = self.x[0].len().saturating_sub(KEPT);
        self.x.iter_mut().for_each(|x| drop(x.drain(..old)));
        self.first += old;
    }

    /// Finished frames for the samples from `from` to `from + PIECE`, on the way to silence or back.
    /// `old` is what was there.
    fn piece(&self, t: &Target, from: usize, down: bool, old: &[u8]) -> Option<Vec<u8>> {
        let begin = from.checked_sub(WARM)?.checked_sub(self.first)?;
        let count_x = WARM + PIECE + AHEAD;
        if begin + count_x > self.x[0].len() {
            return None;
        }
        let width = (t.multiple() / BEFORE_BITS) as usize;
        // The simpler ones do this quickly. They have the same level
        let target_kind = t.kind?;
        let kind = match target_kind {
            Kind::Sdm5 | Kind::Ec5 => Kind::Sdm5,
            Kind::Sdm7 | Kind::Ec7 => Kind::Sdm7,
            Kind::Mash7 => Kind::Mash7,
            Kind::Cascade7 => Kind::Cascade7,
        };
        let delay_bits = if kind == target_kind { 0 } else { target_kind.delay_bits() };
        let (skipped, count, overlap) = (frames(t, WARM), frames(t, PIECE), frames(t, OVERLAP));
        let make = |c: usize| {
            let old = old.chunks_exact(8).map(|f| u32::from_be_bytes([f[4 * c], f[4 * c + 1], f[4 * c + 2], f[4 * c + 3]]));
            let quiet = std::iter::repeat_n(SILENCE, count);
            let old: Vec<u32> = if down { old.take(overlap).chain(quiet).take(count).collect() } else { quiet.take(overlap).chain(old.skip(overlap)).collect() };
            let mut x: Vec<f64> = (0..count_x)
                .map(|i| {
                    let up = match i.checked_sub(WARM + OVERLAP) {
                        None => 0.0,
                        Some(at) if at < FADE => swell(at as u64, FADE as u64),
                        Some(_) => 1.0,
                    };
                    self.x[c][begin + i] as f64 * if down { 1.0 - up } else { up }
                })
                .collect();
            let modulate = |x: &[f64]| -> Vec<u32> {
                let (mut samples, mut bits) = (Vec::new(), Vec::new());
                Second::new(t.cross).run(x, &mut samples);
                let word = 32 / width;
                Modulator::new(kind, t.multiple(), 0x524F_4F4E_4110 + c as u64).run(&samples[..samples.len() / word * word], width, &mut bits);
                if delay_bits > 0 {
                    // Align fast fade modulator with trellis / two-stage pipeline latency
                    let shift_words = delay_bits / 32;
                    let shift_rem = delay_bits % 32;
                    let fill = 0xAAAA_AAAAu32;
                    let orig = bits.clone();
                    for i in 0..bits.len() {
                        let hi = if i >= shift_words { orig[i - shift_words] } else { fill };
                        bits[i] = if shift_rem == 0 {
                            hi
                        } else {
                            let prev = if i > shift_words { orig[i - shift_words - 1] } else { fill };
                            (prev << (32 - shift_rem)) | (hi >> shift_rem)
                        };
                    }
                }
                bits[skipped..skipped + count].to_vec()
            };
            let ends = |new: &[u32]| (compare(&old[..overlap], &new[..overlap]), compare(&new[count - overlap..], &old[count - overlap..]));
            // At the best places a part of a bit is still missing or too much. A second try makes up for
            // it where nobody hears it, slowly before and during the fade
            let (first, last) = ends(&modulate(&x));
            let per_sample = (32 * frames(t, GRAIN)) as f64 / GRAIN as f64 * kind.scale() / 2.0;
            let mut add = |from: usize, len: usize, bits: f64| {
                x[from..from + len].iter_mut().enumerate().for_each(|(i, x)| {
                    let shape = 1.0 - (std::f64::consts::TAU * (i as f64 + 0.5) / len as f64).cos();
                    *x += bits / per_sample * shape / len as f64;
                });
            };
            add(GRAIN, WARM - GRAIN, first.1);
            add(WARM + OVERLAP, FADE, -last.1 - first.1);
            let mut new = modulate(&x);
            let (first, last) = (ends(&new).0.0, count - overlap + ends(&new).1.0);
            new[..first].copy_from_slice(&old[..first]);
            new[last..].copy_from_slice(&old[last..]);
            new
        };
        let words = std::thread::scope(|s| {
            let right = s.spawn(|| make(1));
            [make(0), right.join().expect("the calculation has no way to fail")]
        });
        let pairs = words[0].iter().zip(&words[1]);
        Some(pairs.flat_map(|(l, r)| [l.to_be_bytes(), r.to_be_bytes()].concat()).collect())
    }
}

/// Where to go from `a` to `b`, which say the same with other bits. Up to the right place both have
/// had the same sum, and the same sum of sums, apart from what differed before. So nothing is left over
/// that would be heard. Also gives by what part of a bit `b` has too little all the time.
fn compare(a: &[u32], b: &[u32]) -> (usize, f64) {
    let mut sums = Vec::with_capacity(a.len());
    let (mut sum, mut area) = (0.0, 0.0);
    for (a, b) in a.iter().zip(b) {
        // At the beginning of this word
        sums.push((sum, area));
        for i in (0..32).rev() {
            sum += (a >> i & 1) as f64 - (b >> i & 1) as f64;
            area += sum;
        }
    }
    let n = sums.len() as f64;
    let whole = area / (32.0 * n);
    for (i, s) in sums.iter_mut().enumerate() {
        s.0 -= whole;
        s.1 -= whole * 32.0 * i as f64;
    }
    let mean = sums.iter().map(|s| s.1).sum::<f64>() / n;
    let cost = |s: &(f64, f64)| s.0.powi(2) + ((s.1 - mean) / REACH).powi(2);
    let best = (0..sums.len()).min_by(|x, y| cost(&sums[*x]).total_cmp(&cost(&sums[*y]))).unwrap_or(0);
    (best, whole - whole.round())
}

/// DSD frames for a number of samples, which is a multiple of `GRAIN`.
fn frames(t: &Target, samples: usize) -> usize {
    let width = (t.multiple() / BEFORE_BITS) as usize;
    let per_grain = if t.cross { GRAIN / 40 * 147 } else { GRAIN * 4 } * width / 32;
    samples / GRAIN * per_grain
}

/// Where the DAC's thread and the thread that makes the pieces agree on a pause.
#[derive(Default)]
pub struct Cut {
    /// Frames that were played since a pause was asked for.
    asked: Option<u64>,
    /// Up to this frame it plays, then it is silent.
    at: Option<u64>,
    /// What follows comes back softly.
    joined: bool,
    /// Pieces that came too late.
    missed: u64,
    /// Frames of silence after the end of the pause.
    waited: u64,
}

impl Cut {
    pub fn hard(at: u64) -> Self {
        Self { at: Some(at), waited: u64::MAX / 2, ..Self::default() }
    }

    /// How many of `want` frames the DAC may get.
    pub fn allows(&mut self, taken: u64, want: u64, paused: bool, patience: u64) -> u64 {
        let Some(at) = self.at else {
            if !paused {
                self.asked = None;
                return want;
            }
            let since = self.asked.get_or_insert(0);
            *since += want;
            if *since <= patience {
                return want;
            }
            *self = Self::hard(taken);
            return 0;
        };
        if taken < at {
            return want.min(at - taken);
        }
        if !paused {
            self.waited += want;
            if self.joined || self.waited > patience {
                *self = Self::default();
                return want;
            }
        }
        0
    }
}

/// Makes the piece that is needed now, if there is one.
pub fn serve(c: &Converter, lately: &Lately) {
    let whole = frames(&c.target, PIECE) as u64;
    let grain = frames(&c.target, GRAIN) as u64;
    let (down, from, old) = {
        let r = locked(&c.ready);
        let end = r.taken + (r.bytes.len() / 8) as u64;
        let (down, from) = match (r.cut.at, r.cut.asked) {
            (None, Some(_)) => {
                let Some(latest) = end.checked_sub(whole) else { return };
                let from = (r.taken + c.frames(LEAD_MS * (1 + r.cut.missed))).min(latest) / grain * grain;
                if from < r.taken + c.frames(LEAD_MS / 4) {
                    return;
                }
                (true, from)
            }
            (Some(at), _) if !r.cut.joined && at % grain == 0 && at + whole <= end => (false, at),
            _ => return,
        };
        let skip = (from - r.taken) as usize * 8;
        (down, from, r.bytes.range(skip..skip + whole as usize * 8).copied().collect::<Vec<u8>>())
    };
    let Some(piece) = lately.piece(&c.target, (from / grain) as usize * GRAIN, down, &old) else { return };
    let mut r = locked(&c.ready);
    // The DAC may have got there already, or the pause may be over
    let still = if down { r.cut.asked.is_some() && r.cut.at.is_none() } else { r.cut.at == Some(from) && !r.cut.joined };
    let Some(skip) = from.checked_sub(r.taken).filter(|_| still) else {
        r.cut.missed += down as u64;
        return;
    };
    r.bytes.iter_mut().skip(skip as usize * 8).zip(piece).for_each(|(b, p)| *b = p);
    if down {
        r.cut.at = Some(from + whole);
    } else {
        r.cut.joined = true;
    }
}

#[cfg(test)]
mod tests {
    use rustfft::{num_complex::Complex, FftPlanner};

    use super::super::filter::Filter;
    use super::super::Chain;
    use super::*;
    use crate::stream::{Encoding, Format, Stream};

    /// Energy from 4 to 20 kHz of the left channel, in dB; a tone below that leaves it empty.
    fn click(bytes: &[u8], rate: f64) -> f64 {
        let bits: Vec<f64> = bytes.chunks_exact(8).flat_map(|f| (0..32).map(|i| if f[i / 8] >> (7 - i % 8) & 1 == 1 { 1.0 } else { -1.0 })).collect();
        let n = bits.len().next_power_of_two() / 2;
        let from = (bits.len() - n) / 2;
        let mut b: Vec<Complex<f64>> = (0..n).map(|i| Complex::new(bits[from + i] * (std::f64::consts::PI * i as f64 / n as f64).sin().powi(4), 0.0)).collect();
        FftPlanner::new().plan_fft_forward(n).process(&mut b);
        let bin = |f: f64| (f * n as f64 / rate) as usize;
        10.0 * (b[bin(4000.0)..bin(20_000.0)].iter().map(|v| v.norm_sqr()).sum::<f64>() / n as f64 / rate).log10()
    }

    /// Plays a tone, with a pause of 60 ms in the middle, and gives what the DAC gets.
    fn play(kind: Kind, multiple: u32, cross: bool, pause: bool, soft: bool) -> (Vec<u8>, u64) {
        let source = if cross { 48_000 } else { 44_100 };
        let format = Format { encoding: Encoding::DsdU32Be, rate: 44_100 * multiple, channels: 2 };
        let t = Target { filter: Filter::RooGaussPro, ratio: 8, format, kind: Some(kind), bits: 32, cross, headroom_db: 0.0 };
        let from = Format { encoding: Encoding::S32Le, rate: source, channels: 2 };
        let c = Converter::new(t, from);
        let mut chain = Chain::new(&t);
        let mut s = Stream::new(1, from, 1000, 1);
        s.insert(0, &[0; 80]);
        let period = format.frame_rate() as usize / 200;
        let (mut out, mut silent, mut at) = (Vec::new(), 0, 0u64);
        for step in 0..150 {
            while locked(&c.ready).bytes.len() < period * 8 * 40 {
                let x: Vec<f64> = (0..441).map(|_| { at += 1; 0.5 * (std::f64::consts::TAU * 400.0 * at as f64 / source as f64).cos() }).collect();
                let mut made = Vec::new();
                chain.run([&x, &x], &mut made, false);
                locked(&c.ready).bytes.extend(made);
            }
            s.paused = pause && (60..80).contains(&step);
            if soft {
                serve(&c, chain.lately.as_ref().unwrap());
            } else if s.paused && step == 60 {
                let mut r = locked(&c.ready);
                r.cut = Cut::hard(r.taken);
            }
            let mut part = vec![0; period * 8];
            silent += period as u64 - c.pull(&mut s, &mut part).0;
            out.extend(part);
        }
        (out, silent)
    }

    #[test]
    fn upsampled_dsd_pauses_without_a_click() {
        for (kind, multiple, cross) in [
            (Kind::Sdm5, 64, false),
            (Kind::Ec7, 64, false),
            (Kind::Sdm7, 256, false),
            (Kind::Ec5, 128, true),
            (Kind::Mash7, 64, false),
            (Kind::Cascade7, 64, false),
        ] {
            let rate = 44_100.0 * multiple as f64;
            let whole = click(&play(kind, multiple, cross, false, true).0, rate);
            let hard = click(&play(kind, multiple, cross, true, false).0, rate);
            let (bytes, silent) = play(kind, multiple, cross, true, true);
            let soft = click(&bytes, rate);
            println!("{kind:?} {multiple} {cross}: untouched {whole:.1} dB, cut {hard:.1} dB, soft {soft:.1} dB, silent {:.1} ms", silent as f64 * 32000.0 / rate);
            assert!(soft < hard - 45.0, "{kind:?} {multiple} {cross}: {hard} {soft}");
        }
    }
}
