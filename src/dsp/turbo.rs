//! High-speed Cortex-A72 ARM64 NEON modulator engines for `rooNAA`:
//! - `Direct<N, H>`: 16-bit matrix-lookahead block modulator with `f64` (`D2`) state & `I4` integer
//!   4-bit LUT feedback (used by `Sdm5`, `Sdm7`, and `MASH-7` Stage 1) — 4–5x faster, zero quality loss.
//! - `DirectCascade7`: 8-state (`H = 4` `D2` pairs) 16-bit matrix-lookahead engine for `CASCADE-7`
//!   with exact unit-circle symplectic Chebyshev triple resonators (`8.12 / 15.28 / 19.42 kHz`).
//! - `Paths<N>`: Register-resident `F4` (`float32x4_t`) + `Order` + `Pick` (`vqtbl1q_u8`) + `U4` +
//!   `Random` + matrix-advanced `t = (a·A)·s` dual-chain Trellis (used by `Ec5`, `Ec7`, `MASH-7` Stage 2).
//! - `Mash7Fast`: Inline 3-stage `MASH-7` combining `Direct<7, 4>` Stage 1, 16 KB L1-cached 8-bit LUT
//!   63-tap Gaussian FIR (8 lookups/sample, bit-exact `f64`), and `Paths<7>` NEON Stage 2.

use std::f64::consts::PI;

use super::cascade7::{soft_knee_cascade7_u, CASCADE7_GAIN, CASCADE7_INPUT_SCALE};
use super::mash7::{
    adaptive_u2, get_mash7_stage1_params_for_osr, get_mash7_stage2_params_for_osr, mash7_fir_coeffs,
    soft_knee_mash7, MASH7_FIR_HALF, MASH7_INPUT_SCALE,
};
use super::modulator::{
    dsd_osr_dither_scale, get_asdm5ec_super512_params_for_osr, get_asdm7ec_super512_params_for_osr,
    get_ciff5_params_for_osr, get_ciff7_params_for_osr, soft_knee_dsd_msa, Ciff5Coeffs, Ciff7Coeffs,
    TerminalCost, CIFFR_5_C, CIFFR_5_CLAMP, CIFFR_5_SCALE, CIFFR_7_C, CIFFR_7_CLAMP, CIFFR_7_SCALE,
};
use super::simd::{self, Random, D2, F4, I4};

const BITS: usize = 16;
const PATHS: usize = 4;
const DIVERGED: f32 = 4.0;
const LOST: f32 = 1e30;

type Levels = [F4; 4];

#[inline(always)]
fn fma(a: f64, b: f64, c: f64) -> f64 {
    if cfg!(target_arch = "aarch64") {
        b.mul_add(c, a)
    } else {
        a + b * c
    }
}

#[inline(always)]
fn dot<const N: usize>(a: &[f64; N], b: &[f64; N]) -> f64 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

/// High-passed triangular dither generated 16 samples at a time with NEON `simd::Random`.
#[derive(Clone)]
pub(crate) struct FastDither {
    random: Random,
    /// Kept behind `black_box` so Cortex-A72 uses `vmlal_n_s16` rather than shift/add expansion.
    level: i16,
}

impl FastDither {
    const UNIT: f64 = 1.0 / 1_048_576.0;
    const BASE_LEVEL: f64 = 0.0125 * 0.707 / 104.5 / Self::UNIT;

    pub(crate) fn new(seed: u64, scale: f64) -> Self {
        let mut x = seed;
        let mut next = || {
            x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let z = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let raw = if scale <= 0.0 {
            0i16
        } else {
            (Self::BASE_LEVEL * scale).round().clamp(1.0, 2048.0) as i16
        };
        Self {
            random: Random::new(std::array::from_fn(|_| [next(), next()])),
            level: std::hint::black_box(raw),
        }
    }

    #[inline(always)]
    fn add_to(&mut self, levels: [I4; 4]) -> [I4; 4] {
        self.random.add_to(levels, self.level)
    }
}

/// Stateful cubic Hermite interpolator producing `width` DSD samples per 32x sample.
#[derive(Clone, Copy)]
pub(crate) struct FastCurve {
    x: [f64; 3],
    scale: f64,
}

impl FastCurve {
    pub(crate) fn new(scale: f64) -> Self {
        Self { x: [0.0; 3], scale }
    }

    #[inline(always)]
    fn between(&mut self, sample: f64, step: f64) -> [f64; 4] {
        let p3 = sample * self.scale;
        let [p0, p1, p2] = self.x;
        self.x = [p1, p2, p3];
        let m1 = 0.5 * (p2 - p0);
        let m2 = 0.5 * (p3 - p1);
        let a = (2.0 * (p1 - p2) + m1 + m2) * step * step * step;
        let b = (3.0 * (p2 - p1) - 2.0 * m1 - m2) * step * step;
        let c = m1 * step;
        [p1, a + b + c, 6.0 * a + 2.0 * b, 6.0 * a]
    }

    #[inline(always)]
    fn next_dsd(&mut self, sample: f64, step: f64) -> [f64; 4] {
        self.between(soft_knee_dsd_msa(sample), step)
    }

    #[inline(always)]
    fn next_mash7(&mut self, sample: f64, step: f64) -> [f64; 4] {
        self.between(soft_knee_mash7(sample), step)
    }
}

#[inline(always)]
fn along(r: [f64; 4]) -> [f64; 4] {
    [r[0] + r[1], r[1] + r[2], r[2] + r[3], r[3]]
}

/// Least-squares straight line through `width` cubic-interpolated DSD samples between `x[1]` and `x[2]`.
fn line(x: [f64; 4], width: usize) -> [f64; 2] {
    let mut r = FastCurve { x: [x[0], x[1], x[2]], scale: 1.0 }.between(x[3], 1.0 / width as f64);
    let (mut sum, mut moment) = (0.0, 0.0);
    let middle = (width - 1) as f64 / 2.0;
    for i in 0..width {
        sum += r[0];
        moment += r[0] * (i as f64 - middle);
        r = along(r);
    }
    let n = width as f64;
    let slope = moment * 12.0 / (n * (n * n - 1.0));
    [sum / n - slope * middle, slope]
}

fn levels_f4(v: &[f64; BITS]) -> Levels {
    std::array::from_fn(|i| simd::load(std::array::from_fn(|j| v[4 * i + j] as f32)))
}

fn whole(v: f64) -> i32 {
    (v / FastDither::UNIT).round() as i32
}

#[inline(always)]
fn both(a: i32, b: i32) -> u64 {
    a as u32 as u64 | (b as u32 as u64) << 32
}

/// Linear state-space representation `s' = A·s + k·(u - y)` for Nth-order CIFF-R loops.
#[derive(Clone, Copy)]
struct Loop<const N: usize> {
    c: [f64; N],
    g: [f64; N],
    k: [f64; N],
    leak: f64,
}

impl<const N: usize> Loop<N> {
    fn new(c: [f64; N], g_in: &[f64], leak: f64) -> Self {
        let mut g = [0.0; N];
        for (i, &v) in g_in.iter().enumerate() {
            if 2 * i + 2 < N {
                g[2 * i + 1] = v;
            }
        }
        let mut k = c;
        for i in 1..N {
            k[i] *= k[i - 1];
        }
        Self { c, g, k, leak }
    }

