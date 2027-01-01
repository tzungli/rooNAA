//! The filters that raise the sample rate, ported from the DSP of rooPlayer (`roo_gauss_pro.rs`,
//! `fir.rs`, `phase.rs` and `sinc_m.rs` in `crates/roo-dsp/src`): the exact 8-filter lineup
//! (Roo-Gauss Lin / Mid / Min / Short, Gauss-Smooth Lin / Min, Kaiser-Apod FFT, Kaiser-1M FFT)
//! for the ratios 2, 4 and 8.

use std::f64::consts::PI;
use std::sync::{Arc, Mutex};

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use super::simd::D2;
use crate::locked;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Filter {
    #[serde(
        alias = "precise-linear",
        alias = "gauss-long",
        alias = "wide",
        alias = "gauss-pro",
        alias = "roo-ps-gauss-long",
        alias = "poly-sinc-gauss-long",
        alias = "linear"
    )]
    RooGaussPro,
    #[serde(alias = "gauss-pro-mid", alias = "roo-gauss-mid", alias = "hqp-psg-long-ip")]
    RooGaussProMid,
    #[serde(alias = "precise-min", alias = "minimum", alias = "roo-gauss-pro-mp", alias = "hqp-psg-mp")]
    HqpPsgLongMp,
    #[serde(alias = "gauss-short-mid", alias = "roo-gauss-short")]
    RooGaussShortMid,
    #[serde(alias = "intermediate")]
    SmoothLinear,
    #[serde(alias = "gauss-min")]
    SmoothMin,
    #[serde(alias = "apodizing", alias = "poly-ext2", alias = "gauss-xla")]
    PolyExt3,
    #[serde(alias = "sinc-l", alias = "sinc-L")]
    SincM,
}

impl Filter {
    pub const ALL: [Self; 8] = [
        Self::RooGaussPro,
        Self::RooGaussProMid,
        Self::HqpPsgLongMp,
        Self::RooGaussShortMid,
        Self::SmoothLinear,
        Self::SmoothMin,
        Self::PolyExt3,
        Self::SincM,
    ];

    /// Input samples on each side of the middle.
    fn half(self) -> usize {
        match self {
            Self::RooGaussPro | Self::RooGaussProMid | Self::HqpPsgLongMp => 320,
            Self::RooGaussShortMid => 160,
            Self::SmoothLinear | Self::SmoothMin => 72,
            Self::PolyExt3 => 2048,
            Self::SincM => 32767,
        }
    }

    fn minimum_phase(self) -> bool {
        matches!(self, Self::HqpPsgLongMp | Self::SmoothMin)
    }

    /// Input samples that are calculated together, for the filters that are too long for sums.
    fn block(self) -> Option<usize> {
        match self {
            // Even the spectra of these stay in the fastest memory of the processor
            Self::RooGaussShortMid => Some(256),
            Self::RooGaussPro | Self::RooGaussProMid | Self::HqpPsgLongMp => Some(512),
            Self::PolyExt3 => Some(2048),
            Self::SincM => Some(4096),
            Self::SmoothLinear | Self::SmoothMin => None,
        }
    }