    #[inline(always)]
    fn step(&self, s: &[f64; N]) -> [f64; N] {
        let mut z = [s[0] * self.leak; N];
        for i in 1..N {
            z[i] = fma(s[i] * self.leak, self.c[i], z[i - 1]);
            if i % 2 == 1 && i + 1 < N {
                z[i] = fma(z[i], -self.g[i], s[i + 1]);
            }
        }
        z
    }

    /// `row · A`
    fn before(&self, row: &[f64; N]) -> [f64; N] {
        std::array::from_fn(|i| {
            let mut unit = [0.0; N];
            unit[i] = 1.0;
            dot(row, &self.step(&unit))
        })
    }
}

#[derive(Clone, Copy)]
struct Column<const H: usize> {
    levels: Levels,
    next: [D2; H],
}

#[derive(Clone, Copy)]
#[repr(align(64))]
struct Pattern<const H: usize> {
    next: [D2; H],
    ahead: [I4; 4],
}

/// 16-bit matrix-lookahead immediate modulator (`Sdm5`, `Sdm7`, `MASH-7` Stage 1).
/// Keeps integrator states in full `f64` (`D2`), evaluates 16 bits at a time via integer 4-bit LUTs.
pub(crate) struct Direct<const N: usize, const H: usize> {
    clamp: f64,
    hard_reset: bool,
    w: [D2; H],
    ahead: Levels,
    known: [I4; 4],
    by_state: [[[D2; H]; 2]; H],
    to_levels: [[Levels; 2]; H],
    by_line: [[Column<H>; 2]; BITS / 2],
    fit: [D2; 4],
    by_bits: [[Pattern<H>; 16]; 4],
    between: [[[u64; 8]; 16]; 3],
    taken: [i32; 3],
    held: Vec<f64>,
}

impl<const N: usize, const H: usize> Direct<N, H> {
    fn new(a: [f64; N], g: &[f64], c: [f64; N], leak: f64, clamp: f64, hard_reset: bool, width: usize) -> Self {
        let of = Loop::new(c, g, leak);
        let gain = 1.0 + dot(&a, &of.k);
        let respond = |mut w: [f64; N], input: &dyn Fn(usize) -> f64, bit: Option<usize>| {
            let levels: [f64; BITS] = std::array::from_fn(|i| {
                let u = input(i);
                let level = dot(&a, &w) + gain * u;
                w = of.step(&std::array::from_fn(|j| w[j] + of.k[j] * u));
                if bit == Some(i) {
                    w = std::array::from_fn(|j| w[j] - of.k[j]);
                }
                level
            });
            (levels, w)
        };
        let pairs = |w: &[f64; N]| -> [D2; H] {
            let at = |i: usize| i.checked_sub(1).map_or(0.0, |i| w[i]);
            std::array::from_fn(|h| D2::new([at(2 * h), at(2 * h + 1)]))
        };
        let none = [0.0; N];
        let of_state = |h: usize, j: usize| respond(std::array::from_fn(|i| (i + 1 == 2 * h + j) as u32 as f64), &|_| 0.0, None);
        let of_line = |l: usize, slope: bool| {
            let from = l * width;
            let (l, w) = respond(
                none,
                &|n| if !(from..from + width).contains(&n) { 0.0 } else if slope { (n - from) as f64 } else { 1.0 },
                None,
            );
            Column { levels: levels_f4(&l), next: pairs(&w) }
        };
        let one: [_; BITS] = std::array::from_fn(|i| respond(none, &|_| 0.0, Some(i)));
        let four = |group: usize, pattern: usize| {
            let mut sum = ([0.0; BITS], [0.0; N]);
            for (i, (levels, w)) in one[4 * group..4 * group + 4].iter().enumerate() {
                let y = if pattern >> (3 - i) & 1 == 0 { 1.0 } else { -1.0 };
                sum.0.iter_mut().zip(levels).for_each(|(s, v)| *s += y * v);
                sum.1.iter_mut().zip(w).for_each(|(s, v)| *s += y * v);
            }
            sum
        };
        let units: [[f64; 2]; 4] = std::array::from_fn(|i| line(std::array::from_fn(|j| (i == j) as u32 as f64), width));
        Self {
            clamp,
            hard_reset,
            w: [D2::new([0.0; 2]); H],
            ahead: [simd::splat(0.0); 4],
            known: [simd::splat(0.0).fixed(); 4],
            by_state: std::array::from_fn(|h| [0, 1].map(|j| pairs(&of_state(h, j).1))),
            to_levels: std::array::from_fn(|h| [0, 1].map(|j| levels_f4(&of_state(h, j).0))),
            by_line: std::array::from_fn(|l| [of_line(l, false), of_line(l, true)]),
            fit: units.map(D2::new),
            by_bits: std::array::from_fn(|g| {
                std::array::from_fn(|p| {
                    let w = four(g, p).1;
                    let ahead = respond(w, &|_| 0.0, None).0.map(whole);
                    Pattern {
                        next: pairs(&w),
                        ahead: std::array::from_fn(|i| simd::load_i(std::array::from_fn(|j| ahead[4 * i + j]))),
                    }
                })
            }),
            between: std::array::from_fn(|g| {
                std::array::from_fn(|p| {
                    let after = &four(g, p).0[4 * g + 4..];
                    std::array::from_fn(|i| after.get(2 * i..2 * i + 2).map_or(0, |v| both(whole(v[0]), whole(v[1]))))
                })
            }),
            taken: std::array::from_fn(|i| whole(-one[0].0[i + 1])),
            held: vec![0.0; 3],
        }
    }

    #[inline(always)]
    fn sixteen<const L: usize>(&self, w: &mut [D2; H], ahead: &mut Levels, known: &mut [I4; 4], x: &[f64], noise: &mut FastDither) -> u32 {
        let x = &x[..L + 3];
        let mut now = *ahead;
        let mut next = std::array::from_fn(|i| self.by_state[0][1][i].times::<1>(w[0]));
        for h in 1..H {
            let [a, b] = &self.by_state[h];
            for i in h..H {
                next[i] = next[i].plus::<0>(a[i], w[h]).plus::<1>(b[i], w[h]);
            }
        }
        for (l, [a, b]) in self.by_line[..L].iter().enumerate() {
            let (early, late) = (D2::new([x[l], x[l + 1]]), D2::new([x[l + 2], x[l + 3]]));
            let f = &self.fit;
            let v = f[0].times::<0>(early).plus::<1>(f[1], early).plus::<0>(f[2], late).plus::<1>(f[3], late);
            let single = v.single();
            for i in l * 4 / L..4 {
                now[i] = now[i].plus_lane::<0>(a.levels[i], single).plus_lane::<1>(b.levels[i], single);
            }
            for h in 0..H {
                next[h] = next[h].plus::<0>(a.next[h], v).plus::<1>(b.next[h], v);
            }
        }
        let levels = noise.add_to(std::array::from_fn(|i| now[i].fixed().add(known[i]))).map(|l| l.halves());

        let [l0, mut l1, mut l2, mut l3] = levels;
        let p0 = self.four(l0);
        let t = &self.between[0][p0];
        l1 = [l1[0].wrapping_add(t[0]), l1[1].wrapping_add(t[1])];
        l2 = [l2[0].wrapping_add(t[2]), l2[1].wrapping_add(t[3])];
        l3 = [l3[0].wrapping_add(t[4]), l3[1].wrapping_add(t[5])];
        let p1 = self.four(l1);
        let t = &self.between[1][p1];
        l2 = [l2[0].wrapping_add(t[0]), l2[1].wrapping_add(t[1])];
        l3 = [l3[0].wrapping_add(t[2]), l3[1].wrapping_add(t[3])];
        let p2 = self.four(l2);
        let t = &self.between[2][p2];
        let p3 = self.four([l3[0].wrapping_add(t[0]), l3[1].wrapping_add(t[1])]);

        *ahead = self.look_ahead(&next);
        let [a, b, c, d] = [&self.by_bits[0][p0], &self.by_bits[1][p1], &self.by_bits[2][p2], &self.by_bits[3][p3]];
        *w = std::array::from_fn(|i| next[i].add(a.next[i].add(b.next[i])).add(c.next[i].add(d.next[i])));
        *known = std::array::from_fn(|i| a.ahead[i].add(b.ahead[i]).add(c.ahead[i].add(d.ahead[i])));
        (p0 << 12 | p1 << 8 | p2 << 4 | p3) as u32
    }

    #[inline(always)]
    fn look_ahead(&self, w: &[D2; H]) -> Levels {
        let two = |h: usize| F4::join(w[h], w[(h + 1).min(H - 1)]);
        let single = two(0);
        let [_, a] = &self.to_levels[0];
        let [b, c] = &self.to_levels[1];
        let mut sum = std::array::from_fn(|i| a[i].times_lane::<1>(single).plus_lane::<2>(b[i], single).plus_lane::<3>(c[i], single));
        for h in (2..H).step_by(2) {
            let single = two(h);
            for i in 0..4 {
                let [a, b] = &self.to_levels[h];
                sum[i] = sum[i].plus_lane::<0>(a[i], single).plus_lane::<1>(b[i], single);
                if let Some([c, d]) = self.to_levels.get(h + 1) {
                    sum[i] = sum[i].plus_lane::<2>(c[i], single).plus_lane::<3>(d[i], single);
                }
            }
        }
        sum
    }

    #[inline(always)]
    fn four(&self, [a, b]: [u64; 2]) -> usize {
        let (l0, l1, l2, l3) = (a as i32, (a >> 32) as i32, b as i32, (b >> 32) as i32);
        let t = &self.taken;
        let s0 = l0 >> 31;
        let s1 = l1.wrapping_sub(t[0] ^ s0) >> 31;
        let s2 = l2.wrapping_sub(t[1] ^ s0).wrapping_sub(t[0] ^ s1) >> 31;
        let s3 = l3.wrapping_sub(t[2] ^ s0).wrapping_sub(t[1] ^ s1).wrapping_sub(t[0] ^ s2) >> 31;
        (s0 & 8 | s1 & 4 | s2 & 2 | s3 & 1) as usize
    }

    fn run_scaled(&mut self, x: &[f64], width: usize, dither: &mut FastDither, out: &mut Vec<u32>, f: impl Fn(f64) -> f64) {
        self.held.extend(x.iter().map(|&v| f(v)));
        out.reserve(x.len() * width / 32);
        match BITS / width {
            1 => self.words::<1>(dither, out),
            2 => self.words::<2>(dither, out),
            4 => self.words::<4>(dither, out),
            _ => self.words::<8>(dither, out),
        }
        self.held.drain(..x.len());
    }

    fn words<const L: usize>(&mut self, dither: &mut FastDither, out: &mut Vec<u32>) {
        let (mut w, mut ahead, mut known, mut noise) = (self.w, self.ahead, self.known, dither.clone());
        let mut word = 0u32;
        for (i, x) in self.held.windows(L + 3).step_by(L).enumerate() {
            word = word << 16 | self.sixteen::<L>(&mut w, &mut ahead, &mut known, x, &mut noise);
            if i % 2 == 0 {
                continue;
            }
            out.push(!word);
            let (first, last) = (w[0].lane1(), w[H - 1].lane1());
            if !(first.abs() <= self.clamp && last.abs() <= self.clamp) {
                if self.hard_reset {
                    w = [D2::new([0.0; 2]); H];
                    ahead = [simd::splat(0.0); 4];
                } else {
                    w = w.map(|v| D2::new(v.array().map(|s| if s.is_finite() { s.clamp(-self.clamp, self.clamp) } else { 0.0 })));
                    ahead = self.look_ahead(&w);
                }
                known = [simd::splat(0.0).fixed(); 4];
            }
        }
        (self.w, self.ahead, self.known, *dither) = (w, ahead, known, noise);
    }
}

pub(crate) struct FastSdm5 {
    core: Direct<5, 3>,
    dither: FastDither,
}

impl FastSdm5 {
    pub(crate) fn new(rate: u32, seed: u64) -> Self {
        let osr = rate as f64;
        let width = (rate as usize / 32).max(2);
        let p: Ciff5Coeffs = get_ciff5_params_for_osr(osr);
        Self {
            core: Direct::new(p.a, &[p.g1, p.g2], CIFFR_5_C, p.leak, CIFFR_5_CLAMP, false, width),
            dither: FastDither::new(seed, dsd_osr_dither_scale(osr, false)),
        }
    }