    /// One row of taps for each of the `ratio` samples that are made of one, oldest input last.
    fn rows(self, ratio: usize) -> Rows {
        let split_and_norm = |h: &[f64], total_half: usize, after: usize| -> Rows {
            let len = 2 * total_half + 1;
            let mut rows: Vec<Vec<f64>> = (0..ratio)
                .map(|p| (0..len).map(|k| h.get(k * ratio + p).copied().unwrap_or(0.0)).collect())
                .collect();
            for r in &mut rows {
                normalize_dc(r);
            }
            Rows { rows, after }
        };

        match self {
            Self::RooGaussPro => {
                let half = self.half();
                let h = slepian_gauss_proto(half, ratio, 0.4720, 15.0, 26.0);
                split_and_norm(&h, half, half)
            }
            Self::HqpPsgLongMp => {
                let half = self.half();
                let h_lin = slepian_gauss_proto(half, ratio, 0.4720, 15.0, 26.0);
                let h_mp = minimum_phase_with_floor(&h_lin, 1e-14);
                split_and_norm(&h_mp, half, 0)
            }
            Self::RooGaussProMid => {
                // 50% linear (160) x 50% minimum-phase (160) -> exact 641-tap branch-cut-free intermediate phase
                let half_lin = 160usize;
                let half_min = 160usize;
                let h_lin = slepian_gauss_proto(half_lin, ratio, 0.4755, 3.8, 11.8);
                let h_min_proto = slepian_gauss_proto(half_min, ratio, 0.4755, 3.8, 11.8);
                let h_min = minimum_phase_with_floor(&h_min_proto, 1e-14);
                let h_mid = convolve_fft(&h_lin, &h_min);
                split_and_norm(&h_mid, half_lin + half_min, half_lin)
            }
            Self::RooGaussShortMid => {
                // 35% linear (56) x 65% minimum-phase (104) -> exact 321-tap short Gaussian intermediate phase
                let half_lin = 56usize;
                let half_min = 104usize;
                let h_lin = slepian_gauss_proto(half_lin, ratio, 0.4720, 2.8, 4.5);
                let h_min_proto = slepian_gauss_proto(half_min, ratio, 0.4705, 6.2, 9.0);
                let h_min = minimum_phase_with_floor(&h_min_proto, 1e-13);
                let h_mid = convolve_fft(&h_lin, &h_min);
                split_and_norm(&h_mid, half_lin + half_min, half_lin)
            }
            Self::SmoothLinear | Self::SmoothMin | Self::PolyExt3 | Self::SincM => {
                let half = self.half();
                let half_f = half as f64;
                let for_db = |db: f64| 0.1102 * (db - 8.7);
                let (beta, inv_i0) = match self {
                    Self::PolyExt3 => {
                        let b = for_db(275.0);
                        (b, 1.0 / bessel_i0(b))
                    }
                    Self::SincM => {
                        let b = for_db(270.0);
                        (b, 1.0 / bessel_i0(b))
                    }
                    _ => (0.0, 0.0),
                };
                let eval = |at: f64| -> f64 {
                    if at.abs() > half_f {
                        return 0.0;
                    }
                    let u = at / half_f;
                    match self {
                        Self::SmoothLinear | Self::SmoothMin => {
                            sinc(2.0 * 0.456 * at) * (-0.5 * (u / 0.215).powi(2)).exp()
                        }
                        Self::PolyExt3 => {
                            sinc(2.0 * 0.4825 * at)
                                * bessel_i0(beta * (1.0 - u * u).max(0.0).sqrt())
                                * inv_i0
                        }
                        Self::SincM => {
                            sinc(2.0 * 0.4993 * at)
                                * bessel_i0(beta * (1.0 - u * u).max(0.0).sqrt())
                                * inv_i0
                        }
                        _ => unreachable!(),
                    }
                };
                if self.minimum_phase() {
                    let l = half * ratio;
                    let mut h_lin = vec![0.0; 2 * l + 1];
                    for i in 0..=l {
                        let v = eval((i as f64 - l as f64) / ratio as f64);
                        h_lin[i] = v;
                        h_lin[2 * l - i] = v;
                    }
                    let h_mp = minimum_phase_with_floor(&h_lin, 1e-16);
                    split_and_norm(&h_mp, half, 0)
                } else if ratio == 2 {
                    // Exploit exact even symmetry eval(-at) == eval(at) to halve bessel_i0/sinc work
                    let len = 2 * half + 1;
                    let mut r0 = vec![0.0; len];
                    for k in 0..=half {
                        let v = eval(k as f64 - half_f);
                        r0[k] = v;
                        r0[2 * half - k] = v;
                    }
                    let mut r1 = vec![0.0; len];
                    for k in 0..half {
                        let v = eval(k as f64 - half_f + 0.5);
                        r1[k] = v;
                        r1[2 * half - 1 - k] = v;
                    }
                    normalize_dc(&mut r0);
                    normalize_dc(&mut r1);
                    Rows { rows: vec![r0, r1], after: half }
                } else {
                    let len = 2 * half + 1;
                    let mut rows: Vec<Vec<f64>> = (0..ratio)
                        .map(|p| (0..len).map(|k| eval(k as f64 - half_f + p as f64 / ratio as f64)).collect())
                        .collect();
                    for r in &mut rows {
                        normalize_dc(r);
                    }
                    Rows { rows, after: half }
                }
            }
        }
    }
}

struct Rows {
    rows: Vec<Vec<f64>>,
    after: usize,
}

/// Neumaier compensated DC normalization (eliminates floating-point drift on long Sinc rows).
fn normalize_dc(row: &mut [f64]) {
    let mut sum = 0.0_f64;
    let mut comp = 0.0_f64;
    for &v in row.iter() {
        let t = sum + v;
        if sum.abs() >= v.abs() {
            comp += (sum - t) + v;
        } else {
            comp += (v - t) + sum;
        }
        sum = t;
    }
    let exact = sum + comp;
    if exact.abs() > 1e-12 {
        let inv = 1.0 / exact;
        for v in row.iter_mut() {
            *v *= inv;
        }
    }
}

/// Evaluates the closed-form Slepian–Gaussian hybrid prototype at `ratio`-oversampled grid `0..=2*half*ratio`.
fn slepian_gauss_proto(half_in: usize, ratio: usize, fc: f64, alpha: f64, beta: f64) -> Vec<f64> {
    let l = half_in * ratio;
    let half_f = half_in as f64;
    let inv_i0 = 1.0 / bessel_i0(beta);
    let mut h = vec![0.0; 2 * l + 1];
    for i in 0..=l {
        let at = (i as f64 - l as f64) / ratio as f64;
        let u = at / half_f;
        let v = if u.abs() >= 1.0 {
            0.0
        } else {
            let w_g = (-alpha * u * u).exp();
            let w_s = bessel_i0(beta * (1.0 - u * u).sqrt()) * inv_i0;
            2.0 * fc * sinc(2.0 * fc * at) * w_g * w_s
        };
        h[i] = v;
        h[2 * l - i] = v;
    }
    h
}