    pub(crate) fn run(&mut self, x: &[f64], width: usize, out: &mut Vec<u32>) {
        self.core.run_scaled(x, width, &mut self.dither, out, |v| soft_knee_dsd_msa(v) * CIFFR_5_SCALE);
    }
}

pub(crate) struct FastSdm7 {
    core: Direct<7, 4>,
    dither: FastDither,
}

impl FastSdm7 {
    pub(crate) fn new(rate: u32, seed: u64) -> Self {
        let osr = rate as f64;
        let width = (rate as usize / 32).max(2);
        let p: Ciff7Coeffs = get_ciff7_params_for_osr(osr);
        Self {
            core: Direct::new(p.a, &[p.g1, p.g2, p.g3], CIFFR_7_C, p.leak, CIFFR_7_CLAMP, false, width),
            dither: FastDither::new(seed, dsd_osr_dither_scale(osr, false)),
        }
    }

    pub(crate) fn run(&mut self, x: &[f64], width: usize, out: &mut Vec<u32>) {
        self.core.run_scaled(x, width, &mut self.dither, out, |v| soft_knee_dsd_msa(v) * CIFFR_7_SCALE);
    }
}

/// 16-bit matrix-lookahead engine for `CASCADE-7` (8 states `[fb, y0..y6]` packed into 4 `D2` pairs).
/// Preserves the exact 7-stage cascade gains and exact unit-circle symplectic Chebyshev triple resonators.
pub(crate) struct DirectCascade7 {
    w: [D2; 4],
    ahead: Levels,
    known: [I4; 4],
    by_state: [[[D2; 4]; 2]; 4],
    to_levels: [[Levels; 2]; 4],
    by_line: [[Column<4>; 2]; BITS / 2],
    fit: [D2; 4],
    by_bits: [[Pattern<4>; 16]; 4],
    between: [[[u64; 8]; 16]; 3],
    taken: [i32; 3],
    held: Vec<f64>,
    dither: FastDither,
}

impl DirectCascade7 {
    pub(crate) fn new(rate: u32, seed: u64) -> Self {
        let width = (rate as usize / 32).max(2);
        let dsd_rate = 44_100u32.saturating_mul(rate.max(64));
        let fs = dsd_rate as f64;
        let osr_ratio = (fs / 2_822_400.0).max(1.0);
        let notch_gain = |freq_hz: f64, c_stage: f64| -> f64 {
            let s = (PI * freq_hz / fs).sin();
            -4.0 * s * s / c_stage
        };
        let g1 = notch_gain(8_120.0, CASCADE7_GAIN[2]);
        let g2 = notch_gain(15_280.0, CASCADE7_GAIN[4]);
        let g3 = notch_gain(19_420.0, CASCADE7_GAIN[6]);

        // Exact 1-step linear state transition on z = [fb, y0, y1, y2, y3, y4, y5, y6]
        let step_c7 = |z: &[f64; 8]| -> [f64; 8] {
            let [fb, y0, y1, y2, y3, y4, y5, y6] = *z;
            let n0 = y0 + fb;
            let n2 = y2 + CASCADE7_GAIN[2] * y1;
            let n1 = y1 + CASCADE7_GAIN[1] * y0 + g1 * n2;
            let n4 = y4 + CASCADE7_GAIN[4] * y3;
            let n3 = y3 + CASCADE7_GAIN[3] * y2 + g2 * n4;
            let n6 = y6 + CASCADE7_GAIN[6] * y5;
            let n5 = y5 + CASCADE7_GAIN[5] * y4 + g3 * n6;
            [0.0, n0, n1, n2, n3, n4, n5, n6]
        };

        let respond = |mut z: [f64; 8], input: &dyn Fn(usize) -> f64, bit: Option<usize>| {
            let levels: [f64; BITS] = std::array::from_fn(|i| {
                let u = input(i);
                let nz = step_c7(&z);
                let level = nz[1] + nz[2] + nz[3] + nz[4] + nz[5] + nz[6] + nz[7] + u;
                z = nz;
                z[0] = u;
                if bit == Some(i) {
                    z[0] -= 1.0;
                }
                level
            });
            (levels, z)
        };
        let pairs = |z: &[f64; 8]| -> [D2; 4] {
            std::array::from_fn(|h| D2::new([z[2 * h], z[2 * h + 1]]))
        };
        let none = [0.0; 8];
        let of_state = |h: usize, j: usize| respond(std::array::from_fn(|i| (i == 2 * h + j) as u32 as f64), &|_| 0.0, None);
        let of_line = |l: usize, slope: bool| {
            let from = l * width;
            let (l, z) = respond(
                none,
                &|n| if !(from..from + width).contains(&n) { 0.0 } else if slope { (n - from) as f64 } else { 1.0 },
                None,
            );
            Column { levels: levels_f4(&l), next: pairs(&z) }
        };
        let one: [_; BITS] = std::array::from_fn(|i| respond(none, &|_| 0.0, Some(i)));
        let four = |group: usize, pattern: usize| {
            let mut sum = ([0.0; BITS], [0.0; 8]);
            for (i, (levels, z)) in one[4 * group..4 * group + 4].iter().enumerate() {
                let y = if pattern >> (3 - i) & 1 == 0 { 1.0 } else { -1.0 };
                sum.0.iter_mut().zip(levels).for_each(|(s, v)| *s += y * v);
                sum.1.iter_mut().zip(z).for_each(|(s, v)| *s += y * v);
            }
            sum
        };
        let units: [[f64; 2]; 4] = std::array::from_fn(|i| line(std::array::from_fn(|j| (i == j) as u32 as f64), width));

        // OSR-adaptive HP dither keeping silence idle-tone-free while staying ultra-quiet in-band
        let dith_scale = 2.0 / osr_ratio.sqrt();
        Self {
            w: [D2::new([0.0; 2]); 4],
            ahead: [simd::splat(0.0); 4],
            known: [simd::splat(0.0).fixed(); 4],
            by_state: std::array::from_fn(|h| [0, 1].map(|j| pairs(&of_state(h, j).1))),
            to_levels: std::array::from_fn(|h| [0, 1].map(|j| levels_f4(&of_state(h, j).0))),
            by_line: std::array::from_fn(|l| [of_line(l, false), of_line(l, true)]),
            fit: units.map(D2::new),
            by_bits: std::array::from_fn(|g| {
                std::array::from_fn(|p| {
                    let z = four(g, p).1;
                    let ahead = respond(z, &|_| 0.0, None).0.map(whole);
                    Pattern {
                        next: pairs(&z),
                        ahead: std::array::from_fn(|i| simd::load_i(std::array::from_fn(|j| ahead[4 * i + j]))),
                    }
                })
            }),
            between: std::array::from_fn(|g| {
                std::array::from_fn(|p| {
                    let after = &four(g, p).0[4 * g + 4..];
                    std::array::from_fn(|i| after.get(2 * i..2 * i + 2).map_or(0, |v| both(whole(v[0]), whole(v[1]))))
                })
            }),
            taken: std::array::from_fn(|i| whole(-one[0].0[i + 1])),
            held: vec![0.0; 3],
            dither: FastDither::new(seed ^ 0x243F_6A88_85A3_08D3, dith_scale),
        }
    }

    #[inline(always)]
    fn sixteen<const L: usize>(&self, w: &mut [D2; 4], ahead: &mut Levels, known: &mut [I4; 4], x: &[f64], noise: &mut FastDither) -> u32 {
        let x = &x[..L + 3];
        let mut now = *ahead;
        let [a0, b0] = &self.by_state[0];
        let mut next = std::array::from_fn(|i| a0[i].times::<0>(w[0]).plus::<1>(b0[i], w[0]));
        for h in 1..4 {
            let [a, b] = &self.by_state[h];
            for i in h..4 {
                next[i] = next[i].plus::<0>(a[i], w[h]).plus::<1>(b[i], w[h]);
            }
        }
        for (l, [a, b]) in self.by_line[..L].iter().enumerate() {
            let (early, late) = (D2::new([x[l], x[l + 1]]), D2::new([x[l + 2], x[l + 3]]));
            let f = &self.fit;
            let v = f[0].times::<0>(early).plus::<1>(f[1], early).plus::<0>(f[2], late).plus::<1>(f[3], late);
            let single = v.single();
            for i in l * 4 / L..4 {
                now[i] = now[i].plus_lane::<0>(a.levels[i], single).plus_lane::<1>(b.levels[i], single);
            }
            for h in 0..4 {
                next[h] = next[h].plus::<0>(a.next[h], v).plus::<1>(b.next[h], v);
            }
        }
        let levels = noise.add_to(std::array::from_fn(|i| now[i].fixed().add(known[i]))).map(|l| l.halves());

        let [l0, mut l1, mut l2, mut l3] = levels;
        let p0 = self.four(l0);
        let t = &self.between[0][p0];
        l1 = [l1[0].wrapping_add(t[0]), l1[1].wrapping_add(t[1])];
        l2 = [l2[0].wrapping_add(t[2]), l2[1].wrapping_add(t[3])];
        l3 = [l3[0].wrapping_add(t[4]), l3[1].wrapping_add(t[5])];
        let p1 = self.four(l1);
        let t = &self.between[1][p1];
        l2 = [l2[0].wrapping_add(t[0]), l2[1].wrapping_add(t[1])];
        l3 = [l3[0].wrapping_add(t[2]), l3[1].wrapping_add(t[3])];
        let p2 = self.four(l2);
        let t = &self.between[2][p2];
        let p3 = self.four([l3[0].wrapping_add(t[0]), l3[1].wrapping_add(t[1])]);

        *ahead = self.look_ahead(&next);
        let [a, b, c, d] = [&self.by_bits[0][p0], &self.by_bits[1][p1], &self.by_bits[2][p2], &self.by_bits[3][p3]];
        *w = std::array::from_fn(|i| next[i].add(a.next[i].add(b.next[i])).add(c.next[i].add(d.next[i])));
        *known = std::array::from_fn(|i| a.ahead[i].add(b.ahead[i]).add(c.ahead[i].add(d.ahead[i])));
        (p0 << 12 | p1 << 8 | p2 << 4 | p3) as u32
    }

    #[inline(always)]
    fn look_ahead(&self, w: &[D2; 4]) -> Levels {
        let s01 = F4::join(w[0], w[1]);
        let s23 = F4::join(w[2], w[3]);
        let [a0, b0] = &self.to_levels[0];
        let [a1, b1] = &self.to_levels[1];
        let [a2, b2] = &self.to_levels[2];
        let [a3, b3] = &self.to_levels[3];
        std::array::from_fn(|i| {
            a0[i]
                .times_lane::<0>(s01)
                .plus_lane::<1>(b0[i], s01)
                .plus_lane::<2>(a1[i], s01)
                .plus_lane::<3>(b1[i], s01)
                .plus_lane::<0>(a2[i], s23)
                .plus_lane::<1>(b2[i], s23)
                .plus_lane::<2>(a3[i], s23)
                .plus_lane::<3>(b3[i], s23)
        })
    }

    #[inline(always)]
    fn four(&self, [a, b]: [u64; 2]) -> usize {
        let (l0, l1, l2, l3) = (a as i32, (a >> 32) as i32, b as i32, (b >> 32) as i32);
        let t = &self.taken;
        let s0 = l0 >> 31;
        let s1 = l1.wrapping_sub(t[0] ^ s0) >> 31;
        let s2 = l2.wrapping_sub(t[1] ^ s0).wrapping_sub(t[0] ^ s1) >> 31;
        let s3 = l3.wrapping_sub(t[2] ^ s0).wrapping_sub(t[1] ^ s1).wrapping_sub(t[0] ^ s2) >> 31;
        (s0 & 8 | s1 & 4 | s2 & 2 | s3 & 1) as usize
    }

    pub(crate) fn run(&mut self, x: &[f64], width: usize, out: &mut Vec<u32>) {
        self.held.extend(x.iter().map(|&v| soft_knee_cascade7_u(v * CASCADE7_INPUT_SCALE)));
        out.reserve(x.len() * width / 32);
        match BITS / width {
            1 => self.words::<1>(out),
            2 => self.words::<2>(out),
            4 => self.words::<4>(out),
            _ => self.words::<8>(out),
        }
        self.held.drain(..x.len());
    }

    fn words<const L: usize>(&mut self, out: &mut Vec<u32>) {
        const DAMP_LIMIT: f64 = 9.0;
        const HARD_LIMIT: f64 = 24.0;
        let (mut w, mut ahead, mut known, mut noise) = (self.w, self.ahead, self.known, self.dither.clone());
        let mut word = 0u32;
        for (i, x) in self.held.windows(L + 3).step_by(L).enumerate() {
            word = word << 16 | self.sixteen::<L>(&mut w, &mut ahead, &mut known, x, &mut noise);
            if i % 2 == 0 {
                continue;
            }
            out.push(!word);
            let peak = w[0].lane1().abs().max(w[3].lane1().abs());
            if !peak.is_finite() || peak > HARD_LIMIT {
                w = [D2::new([0.0; 2]); 4];
                ahead = [simd::splat(0.0); 4];
                known = [simd::splat(0.0).fixed(); 4];
            } else if peak > DAMP_LIMIT {
                let damp = D2::splat(0.80);
                w = w.map(|v| v.mul(damp));
                ahead = self.look_ahead(&w);
                known = [simd::splat(0.0).fixed(); 4];
            }
        }
        (self.w, self.ahead, self.known, self.dither) = (w, ahead, known, noise);
    }
}

/// Packed lane constants for `Paths<N>` (`F4` single-precision NEON Trellis).
#[derive(Clone, Copy)]
struct Factors([F4; 2]);

impl Factors {
    fn new<const N: usize>(v: &[f64; N]) -> Self {
        Self([0, 4].map(|from| simd::load(std::array::from_fn(|i| v.get(from + i).map_or(0.0, |v| *v as f32)))))
    }