/// Exact linear discrete convolution of two finite prototypes via FFT.
fn convolve_fft(a: &[f64], b: &[f64]) -> Vec<f64> {
    let out_len = a.len() + b.len() - 1;
    let n = out_len.next_power_of_two().max(64);
    let mut planner = FftPlanner::new();
    let (fwd, inv) = (planner.plan_fft_forward(n), planner.plan_fft_inverse(n));
    let mut fa = vec![Complex::new(0.0, 0.0); n];
    let mut fb = vec![Complex::new(0.0, 0.0); n];
    for (dst, &v) in fa.iter_mut().zip(a) {
        dst.re = v;
    }
    for (dst, &v) in fb.iter_mut().zip(b) {
        dst.re = v;
    }
    fwd.process(&mut fa);
    fwd.process(&mut fb);
    for (x, y) in fa.iter_mut().zip(&fb) {
        *x *= *y;
    }
    inv.process(&mut fa);
    let scale = 1.0 / n as f64;
    fa[..out_len].iter().map(|c| c.re * scale).collect()
}

fn sinc(x: f64) -> f64 {
    if x == 0.0 { 1.0 } else { (PI * x).sin() / (PI * x) }
}

pub(super) fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, half) = (1.0, 1.0, x / 2.0);
    for k in 1..=60 {
        term *= half / k as f64;
        let t = term * term;
        sum += t;
        if t < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// The same frequency response with everything after the start, by way of the cepstrum,
/// with an explicit relative quadrature floor (`floor_rel`, e.g. `1e-14` for `-280 dB` prototypes).
fn minimum_phase_with_floor(h: &[f64], floor_rel: f64) -> Vec<f64> {
    let len = h.len();
    let n = (16 * len).next_power_of_two().clamp(4096, 1_048_576);
    let mut b = vec![Complex::new(0.0, 0.0); n];
    for (i, v) in h.iter().enumerate() {
        b[(n + i - len / 2) % n].re = *v;
    }
    let mut planner = FftPlanner::new();
    let (there, back) = (planner.plan_fft_forward(n), planner.plan_fft_inverse(n));
    there.process(&mut b);
    let peak = b.iter().map(|v| v.norm()).fold(0.0f64, f64::max).max(1e-18);
    let floor_sq = (peak * floor_rel).powi(2);
    for v in &mut b {
        let mag = (v.norm_sqr() + floor_sq).sqrt().max(1e-18);
        *v = Complex::new(mag.ln() / n as f64, 0.0);
    }
    back.process(&mut b);
    for i in 1..n / 2 {
        b[i] *= 2.0;
        b[n - i] = Complex::new(0.0, 0.0);
    }
    there.process(&mut b);
    for v in &mut b {
        *v = Complex::from_polar(v.re.min(40.0).exp() / n as f64, v.im);
    }
    back.process(&mut b);
    // Gentle 1.5% cosine tail fade eliminates truncation step without adding passband ripple
    let fade = (len / 64).max(4);
    let from = len - fade;
    (0..len).map(|i| b[i].re * if i < from { 1.0 } else { 0.5 * (1.0 + (PI * (i - from) as f64 / fade as f64).cos()) }).collect()
}

/// Every sample of `x` times its row, for `2 M` outputs at the same time. The outputs need the same
/// samples, so these are loaded only once, and the sums run side by side, which keeps both arithmetic
/// units of the processor busy.
#[inline(always)]
fn sums<const C: usize, const M: usize>(x: [&[f64]; C], rows: &[[D2; M]]) -> [[D2; M]; C] {
    let mut t = [[D2::new([0.0; 2]); M]; C];
    let x = x.map(|x| &x[..rows.len()]);
    for (k, r) in rows.chunks_exact(2).enumerate() {
        for (t, x) in t.iter_mut().zip(x) {
            let v = D2::new([x[2 * k], x[2 * k + 1]]);
            for i in 0..M {
                t[i] = t[i].plus::<0>(r[0][i], v).plus::<1>(r[1][i], v);
            }
        }
    }
    t
}

/// Turns rows of equal, even length, one for each output, into one row for each sample.
fn turned<const M: usize>(rows: &[Vec<f64>]) -> Vec<[D2; M]> {
    assert!(rows.len() == 2 * M && rows[0].len() % 2 == 0);
    (0..rows[0].len()).map(|k| std::array::from_fn(|i| D2::new([rows[2 * i][k], rows[2 * i + 1][k]]))).collect()
}

/// `sum a(i) b(i)` using 4-way unrolled `D2` (`float64x2_t` NEON FMA on ARM64).
#[inline]
fn dot(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let mut t0 = D2::splat(0.0);
    let mut t1 = D2::splat(0.0);
    let mut t2 = D2::splat(0.0);
    let mut t3 = D2::splat(0.0);
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut i = 0usize;
    unsafe {
        while i + 8 <= n {
            t0 = t0.fma(D2::load(a_ptr.add(i)), D2::load(b_ptr.add(i)));
            t1 = t1.fma(D2::load(a_ptr.add(i + 2)), D2::load(b_ptr.add(i + 2)));
            t2 = t2.fma(D2::load(a_ptr.add(i + 4)), D2::load(b_ptr.add(i + 4)));
            t3 = t3.fma(D2::load(a_ptr.add(i + 6)), D2::load(b_ptr.add(i + 6)));
            i += 8;
        }
        while i + 2 <= n {
            t0 = t0.fma(D2::load(a_ptr.add(i)), D2::load(b_ptr.add(i)));
            i += 2;
        }
    }
    let sum = t0.add(t1).add(t2.add(t3));
    let mut acc = sum.lane0() + sum.lane1();
    while i < n {
        acc = a[i].mul_add(b[i], acc);
        i += 1;
    }
    acc
}

/// Dual-phase complex multiply-accumulate:
/// `w0[k] += x[k] * h0[k]` and `w1[k] += x[k] * h1[k]` in a single pass over `x`,
/// halving L2/memory bandwidth for `past` spectra and using ARM64 NEON `vld2q_f64`/`vfmaq_f64`.
#[inline]
fn cmac_dual(
    w0: &mut [Complex<f64>],
    w1: &mut [Complex<f64>],
    x: &[Complex<f64>],
    h0: &[Complex<f64>],
    h1: &[Complex<f64>],
) {
    let n = w0.len().min(w1.len()).min(x.len()).min(h0.len()).min(h1.len());
    #[cfg(target_arch = "aarch64")]
    {
        use core::arch::aarch64::*;
        let mut i = 0usize;
        unsafe {
            let x_ptr = x.as_ptr() as *const f64;
            let h0_ptr = h0.as_ptr() as *const f64;
            let h1_ptr = h1.as_ptr() as *const f64;
            let w0_ptr = w0.as_mut_ptr() as *mut f64;
            let w1_ptr = w1.as_mut_ptr() as *mut f64;
            while i + 2 <= n {
                let off = 2 * i;
                let xv = vld2q_f64(x_ptr.add(off));
                let h0v = vld2q_f64(h0_ptr.add(off));
                let h1v = vld2q_f64(h1_ptr.add(off));
                let w0v = vld2q_f64(w0_ptr.add(off));
                let w1v = vld2q_f64(w1_ptr.add(off));

                let w0_re = vfmsq_f64(vfmaq_f64(w0v.0, xv.0, h0v.0), xv.1, h0v.1);
                let w0_im = vfmaq_f64(vfmaq_f64(w0v.1, xv.0, h0v.1), xv.1, h0v.0);
                let w1_re = vfmsq_f64(vfmaq_f64(w1v.0, xv.0, h1v.0), xv.1, h1v.1);
                let w1_im = vfmaq_f64(vfmaq_f64(w1v.1, xv.0, h1v.1), xv.1, h1v.0);

                vst2q_f64(w0_ptr.add(off), float64x2x2_t(w0_re, w0_im));
                vst2q_f64(w1_ptr.add(off), float64x2x2_t(w1_re, w1_im));
                i += 2;
            }
        }
        while i < n {
            let xv = x[i];
            let h0v = h0[i];
            let h1v = h1[i];
            w0[i].re = xv.im.mul_add(-h0v.im, xv.re.mul_add(h0v.re, w0[i].re));
            w0[i].im = xv.im.mul_add(h0v.re, xv.re.mul_add(h0v.im, w0[i].im));
            w1[i].re = xv.im.mul_add(-h1v.im, xv.re.mul_add(h1v.re, w1[i].re));
            w1[i].im = xv.im.mul_add(h1v.re, xv.re.mul_add(h1v.im, w1[i].im));
            i += 1;
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        for i in 0..n {
            let xv = x[i];
            w0[i] += xv * h0[i];
            w1[i] += xv * h1[i];
        }
    }
}

/// Everything about a filter that can be shared and kept.
///
/// The filter itself only doubles the rate: it makes every fourth of the samples that 8 times the rate
/// needs, exactly as it would for that rate. Nothing but its remains is left above the audible range then,
/// so short filters can fill in the others, which saves most of the work.
pub struct Design {
    ratio: usize,
    /// Input samples that the output is behind.
    after: usize,
    kind: Shape,
}

enum Shape {
    /// For sums: what each sample adds to both outputs, oldest first.
    Sums(Vec<D2>),
    /// The rows in parts of one block, as spectra.
    Spectra { block: usize, parts: usize, rows: Vec<Vec<Complex<f64>>>, there: Arc<dyn Fft<f64>>, back: Arc<dyn Fft<f64>> },
}

type Kept = Vec<(Filter, usize, Arc<Design>)>;
static KEPT: Mutex<Kept> = Mutex::new(Vec::new());

/// The million-tap filter takes a moment, so the last ones are kept.
pub fn design(filter: Filter, ratio: usize) -> Arc<Design> {
    let mut kept = locked(&KEPT);
    if let Some(d) = kept.iter().find(|k| (k.0, k.1) == (filter, ratio)) {
        return d.2.clone();
    }
    // Every filter runs as 2x first-stage (followed by 200 dB half-band Doublers for 4x/8x).
    let Rows { mut rows, after } = filter.rows(2);
    let kind = match filter.block() {
        None => {
            for r in &mut rows {
                // Zeros for the oldest ones, up to a multiple of what is added in one go
                r.resize(r.len().next_multiple_of(8), 0.0);
                r.reverse();
            }
            Shape::Sums(rows[0].iter().zip(&rows[1]).map(|(a, b)| D2::new([*a, *b])).collect())
        }
        Some(block) => {
            let mut planner = FftPlanner::new();
            let (there, back) = (planner.plan_fft_forward(2 * block), planner.plan_fft_inverse(2 * block));
            let parts = rows[0].len().div_ceil(block);
            let spectra = |row: Vec<f64>| {
                let mut all = vec![Complex::new(0.0, 0.0); parts * 2 * block];
                for (part, s) in row.chunks(block).zip(all.chunks_exact_mut(2 * block)) {
                    for (s, v) in s.iter_mut().zip(part) {
                        s.re = v / (2 * block) as f64;
                    }
                    there.process(s);
                }
                all
            };
            Shape::Spectra { block, parts, rows: rows.into_iter().map(spectra).collect(), there, back }
        }
    };
    let d = Arc::new(Design { ratio, after, kind });
    if kept.len() >= 4 {
        kept.remove(0);
    }
    kept.push((filter, ratio, d.clone()));
    d
}

/// Raises the sample rate of both channels.
pub struct Upsampler {
    design: Arc<Design>,
    /// Output of the filter that belongs to the time before the first sample.
    skip: usize,
    /// What the filter made, at twice the rate, and what raises that further, for each channel.
    twice: [Vec<f64>; 2],
    doublers: [Vec<Doubler>; 2],
    /// For sums: the samples before the next one. For spectra: the block that fills up.
    held: [Vec<f64>; 2],
    window: Vec<Complex<f64>>,
    /// Spectra of the last blocks, the newest at `newest`.
    past: Vec<Vec<Complex<f64>>>,
    newest: usize,
    work: [Vec<Complex<f64>>; 2],
    scratch: Vec<Complex<f64>>,
}

impl Upsampler {
    pub fn new(design: Arc<Design>) -> Self {
        let none = Complex::new(0.0, 0.0);
        let (held, size, parts, scratch) = match &design.kind {
            Shape::Sums(r) => (vec![0.0; r.len() - 1], 0, 0, 0),
            Shape::Spectra { block, parts, there, back, .. } => {
                (Vec::new(), 2 * block, *parts, there.get_inplace_scratch_len().max(back.get_inplace_scratch_len()))
            }
        };
        Self {
            skip: design.after * 2,
            twice: Default::default(),
            doublers: [0, 1].map(|_| [(4, 14), (8, 9)].into_iter().filter(|d| d.0 <= design.ratio).map(|d| Doubler::new(d.1)).collect()),
            held: [held.clone(), held],
            window: vec![none; size],
            past: vec![vec![none; size]; parts],
            newest: 0,
            work: [vec![none; size], vec![none; size]],
            scratch: vec![none; scratch],
            design,
        }
    }

    /// Adds what can be calculated to `out`. The first sample there belongs to the first one of `x`.
    pub fn run(&mut self, x: [&[f64]; 2], out: &mut [Vec<f64>; 2]) {
        let design = self.design.clone();
        match &design.kind {
            Shape::Sums(rows) => self.sums(rows, x),
            Shape::Spectra { block, .. } => {
                let mut at = 0;
                while at < x[0].len() {
                    let n = (block - self.held[0].len()).min(x[0].len() - at);
                    for (h, x) in self.held.iter_mut().zip(x) {
                        h.extend_from_slice(&x[at..at + n]);
                    }
                    at += n;
                    if self.held[0].len() == *block {
                        self.block(&design);
                    }
                }
            }
        }
        let n = self.skip.min(self.twice[0].len());
        self.skip -= n;
        for ((twice, doublers), out) in self.twice.iter_mut().zip(&mut self.doublers).zip(out) {
            twice.drain(..n);
            match &mut doublers[..] {
                [] => out.extend_from_slice(twice),
                [a] => a.run(twice, out),
                [a, b, ..] => {
                    let mut four = std::mem::take(&mut a.made);
                    a.run(twice, &mut four);
                    b.run(&four, out);
                    four.clear();
                    a.made = four;
                }
            }
            twice.clear();
        }
    }

    /// Both channels need the same taps, so these are loaded only once. Several sums run side by side,
    /// because each addition has to wait for the one before.
    fn sums(&mut self, rows: &[D2], x: [&[f64]; 2]) {
        for (held, x) in self.held.iter_mut().zip(x) {
            held.extend_from_slice(x);
        }
        let [left, right] = &self.held;
        for (l, r) in left.windows(rows.len()).zip(right.windows(rows.len())) {
            let mut t = [[D2::new([0.0; 2]); 4]; 2];
            for ((h, l), r) in rows.chunks_exact(8).zip(l.chunks_exact(8)).zip(r.chunks_exact(8)) {
                for (t, x) in t.iter_mut().zip([l, r]) {
                    for i in 0..4 {
                        let vx = D2::new([x[2 * i], x[2 * i + 1]]);
                        t[i] = t[i].plus::<0>(h[2 * i], vx).plus::<1>(h[2 * i + 1], vx);
                    }
                }
            }
            for (twice, [a, b, c, d]) in self.twice.iter_mut().zip(t) {
                twice.extend_from_slice(&a.add(b).add(c.add(d)).array());
            }
        }
        self.held.iter_mut().for_each(|h| drop(h.drain(..x[0].len())));
    }

    /// Overlap-save with the filter in parts. Both channels go through together as real and imaginary.
    fn block(&mut self, design: &Design) {
        let Shape::Spectra { block, parts, rows, there, back } = &design.kind else { return };
        let (block, parts) = (*block, *parts);
        self.window.copy_within(block.., 0);
        for (i, w) in self.window[block..].iter_mut().enumerate() {
            *w = Complex::new(self.held[0][i], self.held[1][i]);
        }
        self.held.iter_mut().for_each(|h| h.clear());
        self.newest = (self.newest + parts - 1) % parts;
        self.past[self.newest].copy_from_slice(&self.window);
        there.process_with_scratch(&mut self.past[self.newest], &mut self.scratch);
        let from = self.twice[0].len();
        self.twice.iter_mut().for_each(|o| o.resize(from + block * 2, 0.0));
        let [work0, work1] = &mut self.work;
        work0.fill(Complex::new(0.0, 0.0));
        work1.fill(Complex::new(0.0, 0.0));
        let fft_len = 2 * block;
        let row0 = &rows[0];
        let row1 = &rows[1];
        for i in 0..parts {
            let x = &self.past[(self.newest + i) % parts];
            let off = i * fft_len;
            cmac_dual(work0, work1, x, &row0[off..off + fft_len], &row1[off..off + fft_len]);
        }
        back.process_with_scratch(work0, &mut self.scratch);
        back.process_with_scratch(work1, &mut self.scratch);
        for i in 0..block {
            let v0 = work0[block + i];
            let v1 = work1[block + i];
            let dst = from + i * 2;
            self.twice[0][dst] = v0.re;
            self.twice[0][dst + 1] = v1.re;
            self.twice[1][dst] = v0.im;
            self.twice[1][dst + 1] = v1.im;
        }
    }
}

/// Doubles the rate of one channel that has nothing of importance in the upper half of its band. Every
/// other output is a sample as it came, the ones between are sums over `2 pairs` samples.
struct Doubler {
    /// Taps on one side of the output, the nearest first.
    taps: Vec<f64>,
    held: Vec<f64>,
    /// Room for the output when another one follows.
    made: Vec<f64>,
}

impl Doubler {
    fn new(pairs: usize) -> Self {
        // For 200 dB
        const BETA: f64 = 21.1;
        let window = |u: f64| bessel_i0(BETA * (1.0 - u * u).sqrt()) / bessel_i0(BETA);
        let mut taps: Vec<f64> = (0..pairs).map(|k| k as f64 + 0.5).map(|x| sinc(x) * window(x / pairs as f64)).collect();
        let sum: f64 = 2.0 * taps.iter().sum::<f64>();
        taps.iter_mut().for_each(|t| *t /= sum);
        Self { taps, held: vec![0.0; pairs - 1], made: Vec::new() }
    }

    fn run(&mut self, x: &[f64], out: &mut Vec<f64>) {
        /// Sums that run side by side.
        const M: usize = 4;
        let pairs = self.taps.len();
        self.held.extend_from_slice(x);
        let held = &self.held[..];
        let count = (held.len() + 1).saturating_sub(2 * pairs);
        out.reserve(2 * count);
        let mut at = 0;
        while at + 2 * M <= count {
            let x = &held[at..at + 2 * pairs + 2 * M - 1];
            let mut t = [D2::new([0.0; 2]); M];
            for (k, h) in self.taps.chunks(2).enumerate() {
                let h = D2::new([h[0], h.get(1).copied().unwrap_or(0.0)]);
                for (i, t) in t.iter_mut().enumerate() {
                    let two = |j: usize| D2::new([x[2 * i + j], x[2 * i + j + 1]]);
                    let (before, after) = (pairs - 1 - 2 * k, pairs + 2 * k);
                    *t = t.plus::<0>(two(before).add(two(after)), h);
                    if 2 * k + 1 < pairs {
                        *t = t.plus::<1>(two(before - 1).add(two(after + 1)), h);
                    }
                }
            }
            let mut both = [0.0; 4 * M];
            for (i, t) in t.iter().enumerate() {
                let [a, b] = t.array();
                both[4 * i..4 * i + 4].copy_from_slice(&[x[pairs - 1 + 2 * i], a, x[pairs + 2 * i], b]);
            }
            out.extend_from_slice(&both);
            at += 2 * M;
        }
        for at in at..count {
            let x = &held[at..at + 2 * pairs];
            out.push(x[pairs - 1]);
            out.push(self.taps.iter().enumerate().map(|(k, h)| h * (x[pairs - 1 - k] + x[pairs + k])).sum());
        }
        self.held.drain(..count);
    }
}

/// The second step on the way to DSD, for one channel: from 8 to 32 times the source's rate. 0.90 of the
/// band passes, and the images of the first step end up 135 dB lower.
const IMAGE_FILTER: [[f64; 16]; 4] = [
    [3.902398667644351e-05, -0.0005449488053999678, 0.003349829776353049, -0.012482504952381348, 0.03211986003600738, -0.060969733743550115, 0.0884886122284752, 0.8999997229476387, 0.0884886122284752, -0.060969733743550115, 0.03211986003600738, -0.012482504952381348, 0.003349829776353049, -0.0005449488053999678, 3.902398667644351e-05, -0.0],
    [2.110826861784905e-05, -0.0003109641878706763, 0.001713451245768298, -0.005016032759759007, 0.007158052755876339, 0.006441806258298555, -0.08257274713968603, 0.8214728080458402, 0.3409992933410603, -0.12759003485539483, 0.050767648909425776, -0.01631423447070434, 0.0036954936488577616, -0.0004889447400400011, 2.311615393717503e-05, 1.7952577258708638e-07],
    [5.63409162137602e-06, -8.54306681026664e-05, 0.0002307122467450504, 0.0010791028419561944, -0.010631728746928831, 0.04584241422848883, -0.14885653612815916, 0.6124158321343792, 0.6124158321343792, -0.14885653612815916, 0.04584241422848883, -0.010631728746928831, 0.0010791028419561944, 0.0002307122467450504, -8.54306681026664e-05, 5.63409162137602e-06],
    [1.7952577258708638e-07, 2.311615393717503e-05, -0.0004889447400400011, 0.0036954936488577616, -0.01631423447070434, 0.050767648909425776, -0.12759003485539483, 0.3409992933410603, 0.8214728080458402, -0.08257274713968603, 0.006441806258298555, 0.007158052755876339, -0.005016032759759007, 0.001713451245768298, -0.0003109641878706763, 2.110826861784905e-05],
];

/// From 384 kHz to 1411.2 kHz, for sources of 48 kHz and a DAC that takes only multiples of 44.1 kHz.
const CROSS: (usize, usize) = (147, 40);
const CROSS_TAPS: usize = 48;
const CROSS_BETA: f64 = 16.5;

pub struct Second {
    rows: Steps,
    held: Vec<f64>,
}

enum Steps {
    Four(Vec<[D2; 2]>),
    /// The next output is made of the inputs from the first one held, with row `row`.
    Cross { rows: Vec<Vec<f64>>, row: usize },
}

impl Second {
    pub fn new(cross: bool) -> Self {
        if !cross {
            let rows = turned(&IMAGE_FILTER.map(|r| r.to_vec()));
            return Self { held: vec![0.0; rows.len() / 2 - 1], rows: Steps::Four(rows) };
        }
        let half = (CROSS_TAPS / 2) as f64;
        let top = bessel_i0(CROSS_BETA);
        let row = |p: usize| {
            let r: Vec<f64> = (0..CROSS_TAPS)
                .map(|i| {
                    let at = p as f64 / CROSS.0 as f64 - (i as f64 - half + 1.0);
                    sinc(0.80 * at) * bessel_i0(CROSS_BETA * (1.0 - (at / half).powi(2)).max(0.0).sqrt()) / top
                })
                .collect();
            let sum: f64 = r.iter().sum();
            r.into_iter().map(|v| v / sum).collect()
        };
        Self { held: vec![0.0; CROSS_TAPS / 2 - 1], rows: Steps::Cross { rows: (0..CROSS.0).map(row).collect(), row: 0 } }
    }

    pub fn run(&mut self, x: &[f64], out: &mut Vec<f64>) {
        self.held.extend_from_slice(x);
        let mut at = 0;
        match &mut self.rows {
            Steps::Four(rows) => {
                out.reserve(4 * x.len());
                for w in self.held.windows(rows.len()) {
                    out.extend_from_slice(sums([w], rows)[0].map(|t| t.array()).as_flattened());
                    at += 1;
                }
            }
            Steps::Cross { rows, row } => {
                while at + CROSS_TAPS <= self.held.len() {
                    out.push(dot(&self.held[at..at + CROSS_TAPS], &rows[*row]));
                    *row += CROSS.1;
                    if *row >= CROSS.0 {
                        *row -= CROSS.0;
                        at += 1;
                    }
                }
            }
        }
        self.held.drain(..at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Level of a filter at a frequency, as a part of the source's rate, in dB. `row A` at a time is
    /// what an impulse gives.
    fn level(filter: Filter, ratio: usize, f: f64) -> f64 {
        let rows = filter.rows(ratio).rows;
        let mut sum = Complex::new(0.0, 0.0);
        for (p, r) in rows.iter().enumerate() {
            for (k, v) in r.iter().enumerate() {
                sum += Complex::from_polar(*v, -2.0 * PI * f * (k as f64 + p as f64 / ratio as f64));
            }
        }
        20.0 * (sum.norm() / ratio as f64).max(1e-15).log10()
    }

    #[test]
    fn the_filters_keep_the_music_and_remove_its_images() {
        // Every filter matches its rooPlayer passband flatness & stopband attenuation targets
        for (filter, flat, from, below) in [
            (Filter::RooGaussPro, 20_000.0, 22_050.0, -260.0),
            (Filter::RooGaussProMid, 20_000.0, 22_050.0, -260.0),
            (Filter::HqpPsgLongMp, 20_000.0, 22_050.0, -270.0),
            (Filter::SmoothLinear, 17_000.0, 24_100.0, -70.0),
            (Filter::SmoothMin, 17_000.0, 24_100.0, -70.0),
            (Filter::PolyExt3, 21_000.0, 21_600.0, -250.0),
        ] {
            let at = |hz: f64| level(filter, 2, hz / 44_100.0);
            assert!([20.0, 1000.0, flat].iter().all(|f| at(*f).abs() < 0.01), "{filter:?}: {}", at(flat));
            for f in [from, from + 777.0, 30_000.0, 43_000.0] {
                assert!(at(f) < below, "{filter:?} at {f}: {}", at(f));
            }
        }
        let sm = |hz: f64| level(Filter::RooGaussShortMid, 2, hz / 44_100.0);
        assert!(sm(19_000.0).abs() < 0.01 && sm(20_000.0) > -0.35 && sm(22_050.0) < -165.0 && sm(24_000.0) < -240.0,
            "RooGaussShortMid: 20k={}, 22.05k={}, 24k={}", sm(20_000.0), sm(22_050.0), sm(24_000.0));
        let at = |hz: f64| level(Filter::SincM, 2, hz / 44_100.0);
        assert!(at(22_000.0).abs() < 0.01 && at(22_051.0) < -220.0, "{} {}", at(22_000.0), at(22_051.0));
    }

    #[test]
    fn report_upgraded_filter_metrics() {
        for filter in Filter::ALL {
            let at = |hz: f64| level(filter, 2, hz / 44_100.0);
            println!(
                "{filter:?}: 20k={:+.4}dB  22.05k={:.1}dB  24k={:.1}dB  30k={:.1}dB",
                at(20_000.0),
                at(22_050.0),
                at(24_000.0),
                at(30_000.0)
            );
        }
        // Verify HqpPsgLongMp peak is near start (strictly minimum-phase)
        let r = Filter::HqpPsgLongMp.rows(2).rows;
        let peak = r[0].iter().chain(&r[1]).fold(0.0f64, |m, v| m.max(v.abs()));
        assert!(r[0][..16].iter().chain(&r[1][..16]).any(|v| v.abs() == peak));
    }

    #[test]
    fn minimum_phase_starts_with_its_peak() {
        let r = Filter::SmoothMin.rows(2).rows;
        let peak = r[0].iter().chain(&r[1]).fold(0.0f64, |m, v| m.max(v.abs()));
        assert!(r[0][..12].iter().chain(&r[1][..12]).any(|v| v.abs() == peak));
    }

    #[test]
    fn retired_filter_ids_deserialize_cleanly() {
        for (old, expected) in [
            ("\"precise-linear\"", Filter::RooGaussPro),
            ("\"gauss-long\"", Filter::RooGaussPro),
            ("\"wide\"", Filter::RooGaussPro),
            ("\"precise-min\"", Filter::HqpPsgLongMp),
            ("\"apodizing\"", Filter::PolyExt3),
            ("\"sinc-l\"", Filter::SincM),
        ] {
            let parsed: Filter = serde_json::from_str(old).expect(old);
            assert_eq!(parsed, expected, "{old}");
        }
    }

    #[test]
    fn two_steps_give_the_same_as_one() {
        // Music only, up to 20 kHz; for the smooth filters their own images are the limit
        let x: Vec<f64> = (0..4000).map(|i| i as f64 / 44_100.0 * 2.0 * PI).map(|t| 0.3 * (t * 997.0).sin() + 0.2 * (t * 11_000.0).cos() + 0.2 * (t * 19_500.0).sin()).collect();
        for (filter, ratio, below) in [
            (Filter::RooGaussPro, 4, 1e-9),
            (Filter::RooGaussPro, 8, 1e-9),
            (Filter::SmoothLinear, 8, 3e-4),
        ] {
            let mut up = Upsampler::new(design(filter, ratio));
            let mut out: [Vec<f64>; 2] = Default::default();
            x.chunks(333).for_each(|x| up.run([x, x], &mut out));
            let Rows { rows, after } = filter.rows(ratio);
            let most = (2000 * ratio..2100 * ratio)
                .map(|i| {
                    let want: f64 = rows[i % ratio].iter().enumerate().map(|(k, h)| h * x[i / ratio + after - k]).sum();
                    (out[0][i] - want).abs()
                })
                .fold(0.0, f64::max);
            println!("{filter:?} {ratio}: {most:.1e}");
            assert!(most < below, "{filter:?} {ratio}: {most}");
        }
    }

    #[test]
    fn spectra_give_the_same_as_sums_in_blocks_of_any_size() {
        let mut seed = 1u64;
        let mut noise = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 40) as f64 / 16_777_216.0 - 0.5
        };
        let x: [Vec<f64>; 2] = [0, 1].map(|_| (0..12_000).map(|_| noise()).collect());
        let mut up = Upsampler::new(design(Filter::PolyExt3, 2));
        let mut out: [Vec<f64>; 2] = Default::default();
        let mut at = 0;
        for n in [1usize, 441, 2048, 5000, 7].into_iter().cycle() {
            let to = (at + n).min(12_000);
            up.run([&x[0][at..to], &x[1][at..to]], &mut out);
            at = to;
            if at == 12_000 {
                break;
            }
        }
        let rows = Filter::PolyExt3.rows(2);
        assert!(out[0].len() > 14_000);
        for i in [0usize, 1, 4099, 12_387, out[0].len() - 1] {
            for c in 0..2 {
                // Tap `k` weighs the sample `k - after` before
                let want: f64 = rows.rows[i % 2].iter().enumerate().map(|(k, h)| h * (i / 2 + rows.after).checked_sub(k).and_then(|j| x[c].get(j)).unwrap_or(&0.0)).sum();
                assert!((out[c][i] - want).abs() < 1e-12, "{i}: {} {want}", out[c][i]);
            }
        }
    }
}