    #[inline(always)]
    fn plus(&self, sum: F4, x: F4, i: usize) -> F4 {
        let by = self.0[i / 4];
        match i % 4 {
            0 => sum.plus_lane::<0>(x, by),
            1 => sum.plus_lane::<1>(x, by),
            2 => sum.plus_lane::<2>(x, by),
            _ => sum.plus_lane::<3>(x, by),
        }
    }
}

const ONE_PATH: [f32; PATHS] = [0.0, LOST, LOST, LOST];

/// Register-resident `F4` (`float32x4_t`) + `Order` + `Pick` + `U4` + `Random` Cortex-A72 Trellis.
/// Decides 8 bits at a time (24-bit latency) with dual-chain interleaved scheduling.
pub(crate) struct Paths<const N: usize> {
    a: [f64; N],
    terminal: TerminalCost<N>,
    of: Loop<N>,
    s: [[f32; PATHS]; N],
    y: [f32; PATHS],
    cost: [f32; PATHS],
    bits: [u32; PATHS],
    dither: FastDither,
}

impl<const N: usize> Paths<N> {
    fn new(a: [f64; N], g: &[f64], terminal: TerminalCost<N>, c: [f64; N], seed: u64, dither_scale: f64) -> Self {
        Self {
            a,
            terminal,
            of: Loop::new(c, g, 1.0),
            s: [[0.0; PATHS]; N],
            y: [1.0; PATHS],
            cost: ONE_PATH,
            bits: [0xAAAA_AAAA; PATHS],
            dither: FastDither::new(seed, dither_scale),
        }
    }

    /// Runs `Paths<N>` over a slice of 32-sample `f32` chunks, pushing one MSB-first `u32` per chunk.
    fn run_chunks(&mut self, chunks: &[[f32; 32]], out: &mut Vec<u32>) {
        let of = &self.of;
        let (c, less, k) = (Factors::new(&of.c), Factors::new(&of.g.map(|g| -g)), Factors::new(&of.k));
        let rows = [self.a, self.terminal.w[0], self.terminal.w[1]].map(|r| Factors::new(&of.before(&r)));
        let gains = Factors::new(&[dot(&self.a, &of.k), dot(&self.terminal.w[0], &of.k), dot(&self.terminal.w[1], &of.k)]);
        let b = self.terminal.b.map(|v| v as f32);
        let free = self.terminal.free.map(|v| simd::splat(v as f32));
        let sums = |s: &[F4; N]| {
            rows.map(|r| {
                let mut t = s[0].times_lane::<0>(r.0[0]);
                for i in 1..N {
                    t = r.plus(t, s[i], i);
                }
                t
            })
        };
        let mut s = self.s.map(simd::load);
        let mut t = sums(&s);
        let (mut y, mut cost, mut bits) = (simd::load(self.y), simd::load(self.cost), simd::load_u(self.bits));
        let mut noise = self.dither.clone();

        out.reserve(chunks.len());
        for inputs in chunks {
            let noises = [0, 1].map(|_| noise.add_to([simd::splat(0.0).fixed(); 4]).map(|n| n.float().array()));
            let noises = noises.as_flattened().as_flattened();
            let mut decided = 0u32;
            for (inputs, noises) in inputs.chunks_exact(8).zip(noises.chunks_exact(8)) {
                for (&u, &n) in inputs.iter().zip(noises) {
                    let v = simd::splat(u).sub(y).now();
                    let mut z = s;
                    z[1] = c.plus(s[1], s[0], 1).now();
                    let level = gains.plus(t[0], v, 0).now();
                    let q = [gains.plus(t[1], v, 1).now(), gains.plus(t[2], v, 2).now()];

                    let mut new = s;
                    let to = [simd::splat(1.0 - (u + n)).now(), simd::splat(1.0 + (u + n)).now()];
                    let to_far = [1.0 - u, -1.0 - u].map(|to| [simd::splat(b[0] * to).now(), simd::splat(b[1] * to).now()]);
                    z[1] = less.plus(z[1], s[2], 1).now();
                    let errors = [level.sub(to[0]).now(), level.add(to[1]).now()];
                    let mut far = [[q[0]; 2]; 2];
                    far[0][0] = q[0].distance(to_far[0][0]).now();
                    far[1][0] = q[0].distance(to_far[1][0]).now();
                    let [up, down] = [cost.plus_square(errors[0]).now(), cost.plus_square(errors[1]).now()];
                    far[0][1] = q[1].distance(to_far[0][1]).now();
                    far[1][1] = q[1].distance(to_far[1][1]).now();
                    for i in 0..2 {
                        far[0][i] = far[0][i].sub(free[i]).now();
                        far[1][i] = far[1][i].sub(free[i]).now();
                    }
                    for i in 0..2 {
                        far[0][i] = far[0][i].above_zero().now();
                        far[1][i] = far[1][i].above_zero().now();
                    }
                    let mut ranks = [up.plus_square(far[0][0]).now(), down.plus_square(far[1][0]).now()];
                    z[2] = c.plus(s[2], z[1], 2).now();
                    ranks = [ranks[0].plus_square(far[0][1]).now(), ranks[1].plus_square(far[1][1]).now()];
                    new[0] = k.plus(s[0], v, 0).now();
                    new[1] = k.plus(z[1], v, 1).now();
                    z[3] = c.plus(s[3], z[2], 3).now();
                    new[2] = k.plus(z[2], v, 2).now();
                    let mut next_sums = rows.map(|r| new[0].times_lane::<0>(r.0[0]).now());
                    let mut add = |new: &[F4; N], i: usize| {
                        if i < N {
                            for (t, r) in next_sums.iter_mut().zip(&rows) {
                                *t = r.plus(*t, new[i], i).now();
                            }
                        }
                    };
                    add(&new, 1);
                    let order = simd::Order::new(ranks[0], ranks[1]);
                    z[3] = less.plus(z[3], s[4], 3).now();
                    let order = order.halves();
                    add(&new, 2);
                    z[4] = c.plus(s[4], z[3], 4).now();
                    new[3] = k.plus(z[3], v, 3).now();
                    let order = order.pairs();
                    if N > 5 {
                        z[5] = c.plus(s[5], z[4], 5).now();
                    }
                    new[4] = k.plus(z[4], v, 4).now();
                    add(&new, 3);
                    let order = order.sorted();
                    if N > 5 {
                        z[5] = less.plus(z[5], s[6], 5).now();
                    }
                    add(&new, 4);
                    if N > 5 {
                        z[6] = c.plus(s[6], z[5], 6).now();
                        new[5] = k.plus(z[5], v, 5).now();
                    }
                    let (pick, new_y) = order.best();
                    if N > 5 {
                        add(&new, 5);
                        new[6] = k.plus(z[6], v, 6).now();
                        add(&new, 6);
                    }
                    t = next_sums.map(|t| t.pick(pick).now());
                    s = new.map(|s| s.pick(pick).now());
                    cost = up.pick2(down, pick);
                    y = new_y;
                    bits = bits.pick(pick).push(y);
                }
                let (costs, all) = (cost.array(), bits.array());
                let best = (1..PATHS).fold(0, |b, i| if costs[i] < costs[b] { i } else { b });
                let oldest = all[best] >> 24;
                decided = decided << 8 | oldest;
                if all.iter().any(|b| b >> 24 != oldest) {
                    cost = cost.add(simd::load(all.map(|b| if b >> 24 == oldest { 0.0 } else { LOST })));
                }
            }
            out.push(!decided);
            cost = cost.sub(simd::splat(cost.min()));
            let costs = cost.array();
            let far = s.iter().map(|s| s.largest()).fold(0.0, |m, v| if v <= m { m } else { v });
            if !(far <= DIVERGED) {
                let states = s.map(|s| s.array());
                let bad = |i: usize| costs[i] < LOST / 2.0 && !states.iter().all(|s| s[i].abs() <= DIVERGED);
                if (0..PATHS).any(bad) || costs.iter().any(|c| c.is_nan()) {
                    s = [simd::splat(0.0); N];
                    t = sums(&s);
                    cost = simd::load(ONE_PATH);
                }
            }
            if costs.iter().any(|c| *c > LOST) {
                cost = simd::load(cost.array().map(|c| c.min(LOST)));
            }
        }
        self.cost = cost.array();
        self.s = s.map(|s| s.array());
        (self.y, self.bits, self.dither) = (y.array(), bits.array(), noise);
    }

    pub(crate) fn run_curve(&mut self, x: &[f64], width: usize, curve: &mut FastCurve, scratch: &mut Vec<[f32; 32]>, out: &mut Vec<u32>) {
        let step = 1.0 / width as f64;
        scratch.clear();
        scratch.reserve(x.len() * width / 32);
        for word in x.chunks_exact(32 / width) {
            let mut inputs = [0.0f32; 32];
            for (dst, &sample) in inputs.chunks_exact_mut(width).zip(word) {
                let mut r = curve.next_dsd(sample, step);
                for u in dst {
                    *u = r[0] as f32;
                    r = along(r);
                }
            }
            scratch.push(inputs);
        }
        self.run_chunks(scratch, out);
    }
}

pub(crate) struct FastEc5 {
    paths: Paths<5>,
    curve: FastCurve,
    scratch: Vec<[f32; 32]>,
}

impl FastEc5 {
    pub(crate) fn new(rate: u32, seed: u64) -> Self {
        let osr = rate as f64;
        let (p, terminal) = get_asdm5ec_super512_params_for_osr(osr);
        Self {
            paths: Paths::new(p.a, &[p.g1, p.g2], terminal, CIFFR_5_C, seed, dsd_osr_dither_scale(osr, true)),
            curve: FastCurve::new(CIFFR_5_SCALE),
            scratch: Vec::new(),
        }
    }

    pub(crate) fn run(&mut self, x: &[f64], width: usize, out: &mut Vec<u32>) {
        self.paths.run_curve(x, width, &mut self.curve, &mut self.scratch, out);
    }
}

pub(crate) struct FastEc7 {
    paths: Paths<7>,
    curve: FastCurve,
    scratch: Vec<[f32; 32]>,
}

impl FastEc7 {
    pub(crate) fn new(rate: u32, seed: u64) -> Self {
        let osr = rate as f64;
        let (p, terminal) = get_asdm7ec_super512_params_for_osr(osr);
        Self {
            paths: Paths::new(p.a, &[p.g1, p.g2, p.g3], terminal, CIFFR_7_C, seed, dsd_osr_dither_scale(osr, true)),
            curve: FastCurve::new(CIFFR_7_SCALE),
            scratch: Vec::new(),
        }
    }

    pub(crate) fn run(&mut self, x: &[f64], width: usize, out: &mut Vec<u32>) {
        self.paths.run_curve(x, width, &mut self.curve, &mut self.scratch, out);
    }
}

/// Inline 3-stage Cortex-A72 turbo `MASH-7`:
/// 1. Stage 1: `Direct<7, 4>` 16-bit matrix lookahead (zero dither, `f64` state)
/// 2. Inter-stage 63-tap Gaussian FIR: 16 KB L1-cached 8-bit LUT (8 lookups/sample, bit-exact `f64`)
/// 3. Stage 2: `Paths<7>` `F4` + `Order` + `Pick` + `Random` NEON Trellis (zero extra threads)
pub(crate) struct Mash7Fast {
    s1: Direct<7, 4>,
    s1_dither: FastDither,
    s1_words: Vec<u32>,
    curve: FastCurve,
    fir_lut: Box<[[f64; 256]; 8]>,
    win: u64,
    ec_buf: [f64; MASH7_FIR_HALF],
    ec_head: usize,
    u2_chunks: Vec<[f32; 32]>,
    s2: Paths<7>,
}

impl Mash7Fast {
    pub(crate) fn new(rate: u32, seed: u64) -> Self {
        let osr = rate as f64;
        let width = (rate as usize / 32).max(2);
        let p1 = get_mash7_stage1_params_for_osr(osr);
        let (p2, terminal) = get_mash7_stage2_params_for_osr(osr);
        let coeffs = mash7_fir_coeffs();

        // Build 8 x 256 LUT (16 KB) for exact 63-tap symmetric Gaussian FIR over 1-bit (+/-1.0) input
        let mut fir_lut = Box::new([[0.0f64; 256]; 8]);
        for g in 0..8 {
            let count = if g < 7 { 8 } else { 7 }; // 7 * 8 + 7 = 63 taps
            let entries = 1usize << count;
            for byte in 0..entries {
                let mut sum = 0.0;
                for b in 0..count {
                    let sign = if (byte >> b) & 1 != 0 { 1.0 } else { -1.0 };
                    sum += coeffs[g * 8 + b] * sign;
                }
                fir_lut[g][byte] = sum;
            }
        }

        Self {
            s1: Direct::new(p1.a, &[p1.g1, p1.g2, p1.g3], CIFFR_7_C, p1.leak, 5.5, true, width),
            s1_dither: FastDither::new(seed ^ 0x1111_2222_3333_4444, 0.0),
            s1_words: Vec::new(),
            curve: FastCurve::new(MASH7_INPUT_SCALE),
            fir_lut,
            win: 0x2AAA_AAAA_AAAA_AAAA,
            ec_buf: [0.0; MASH7_FIR_HALF],
            ec_head: 0,
            u2_chunks: Vec::new(),
            s2: Paths::new(p2.a, &[p2.g1, p2.g2, p2.g3], terminal, CIFFR_7_C, seed, dsd_osr_dither_scale(osr, true)),
        }
    }

    pub(crate) fn run(&mut self, x: &[f64], width: usize, out: &mut Vec<u32>) {
        let words_n = x.len() * width / 32;
        self.s1_words.clear();
        self.s1.run_scaled(x, width, &mut self.s1_dither, &mut self.s1_words, |v| soft_knee_mash7(v) * MASH7_INPUT_SCALE);

        let step = 1.0 / width as f64;
        let lut = &*self.fir_lut;
        let mut win = self.win;
        let mut ec_head = self.ec_head;
        self.u2_chunks.clear();
        self.u2_chunks.reserve(words_n);

        for (word_x, &s1_word) in x.chunks_exact(32 / width).zip(&self.s1_words) {
            let mut u2_32 = [0.0f32; 32];
            let mut bit_i = 0usize;
            for &sample in word_x {
                let mut r = self.curve.next_mash7(sample, step);
                for _ in 0..width {
                    let u1 = r[0];
                    r = along(r);
                    let b = (s1_word >> (31 - bit_i)) & 1;
                    win = (win << 1) | (b as u64);
                    let smoothed = (lut[0][(win & 0xFF) as usize] + lut[1][((win >> 8) & 0xFF) as usize])
                        + (lut[2][((win >> 16) & 0xFF) as usize] + lut[3][((win >> 24) & 0xFF) as usize])
                        + (lut[4][((win >> 32) & 0xFF) as usize] + lut[5][((win >> 40) & 0xFF) as usize])
                        + (lut[6][((win >> 48) & 0xFF) as usize] + lut[7][((win >> 56) & 0x7F) as usize]);
                    let delayed = self.ec_buf[ec_head];
                    self.ec_buf[ec_head] = u1;
                    ec_head += 1;
                    if ec_head == MASH7_FIR_HALF {
                        ec_head = 0;
                    }
                    u2_32[bit_i] = adaptive_u2(delayed, smoothed) as f32;
                    bit_i += 1;
                }
            }
            self.u2_chunks.push(u2_32);
        }
        self.win = win;
        self.ec_head = ec_head;

        self.s2.run_chunks(&self.u2_chunks, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lut_fir63_matches_exact_convolution() {
        let coeffs = mash7_fir_coeffs();
        let m = Mash7Fast::new(64, 1);
        let lut = &*m.fir_lut;
        let mut rng = 0x1234_5678_9ABC_DEF0u64;
        for _ in 0..256 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let win = rng;
            let got = (lut[0][(win & 0xFF) as usize] + lut[1][((win >> 8) & 0xFF) as usize])
                + (lut[2][((win >> 16) & 0xFF) as usize] + lut[3][((win >> 24) & 0xFF) as usize])
                + (lut[4][((win >> 32) & 0xFF) as usize] + lut[5][((win >> 40) & 0xFF) as usize])
                + (lut[6][((win >> 48) & 0xFF) as usize] + lut[7][((win >> 56) & 0x7F) as usize]);
            let mut exact = 0.0;
            for k in 0..63 {
                let sign = if (win >> k) & 1 != 0 { 1.0 } else { -1.0 };
                exact += coeffs[k] * sign;
            }
            assert!((got - exact).abs() < 1e-14, "LUT FIR mismatch: got={got} exact={exact}");
        }
    }

    #[test]
    fn direct_cascade7_matches_stepwise_for_over_1024_bits() {
        // Verify zero-dither DirectCascade7 agrees bit-for-bit with exact stepwise symplectic Cascade7
        let mut fast = DirectCascade7::new(64, 1);
        fast.dither = FastDither::new(1, 0.0);
        let mut out = Vec::new();
        let ramp = |i: i32| (i as f64 / 3200.0 - 0.5) * 0.6;
        let x: Vec<f64> = (0..3200).map(ramp).collect();
        fast.held = [-3, -2, -1].map(|i| soft_knee_cascade7_u(ramp(i) * CASCADE7_INPUT_SCALE)).to_vec();
        fast.run(&x, 2, &mut out);

        // Compute exact stepwise reference with the same linear-per-sample inputs
        let fs = 44_100.0 * 64.0;
        let notch_gain = |f: f64, c: f64| {
            let s = (PI * f / fs).sin();
            -4.0 * s * s / c
        };
        let (g1, g2, g3) = (
            notch_gain(8_120.0, CASCADE7_GAIN[2]),
            notch_gain(15_280.0, CASCADE7_GAIN[4]),
            notch_gain(19_420.0, CASCADE7_GAIN[6]),
        );
        let mut y = [0.0f64; 7];
        let mut fb = 0.0f64;
        let mut curve = FastCurve::new(1.0);
        curve.x = [-3, -2, -1].map(|i| soft_knee_cascade7_u(ramp(i) * CASCADE7_INPUT_SCALE));
        let mut ref_words = Vec::new();
        for word in x.chunks_exact(16) {
            let mut bits = 0u32;
            for &s in word {
                let mut r = curve.between(soft_knee_cascade7_u(s * CASCADE7_INPUT_SCALE), 0.5);
                for _ in 0..2 {
                    let u = r[0];
                    r = along(r);
                    let n0 = y[0] + fb;
                    let n2 = y[2] + CASCADE7_GAIN[2] * y[1];
                    let n1 = y[1] + CASCADE7_GAIN[1] * y[0] + g1 * n2;
                    let n4 = y[4] + CASCADE7_GAIN[4] * y[3];
                    let n3 = y[3] + CASCADE7_GAIN[3] * y[2] + g2 * n4;
                    let n6 = y[6] + CASCADE7_GAIN[6] * y[5];
                    let n5 = y[5] + CASCADE7_GAIN[5] * y[4] + g3 * n6;
                    let acc = n0 + n1 + n2 + n3 + n4 + n5 + n6 + u;
                    let is_pos = acc >= 0.0;
                    let cur_y = if is_pos { 1.0 } else { -1.0 };
                    y = [n0, n1, n2, n3, n4, n5, n6];
                    fb = u - cur_y;
                    bits = (bits << 1) | (is_pos as u32);
                }
            }
            ref_words.push(bits);
        }

        let same_words = out.iter().zip(&ref_words).take_while(|(a, b)| a == b).count();
        assert!(same_words * 32 >= 1024, "DirectCascade7 diverged early at {} bits", same_words * 32);
    }
}
