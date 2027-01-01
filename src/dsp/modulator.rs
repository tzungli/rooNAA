//! Delta-sigma modulators for DSD64–DSD512, ported directly from `rooPlayer`'s `roo-dsp`.
#![allow(dead_code)]
//!
//! Includes all 6 canonical `rooPlayer` modulators:
//! - `Sdm5`: 5th-order CIFF-R + OSR-adaptive leak + ISI transition-density servo + 2nd-order HP Gauss dither
//! - `Sdm7`: 7th-order CIFF-R + OSR-adaptive leak + ISI transition-density servo + 2nd-order HP Gauss dither
//! - `Ec5`: ASDM5EC-super 512+fs (`M=8` at DSD64/128, `M=4` at DSD256/512, `L=63` Trellis + `TerminalCost<5>`)
//! - `Ec7`: ASDM7EC-super 512+fs (`M=8` at DSD64/128, `M=4` at DSD256/512, `L=63` Trellis + `TerminalCost<7>`)
//! - `Mash7`: MASH-7 7+7 pipelined two-stage CIFF-7 + 63-tap Gaussian FIR + dual-band Trellis
//! - `Cascade7`: CASCADE-7 7-stage cascaded leaky-integrator ΔΣ + symplectic Chebyshev resonators

use serde::{Deserialize, Serialize};

use super::cascade7::CASCADE7_INPUT_SCALE;
use super::mash7::{dsd_integrator_leak_for_osr, MASH7_INPUT_SCALE};
use super::simd::{D2, F4};
use super::turbo::{DirectCascade7, FastEc5, FastEc7, FastSdm5, FastSdm7, Mash7Fast};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Sdm5,
    Sdm7,
    Ec5,
    Ec7,
    Mash7,
    Cascade7,
}

impl Kind {
    pub const ALL: [Self; 6] = [Self::Sdm5, Self::Sdm7, Self::Ec5, Self::Ec7, Self::Mash7, Self::Cascade7];

    pub fn scale(self) -> f64 {
        match self {
            Self::Sdm5 | Self::Ec5 => CIFFR_5_SCALE,
            Self::Sdm7 | Self::Ec7 => CIFFR_7_SCALE,
            Self::Mash7 => MASH7_INPUT_SCALE,
            Self::Cascade7 => CASCADE7_INPUT_SCALE,
        }
    }

    /// Output bit latency relative to an immediate-decision modulator (used by `cut.rs` for clickless fades).
    pub fn delay_bits(self) -> usize {
        match self {
            Self::Sdm5 | Self::Sdm7 | Self::Cascade7 => 0,
            Self::Ec5 | Self::Ec7 => 24,
            // 31-sample Stage-1 FIR half-length + 24-bit Stage-2 `Paths<7>` lookahead
            Self::Mash7 => 55,
        }
    }
}

pub const CIFFR_5_C: [f64; 5] = [0.5, 0.5, 0.4, 0.3, 0.15];
pub const CIFFR_5_SCALE: f64 = 0.50;
pub const CIFFR_5_CLAMP: f64 = 6.0;

pub const CIFFR_7_C: [f64; 7] = [0.4, 0.4, 0.3, 0.3, 0.2, 0.2, 0.1];
pub const CIFFR_7_SCALE: f64 = 0.48;
pub const CIFFR_7_CLAMP: f64 = 8.0;

pub const EC_BEAM_WIDTH: usize = 4;
pub const EC_MAX_BEAM: usize = 8;
pub const EC_TRACEBACK: u32 = 63;

/// Closed-loop Analog 1-Bit DAC Switch Asymmetry (ISI) Transition-Density Servo parameters.
pub(crate) const ISI_TARGET_TR_SDM: f64 = 0.615;
pub(crate) const ISI_TARGET_TR_TRELLIS: f64 = 0.535;
pub(crate) const ISI_K_GAIN_SDM: f64 = 0.022;
pub(crate) const ISI_MAX_H_SDM: f64 = 0.14;
pub(crate) const ISI_MAX_H_TRELLIS: f64 = 0.13;
pub(crate) const ISI_TRELLIS_WEIGHT: f64 = 0.82;

const TRELLIS_STATE_LIMIT: f64 = 4.0;
const DSD_GAUSS_CLT_SCALE: f64 = (0.0125 * 0.707) / 37837.22;

#[inline(always)]
pub(crate) fn isi_trellis_k_for_osr(osr: f64) -> f64 {
    if osr < 96.0 {
        0.024
    } else if osr < 192.0 {
        0.020
    } else {
        0.016
    }
}

#[derive(Clone, Copy)]
pub struct Ciff5Coeffs {
    pub g1: f64,
    pub g2: f64,
    pub a: [f64; 5],
    pub leak: f64,
}

#[derive(Clone, Copy)]
pub struct Ciff7Coeffs {
    pub g1: f64,
    pub g2: f64,
    pub g3: f64,
    pub a: [f64; 7],
    pub leak: f64,
}

/// Terminal cost of the Ultra modulators (`Ec5` / `Ec7` / `Mash7` Stage 2).
#[derive(Clone, Copy)]
pub struct TerminalCost<const N: usize> {
    pub w: [[f64; N]; 2],
    pub b: [f64; 2],
    pub free: [f64; 2],
}

pub fn get_ciff5_params_for_osr(ratio: f64) -> Ciff5Coeffs {
    let leak = dsd_integrator_leak_for_osr(ratio);
    if ratio >= 384.0 {
        Ciff5Coeffs {
            g1: 2.6753e-5,
            g2: 1.8678e-4,
            a: [1.167550, 0.882446, 0.571927, 0.330361, 0.211115],
            leak,
        }
    } else if ratio >= 192.0 {
        Ciff5Coeffs {
            g1: 1.0701e-4,
            g2: 7.4710e-4,
            a: [1.167598, 0.882338, 0.571526, 0.329978, 0.210111],
            leak,
        }
    } else if ratio >= 96.0 {
        Ciff5Coeffs {
            g1: 4.2805e-4,
            g2: 2.9883e-3,
            a: [1.167792, 0.881907, 0.569920, 0.328447, 0.206106],
            leak,
        }
    } else {
        Ciff5Coeffs {
            g1: 1.7121e-3,
            g2: 1.1952e-2,
            a: [1.168565, 0.880190, 0.563485, 0.322320, 0.190215],
            leak,
        }
    }
}

pub fn get_ciff7_params_for_osr(ratio: f64) -> Ciff7Coeffs {
    let leak = dsd_integrator_leak_for_osr(ratio);
    if ratio >= 384.0 {
        Ciff7Coeffs {
            g1: 1.9437e-5,
            g2: 9.4667e-5,
            g3: 2.9441e-4,
            a: [1.388919, 1.223895, 1.003589, 0.595969, 0.380464, 0.162117, 0.072051],
            leak,
        }
    } else if ratio >= 192.0 {
        Ciff7Coeffs {
            g1: 7.7748e-5,
            g2: 3.7867e-4,
            g3: 1.1776e-3,
            a: [1.389009, 1.223628, 1.002543, 0.594685, 0.378470, 0.161060, 0.070423],
            leak,
        }
    } else if ratio >= 96.0 {
        Ciff7Coeffs {
            g1: 3.1099e-4,
            g2: 1.5146e-3,
            g3: 4.7103e-3,
            a: [1.389371, 1.222558, 0.998359, 0.589548, 0.370519, 0.156853, 0.064007],
            leak,
        }
    } else {
        Ciff7Coeffs {
            g1: 1.2439e-3,
            g2: 6.0581e-3,
            g3: 1.8839e-2,
            a: [1.390815, 1.218295, 0.981571, 0.568986, 0.339084, 0.140386, 0.039812],
            leak,
        }
    }
}

pub fn get_asdm5ec_super512_params_for_osr(ratio: f64) -> (Ciff5Coeffs, TerminalCost<5>) {
    let leak = dsd_integrator_leak_for_osr(ratio);
    if ratio >= 384.0 {
        let p = Ciff5Coeffs {
            g1: 2.314086e-5,
            g2: 1.727497e-4,
            a: [1.476273, 1.143898, 1.443468, 0.556438, 1.535153],
            leak,
        };
        let terminal = TerminalCost {
            w: [
                [7.416916, 6.183784, 4.844527, 2.731201, 3.643603],
                [0.810953, 3.090492, 4.446254, 2.600235, 5.427743],
            ],
            b: [3.708462, 0.405477],
            free: [5.654061, 2.932277],
        };
        (p, terminal)
    } else if ratio >= 192.0 {
        let p = Ciff5Coeffs {
            g1: 9.256321e-5,
            g2: 6.909942e-4,
            a: [1.476773, 1.144680, 1.445096, 0.557084, 1.537086],
            leak,
        };
        let terminal = TerminalCost {
            w: [
                [7.419636, 6.185463, 4.848151, 2.732770, 3.647596],
                [0.815438, 3.094864, 4.453937, 2.604400, 5.438641],
            ],
            b: [3.709822, 0.407719],
            free: [5.642650, 2.907582],
        };
        (p, terminal)
    } else if ratio >= 96.0 {
        let p = Ciff5Coeffs {
            g1: 3.702494e-4,
            g2: 2.763905e-3,
            a: [1.478769, 1.147808, 1.451621, 0.559678, 1.544847],
            leak,
        };
        let terminal = TerminalCost {
            w: [
                [7.429962, 6.203530, 4.867415, 2.744176, 3.658530],
                [0.813694, 3.099411, 4.469049, 2.612764, 5.456997],
            ],
            b: [3.714985, 0.406847],
            free: [5.651616, 2.925978],
        };
        (p, terminal)
    } else {
        let p = Ciff5Coeffs {
            g1: 1.480943e-3,
            g2: 1.105448e-2,
            a: [1.482903, 1.153478, 1.460985, 0.562286, 1.541802],
            leak,
        };
        let terminal = TerminalCost {
            w: [
                [7.442440, 6.220012, 4.881799, 2.740500, 3.623454],
                [0.812483, 3.104261, 4.487334, 2.608794, 5.424849],
            ],
            b: [3.721224, 0.406242],
            free: [5.667273, 2.921530],
        };
        (p, terminal)
    }
}

pub fn get_asdm7ec_super512_params_for_osr(ratio: f64) -> (Ciff7Coeffs, TerminalCost<7>) {
    let leak = dsd_integrator_leak_for_osr(ratio);
    if ratio >= 384.0 {
        let p = Ciff7Coeffs {
            g1: 1.560771e-5,
            g2: 8.514199e-5,
            g3: 2.754698e-4,
            a: [1.698021, 1.932226, 2.359742, 1.691829, 1.757485, 0.840828, 1.186154],
            leak,
        };
        let terminal = TerminalCost {
            w: [
                [27.997084, 29.042265, 28.717284, 19.899499, 16.677424, 8.546941, 8.529664],
                [3.113464, 15.404388, 24.475066, 20.367397, 20.731335, 10.987636, 13.490645],
            ],
            b: [11.198845, 1.245387],
            free: [16.899422, 8.606800],
        };
        (p, terminal)
    } else if ratio >= 192.0 {
        let p = Ciff7Coeffs {
            g1: 6.243076e-5,
            g2: 3.405665e-4,
            g3: 1.101871e-3,
            a: [1.698883, 1.934295, 2.363504, 1.695009, 1.759966, 0.842087, 1.186087],
            leak,
        };
        let terminal = TerminalCost {
            w: [
                [28.009425, 29.060477, 28.743826, 19.919760, 16.683047, 8.551440, 8.512988],
                [3.128292, 15.431931, 24.519898, 20.403686, 20.757107, 11.000362, 13.483878],
            ],
            b: [11.203781, 1.251318],
            free: [16.876719, 8.552989],
        };
        (p, terminal)
    } else if ratio >= 96.0 {
        let p = Ciff7Coeffs {
            g1: 2.497219e-4,
            g2: 1.362243e-3,
            g3: 4.407364e-3,
            a: [1.702280, 1.942450, 2.378325, 1.707522, 1.769565, 0.846933, 1.185429],
            leak,
        };
        let terminal = TerminalCost {
            w: [
                [28.062443, 29.176427, 28.902640, 20.039315, 16.734890, 8.584503, 8.457378],
                [3.117251, 15.458106, 24.625097, 20.504228, 20.823158, 11.033183, 13.431801],
            ],
            b: [11.224989, 1.246902],
            free: [16.900840, 8.599895],
        };
        (p, terminal)
    } else {
        let p = Ciff7Coeffs {
            g1: 9.988688e-4,
            g2: 5.448600e-3,
            g3: 1.762752e-2,
            a: [1.715089, 1.973319, 2.434438, 1.754647, 1.803254, 0.863544, 1.177134],
            leak,
        };
        let terminal = TerminalCost {
            w: [
                [28.259857, 29.585041, 29.467682, 20.459195, 16.881940, 8.680890, 8.191503],
                [3.116775, 15.606362, 25.067865, 20.901875, 21.068405, 11.144425, 13.198658],
            ],
            b: [11.303954, 1.246711],
            free: [17.000320, 8.621740],
        };
        (p, terminal)
    }
}

#[inline(always)]
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[derive(Debug, Clone, Copy)]
struct Xoshiro256PlusPlus {
    s: [u64; 4],
}

impl Xoshiro256PlusPlus {
    #[inline]
    fn from_seed(seed1: u64, seed2: u64) -> Self {
        let mut sm = seed1 ^ seed2.rotate_left(17) ^ 0x6a09_e667_f3bc_c908;
        let s0 = splitmix64(&mut sm);
        sm = sm.wrapping_add(seed2 ^ 0xbb67_ae85_84ca_a73b);
        let s1 = splitmix64(&mut sm);
        let s2 = splitmix64(&mut sm);
        let s3 = splitmix64(&mut sm);
        let mut state = [s0, s1, s2, s3];
        if state == [0, 0, 0, 0] {
            state[0] = 0x9e37_79b9_7f4a_7c15;
        }
        Self { s: state }
    }

    #[inline(always)]
    fn next_u64(&mut self) -> u64 {
        let result = self.s[0]
            .wrapping_add(self.s[3])
            .rotate_left(23)
            .wrapping_add(self.s[0]);

        let t = self.s[1] << 17;

        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];

        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);

        result
    }
}

#[inline(always)]
pub(crate) fn dsd_osr_dither_scale(osr: f64, is_trellis: bool) -> f64 {
    if is_trellis {
        if osr >= 384.0 {
            0.08
        } else if osr >= 192.0 {
            0.15
        } else if osr >= 96.0 {
            0.30
        } else {
            0.50
        }
    } else if osr >= 384.0 {
        0.25
    } else if osr >= 192.0 {
        0.40
    } else if osr >= 96.0 {
        0.65
    } else {
        1.00
    }
}

/// 2nd-order high-pass `(1 - z^-1)^2` Irwin-Hall Gaussian dither scaled by `d_scale`.
#[inline(always)]
fn next_reg_hp_gauss(
    rng: &mut Xoshiro256PlusPlus,
    prev1: &mut f64,
    prev2: &mut f64,
    d_scale: f64,
) -> f64 {
    let x = rng.next_u64();
    let sum = (x as i16 as i32)
        + ((x >> 16) as i16 as i32)
        + ((x >> 32) as i16 as i32)
        + ((x >> 48) as i16 as i32);
    let g = (sum as f64) * DSD_GAUSS_CLT_SCALE;
    let hp2 = (g - 2.0 * *prev1 + *prev2) * (0.4082482904638631 * d_scale);
    *prev2 = *prev1;
    *prev1 = g;
    hp2
}

#[inline(always)]
pub(crate) fn soft_knee_dsd_msa(x: f64) -> f64 {
    let ax = x.abs();
    if ax <= 0.72 {
        x
    } else {
        let d = ax - 0.72;
        let out = 0.72 + (0.06 * d) / (0.06 + d);
        out.copysign(x)
    }
}

/// Stateful cubic Hermite interpolator producing `width` DSD samples per 32x input sample
/// using 3 additions per bit (forward finite differences).
struct Curve {
    x: [f64; 3],
    scale: f64,
    apply_soft_knee: bool,
}

impl Curve {
    #[inline(always)]
    fn next(&mut self, sample: f64, step: f64) -> [f64; 4] {
        let v = if self.apply_soft_knee { soft_knee_dsd_msa(sample) } else { sample };
        let p3 = v * self.scale;
        let [p0, p1, p2] = self.x;
        self.x = [p1, p2, p3];
        let m1 = 0.5 * (p2 - p0);
        let m2 = 0.5 * (p3 - p1);
        let a = (2.0 * (p1 - p2) + m1 + m2) * step * step * step;
        let b = (3.0 * (p2 - p1) - 2.0 * m1 - m2) * step * step;
        let c = m1 * step;
        [p1, a + b + c, 6.0 * a + 2.0 * b, 6.0 * a]
    }
}

#[derive(Clone, Copy)]
struct DitherState {
    rng: Xoshiro256PlusPlus,
    prev_gauss: f64,
    prev_gauss2: f64,
    isi_h: f64,
}

impl DitherState {
    fn new(seed: u64) -> Self {
        Self {
            rng: Xoshiro256PlusPlus::from_seed(seed, seed ^ 0xA5A5_5A5A_1357_9BDF),
            prev_gauss: 0.0,
            prev_gauss2: 0.0,
            isi_h: 0.0,
        }
    }
}

struct Sdm5State {
    p: Ciff5Coeffs,
    d_scale: f64,
    s1: f64,
    s2: f64,
    s3: f64,
    s4: f64,
    s5: f64,
    y: f64,
}

impl Sdm5State {
    fn new(osr: f64) -> Self {
        Self {
            p: get_ciff5_params_for_osr(osr),
            d_scale: dsd_osr_dither_scale(osr, false),
            s1: 0.0,
            s2: 0.0,
            s3: 0.0,
            s4: 0.0,
            s5: 0.0,
            y: 0.0,
        }
    }

    fn run(&mut self, x: &[f64], width: usize, curve: &mut Curve, dither: &mut DitherState, out: &mut Vec<u32>) {
        let [c1, c2, c3, c4, c5] = CIFFR_5_C;
        let [a1, a2, a3, a4, a5] = self.p.a;
        let (g1, g2, leak) = (self.p.g1, self.p.g2, self.p.leak);
        let d_scale = self.d_scale;
        let clamp = CIFFR_5_CLAMP;
        let step = 1.0 / width as f64;
        let isi_flip = ISI_K_GAIN_SDM * (1.0 - ISI_TARGET_TR_SDM);
        let isi_same = ISI_K_GAIN_SDM * (-ISI_TARGET_TR_SDM);

        let (mut s1, mut s2, mut s3, mut s4, mut s5, mut y) =
            (self.s1, self.s2, self.s3, self.s4, self.s5, self.y);
        let mut rng = dither.rng;
        let mut prev_gauss = dither.prev_gauss;
        let mut prev_gauss2 = dither.prev_gauss2;
        let mut h_isi = dither.isi_h;

        out.reserve(x.len() * width / 32);
        for word in x.chunks_exact(32 / width) {
            let mut bits = 0u32;
            let mut bit_count = 0usize;
            for &sample in word {
                let mut r = curve.next(sample, step);
                for _ in 0..width {
                    let u = r[0];
                    r[0] += r[1];
                    r[1] += r[2];
                    r[2] += r[3];

                    s1 = s1.mul_add(leak, c1 * (u - y));
                    s2 = s2.mul_add(leak, c2.mul_add(s1, -g1 * s3));
                    s3 = s3.mul_add(leak, c3 * s2);
                    s4 = s4.mul_add(leak, c4.mul_add(s3, -g2 * s5));
                    s5 = s5.mul_add(leak, c5 * s4);

                    let d = next_reg_hp_gauss(&mut rng, &mut prev_gauss, &mut prev_gauss2, d_scale);
                    let sigma = a5.mul_add(s5, a4.mul_add(s4, a3.mul_add(s3, a2.mul_add(s2, a1.mul_add(s1, u + d)))));
                    let prev_y = y;
                    let is_pos = h_isi.mul_add(prev_y, sigma) >= 0.0;
                    y = if is_pos { 1.0 } else { -1.0 };
                    h_isi = (h_isi + if y != prev_y { isi_flip } else { isi_same }).clamp(-ISI_MAX_H_SDM, ISI_MAX_H_SDM);
                    bits = (bits << 1) | (is_pos as u32);
                    bit_count += 1;
                    if (bit_count & 7) == 0 && (s1.abs() > clamp || s5.abs() > clamp || !s5.is_finite()) {
                        s1 = if s1.is_finite() { s1.clamp(-clamp, clamp) } else { 0.0 };
                        s2 = if s2.is_finite() { s2.clamp(-clamp, clamp) } else { 0.0 };
                        s3 = if s3.is_finite() { s3.clamp(-clamp, clamp) } else { 0.0 };
                        s4 = if s4.is_finite() { s4.clamp(-clamp, clamp) } else { 0.0 };
                        s5 = if s5.is_finite() { s5.clamp(-clamp, clamp) } else { 0.0 };
                        h_isi = 0.0;
                    }
                }
            }
            out.push(bits);
        }

        (self.s1, self.s2, self.s3, self.s4, self.s5, self.y) = (s1, s2, s3, s4, s5, y);
        dither.rng = rng;
        dither.prev_gauss = prev_gauss;
        dither.prev_gauss2 = prev_gauss2;
        dither.isi_h = h_isi;
    }
}

struct Sdm7State {
    p: Ciff7Coeffs,
    d_scale: f64,
    s1: f64,
    s2: f64,
    s3: f64,
    s4: f64,
    s5: f64,
    s6: f64,
    s7: f64,
    y: f64,
}

impl Sdm7State {
    fn new(osr: f64) -> Self {
        Self {
            p: get_ciff7_params_for_osr(osr),
            d_scale: dsd_osr_dither_scale(osr, false),
            s1: 0.0,
            s2: 0.0,
            s3: 0.0,
            s4: 0.0,
            s5: 0.0,
            s6: 0.0,
            s7: 0.0,
            y: 0.0,
        }
    }

    fn run(&mut self, x: &[f64], width: usize, curve: &mut Curve, dither: &mut DitherState, out: &mut Vec<u32>) {
        let [c1, c2, c3, c4, c5, c6, c7] = CIFFR_7_C;
        let [a1, a2, a3, a4, a5, a6, a7] = self.p.a;
        let (g1, g2, g3, leak) = (self.p.g1, self.p.g2, self.p.g3, self.p.leak);
        let d_scale = self.d_scale;
        let clamp = CIFFR_7_CLAMP;
        let step = 1.0 / width as f64;
        let isi_flip = ISI_K_GAIN_SDM * (1.0 - ISI_TARGET_TR_SDM);
        let isi_same = ISI_K_GAIN_SDM * (-ISI_TARGET_TR_SDM);

        let (mut s1, mut s2, mut s3, mut s4, mut s5, mut s6, mut s7, mut y) =
            (self.s1, self.s2, self.s3, self.s4, self.s5, self.s6, self.s7, self.y);
        let mut rng = dither.rng;
        let mut prev_gauss = dither.prev_gauss;
        let mut prev_gauss2 = dither.prev_gauss2;
        let mut h_isi = dither.isi_h;

        out.reserve(x.len() * width / 32);
        for word in x.chunks_exact(32 / width) {
            let mut bits = 0u32;
            let mut bit_count = 0usize;
            for &sample in word {
                let mut r = curve.next(sample, step);
                for _ in 0..width {
                    let u = r[0];
                    r[0] += r[1];
                    r[1] += r[2];
                    r[2] += r[3];

                    s1 = s1.mul_add(leak, c1 * (u - y));
                    s2 = s2.mul_add(leak, c2.mul_add(s1, -g1 * s3));
                    s3 = s3.mul_add(leak, c3 * s2);
                    s4 = s4.mul_add(leak, c4.mul_add(s3, -g2 * s5));
                    s5 = s5.mul_add(leak, c5 * s4);
                    s6 = s6.mul_add(leak, c6.mul_add(s5, -g3 * s7));
                    s7 = s7.mul_add(leak, c7 * s6);

                    let d = next_reg_hp_gauss(&mut rng, &mut prev_gauss, &mut prev_gauss2, d_scale);
                    let sigma = a7.mul_add(
                        s7,
                        a6.mul_add(
                            s6,
                            a5.mul_add(
                                s5,
                                a4.mul_add(s4, a3.mul_add(s3, a2.mul_add(s2, a1.mul_add(s1, u + d)))),
                            ),
                        ),
                    );
                    let prev_y = y;
                    let is_pos = h_isi.mul_add(prev_y, sigma) >= 0.0;
                    y = if is_pos { 1.0 } else { -1.0 };
                    h_isi = (h_isi + if y != prev_y { isi_flip } else { isi_same }).clamp(-ISI_MAX_H_SDM, ISI_MAX_H_SDM);
                    bits = (bits << 1) | (is_pos as u32);
                    bit_count += 1;
                    if (bit_count & 7) == 0 && (s1.abs() > clamp || s7.abs() > clamp || !s7.is_finite()) {
                        s1 = if s1.is_finite() { s1.clamp(-clamp, clamp) } else { 0.0 };
                        s2 = if s2.is_finite() { s2.clamp(-clamp, clamp) } else { 0.0 };
                        s3 = if s3.is_finite() { s3.clamp(-clamp, clamp) } else { 0.0 };
                        s4 = if s4.is_finite() { s4.clamp(-clamp, clamp) } else { 0.0 };
                        s5 = if s5.is_finite() { s5.clamp(-clamp, clamp) } else { 0.0 };
                        s6 = if s6.is_finite() { s6.clamp(-clamp, clamp) } else { 0.0 };
                        s7 = if s7.is_finite() { s7.clamp(-clamp, clamp) } else { 0.0 };
                        h_isi = 0.0;
                    }
                }
            }
            out.push(bits);
        }

        (self.s1, self.s2, self.s3, self.s4, self.s5, self.s6, self.s7, self.y) =
            (s1, s2, s3, s4, s5, s6, s7, y);
        dither.rng = rng;
        dither.prev_gauss = prev_gauss;
        dither.prev_gauss2 = prev_gauss2;
        dither.isi_h = h_isi;
    }
}

#[derive(Clone, Copy)]
struct TrellisPath5 {
    s1: f64,
    s2: f64,
    s3: f64,
    s4: f64,
    s5: f64,
    y: f64,
    cost: f64,
    bits: u64,
}

impl TrellisPath5 {
    fn init_beam<const M: usize>() -> [Self; M] {
        let dummy = Self {
            s1: 0.0,
            s2: 0.0,
            s3: 0.0,
            s4: 0.0,
            s5: 0.0,
            y: 0.0,
            cost: 1e30,
            bits: 0xAAAA_AAAA_AAAA_AAAA,
        };
        let mut beam = [dummy; M];
        beam[0].cost = 0.0;
        beam
    }
}

#[derive(Clone, Copy)]
struct TrellisPath7 {
    s1: f64,
    s2: f64,
    s3: f64,
    s4: f64,
    s5: f64,
    s6: f64,
    s7: f64,
    y: f64,
    cost: f64,
    bits: u64,
}

impl TrellisPath7 {
    fn init_beam<const M: usize>() -> [Self; M] {
        let dummy = Self {
            s1: 0.0,
            s2: 0.0,
            s3: 0.0,
            s4: 0.0,
            s5: 0.0,
            s6: 0.0,
            s7: 0.0,
            y: 0.0,
            cost: 1e30,
            bits: 0xAAAA_AAAA_AAAA_AAAA,
        };
        let mut beam = [dummy; M];
        beam[0].cost = 0.0;
        beam
    }
}

#[allow(dead_code)]
#[inline(always)]
fn trellis_step5_gen<const M: usize, const L: u32>(
    beam: &mut [TrellisPath5; M],
    u: f64,
    dither: f64,
    p: &Ciff5Coeffs,
    terminal: &TerminalCost<5>,
    k_isi: f64,
    h_isi: &mut f64,
) -> u8 {
    let [c1, c2, c3, c4, c5] = CIFFR_5_C;
    let [a1, a2, a3, a4, a5] = p.a;
    let (g1, g2, leak) = (p.g1, p.g2, p.leak);
    let cur_h = *h_isi;

    let mut ns1 = [0.0f64; M];
    let mut ns2 = [0.0f64; M];
    let mut ns3 = [0.0f64; M];
    let mut ns4 = [0.0f64; M];
    let mut ns5 = [0.0f64; M];
    let mut py = [0.0f64; M];
    let mut nbits = [0u64; M];
    let mut costs = [1e30f64; 16];
    let mut ranks = [1e30f64; 16];

    for k in 0..M {
        let path = &beam[k];
        py[k] = path.y;
        if path.cost >= 1e29 {
            continue;
        }
        let s1 = path.s1 * leak + c1 * (u - path.y);
        let s2 = path.s2 * leak + c2 * s1 - g1 * path.s3;
        let s3 = path.s3 * leak + c3 * s2;
        let s4 = path.s4 * leak + c4 * s3 - g2 * path.s5;
        let s5 = path.s5 * leak + c5 * s4;
        let sigma = u + a1 * s1 + a2 * s2 + a3 * s3 + a4 * s4 + a5 * s5 + dither;

        let e_pos = sigma - 1.0;
        let e_neg = sigma + 1.0;
        ns1[k] = s1;
        ns2[k] = s2;
        ns3[k] = s3;
        ns4[k] = s4;
        ns5[k] = s5;
        nbits[k] = path.bits << 1;
        let pen = ISI_TRELLIS_WEIGHT * cur_h * path.y;
        costs[2 * k] = path.cost + e_pos * e_pos + (-pen).max(0.0);
        costs[2 * k + 1] = path.cost + e_neg * e_neg + pen.max(0.0);
        let (mut v_pos, mut v_neg) = (0.0, 0.0);
        for ((w, b), free) in terminal.w.iter().zip(terminal.b).zip(terminal.free) {
            let q = b * u + w.iter().zip([s1, s2, s3, s4, s5]).map(|(w, s)| w * s).sum::<f64>();
            v_pos += ((q - b).abs() - free).max(0.0).powi(2);
            v_neg += ((q + b).abs() - free).max(0.0).powi(2);
        }
        ranks[2 * k] = costs[2 * k] + v_pos;
        ranks[2 * k + 1] = costs[2 * k + 1] + v_neg;
    }

    let mut head_parent = 0usize;
    for out_i in 0..M {
        let mut best_j = 0;
        let mut best_c = ranks[0];
        for j in 1..(M * 2) {
            if ranks[j] < best_c {
                best_c = ranks[j];
                best_j = j;
            }
        }
        ranks[best_j] = f64::INFINITY;
        let pk = best_j >> 1;
        if out_i == 0 {
            head_parent = pk;
        }
        let is_pos = (best_j & 1) == 0;
        beam[out_i] = TrellisPath5 {
            s1: ns1[pk],
            s2: ns2[pk],
            s3: ns3[pk],
            s4: ns4[pk],
            s5: ns5[pk],
            y: if is_pos { 1.0 } else { -1.0 },
            cost: costs[best_j],
            bits: nbits[pk] | (is_pos as u64),
        };
    }

    let head_flip = if (beam[0].y >= 0.0) != (py[head_parent] >= 0.0) { 1.0 } else { 0.0 };
    *h_isi = (cur_h + k_isi * (head_flip - ISI_TARGET_TR_TRELLIS)).clamp(-ISI_MAX_H_TRELLIS, ISI_MAX_H_TRELLIS);

    let out_bit = ((beam[0].bits >> (L - 1)) & 1) as u8;
    for path in beam.iter_mut().skip(1) {
        if (((path.bits >> (L - 1)) & 1) as u8) != out_bit {
            path.cost = 1e30;
        }
    }
    out_bit
}

#[allow(dead_code)]
#[inline(always)]
fn trellis_step7_gen<const M: usize, const L: u32>(
    beam: &mut [TrellisPath7; M],
    u: f64,
    dither: f64,
    p: &Ciff7Coeffs,
    terminal: &TerminalCost<7>,
    k_isi: f64,
    h_isi: &mut f64,
) -> u8 {
    let [c1, c2, c3, c4, c5, c6, c7] = CIFFR_7_C;
    let [a1, a2, a3, a4, a5, a6, a7] = p.a;
    let (g1, g2, g3, leak) = (p.g1, p.g2, p.g3, p.leak);
    let cur_h = *h_isi;

    let mut ns1 = [0.0f64; M];
    let mut ns2 = [0.0f64; M];
    let mut ns3 = [0.0f64; M];
    let mut ns4 = [0.0f64; M];
    let mut ns5 = [0.0f64; M];
    let mut ns6 = [0.0f64; M];
    let mut ns7 = [0.0f64; M];
    let mut py = [0.0f64; M];
    let mut nbits = [0u64; M];
    let mut costs = [1e30f64; 16];
    let mut ranks = [1e30f64; 16];

    for k in 0..M {
        let path = &beam[k];
        py[k] = path.y;
        if path.cost >= 1e29 {
            continue;
        }
        let s1 = path.s1 * leak + c1 * (u - path.y);
        let s2 = path.s2 * leak + c2 * s1 - g1 * path.s3;
        let s3 = path.s3 * leak + c3 * s2;
        let s4 = path.s4 * leak + c4 * s3 - g2 * path.s5;
        let s5 = path.s5 * leak + c5 * s4;
        let s6 = path.s6 * leak + c6 * s5 - g3 * path.s7;
        let s7 = path.s7 * leak + c7 * s6;
        let sigma = u + a1 * s1 + a2 * s2 + a3 * s3 + a4 * s4 + a5 * s5 + a6 * s6 + a7 * s7 + dither;

        let e_pos = sigma - 1.0;
        let e_neg = sigma + 1.0;
        ns1[k] = s1;
        ns2[k] = s2;
        ns3[k] = s3;
        ns4[k] = s4;
        ns5[k] = s5;
        ns6[k] = s6;
        ns7[k] = s7;
        nbits[k] = path.bits << 1;
        let pen = ISI_TRELLIS_WEIGHT * cur_h * path.y;
        costs[2 * k] = path.cost + e_pos * e_pos + (-pen).max(0.0);
        costs[2 * k + 1] = path.cost + e_neg * e_neg + pen.max(0.0);
        let (mut v_pos, mut v_neg) = (0.0, 0.0);
        for ((w, b), free) in terminal.w.iter().zip(terminal.b).zip(terminal.free) {
            let q = b * u + w.iter().zip([s1, s2, s3, s4, s5, s6, s7]).map(|(w, s)| w * s).sum::<f64>();
            v_pos += ((q - b).abs() - free).max(0.0).powi(2);
            v_neg += ((q + b).abs() - free).max(0.0).powi(2);
        }
        ranks[2 * k] = costs[2 * k] + v_pos;
        ranks[2 * k + 1] = costs[2 * k + 1] + v_neg;
    }

    let mut head_parent = 0usize;
    for out_i in 0..M {
        let mut best_j = 0;
        let mut best_c = ranks[0];
        for j in 1..(M * 2) {
            if ranks[j] < best_c {
                best_c = ranks[j];
                best_j = j;
            }
        }
        ranks[best_j] = f64::INFINITY;
        let pk = best_j >> 1;
        if out_i == 0 {
            head_parent = pk;
        }
        let is_pos = (best_j & 1) == 0;
        beam[out_i] = TrellisPath7 {
            s1: ns1[pk],
            s2: ns2[pk],
            s3: ns3[pk],
            s4: ns4[pk],
            s5: ns5[pk],
            s6: ns6[pk],
            s7: ns7[pk],
            y: if is_pos { 1.0 } else { -1.0 },
            cost: costs[best_j],
            bits: nbits[pk] | (is_pos as u64),
        };
    }

    let head_flip = if (beam[0].y >= 0.0) != (py[head_parent] >= 0.0) { 1.0 } else { 0.0 };
    *h_isi = (cur_h + k_isi * (head_flip - ISI_TARGET_TR_TRELLIS)).clamp(-ISI_MAX_H_TRELLIS, ISI_MAX_H_TRELLIS);

    let out_bit = ((beam[0].bits >> (L - 1)) & 1) as u8;
    for path in beam.iter_mut().skip(1) {
        if (((path.bits >> (L - 1)) & 1) as u8) != out_bit {
            path.cost = 1e30;
        }
    }
    out_bit
}

#[allow(dead_code)]
#[inline(always)]
fn normalize_or_restart_beam5<const N: usize>(beam: &mut [TrellisPath5; N]) -> bool {
    let base_cost = beam.iter().map(|path| path.cost).fold(f64::INFINITY, f64::min);
    let mut diverged = false;
    for path in beam.iter_mut() {
        if !(path.cost >= 1e29) {
            path.cost -= base_cost;
            diverged |= [path.s1, path.s2, path.s3, path.s4, path.s5]
                .iter()
                .any(|s| !(s.abs() <= TRELLIS_STATE_LIMIT));
        }
    }
    if diverged {
        for (i, path) in beam.iter_mut().enumerate() {
            *path = TrellisPath5 {
                s1: 0.0,
                s2: 0.0,
                s3: 0.0,
                s4: 0.0,
                s5: 0.0,
                y: path.y,
                cost: if i == 0 { 0.0 } else { 1e30 },
                bits: path.bits,
            };
        }
    }
    diverged
}

#[allow(dead_code)]
#[inline(always)]
fn normalize_or_restart_beam7<const N: usize>(beam: &mut [TrellisPath7; N]) -> bool {
    let base_cost = beam.iter().map(|path| path.cost).fold(f64::INFINITY, f64::min);
    let mut diverged = false;
    for path in beam.iter_mut() {
        if !(path.cost >= 1e29) {
            path.cost -= base_cost;
            diverged |= [path.s1, path.s2, path.s3, path.s4, path.s5, path.s6, path.s7]
                .iter()
                .any(|s| !(s.abs() <= TRELLIS_STATE_LIMIT));
        }
    }
    if diverged {
        for (i, path) in beam.iter_mut().enumerate() {
            *path = TrellisPath7 {
                s1: 0.0,
                s2: 0.0,
                s3: 0.0,
                s4: 0.0,
                s5: 0.0,
                s6: 0.0,
                s7: 0.0,
                y: path.y,
                cost: if i == 0 { 0.0 } else { 1e30 },
                bits: path.bits,
            };
        }
    }
    diverged
}

struct Ec5State<const M: usize> {
    p: Ciff5Coeffs,
    terminal: TerminalCost<5>,
    d_scale: f64,
    k_isi: f64,
    beam: [TrellisPath5; M],
}

impl<const M: usize> Ec5State<M> {
    fn new(osr: f64) -> Self {
        let (p, terminal) = get_asdm5ec_super512_params_for_osr(osr);
        Self {
            p,
            terminal,
            d_scale: dsd_osr_dither_scale(osr, true),
            k_isi: isi_trellis_k_for_osr(osr),
            beam: TrellisPath5::init_beam(),
        }
    }

    #[allow(dead_code)]
    fn run(&mut self, x: &[f64], width: usize, curve: &mut Curve, dither: &mut DitherState, out: &mut Vec<u32>) {
        let step = 1.0 / width as f64;
        let mut rng = dither.rng;
        let mut prev_gauss = dither.prev_gauss;
        let mut prev_gauss2 = dither.prev_gauss2;
        let mut h_isi = dither.isi_h;
        let d_scale = self.d_scale;
        let k_isi = self.k_isi;

        out.reserve(x.len() * width / 32);
        for word in x.chunks_exact(32 / width) {
            let mut bits = 0u32;
            let mut bit_count = 0usize;
            for &sample in word {
                let mut r = curve.next(sample, step);
                for _ in 0..width {
                    let u = r[0];
                    r[0] += r[1];
                    r[1] += r[2];
                    r[2] += r[3];

                    let d = next_reg_hp_gauss(&mut rng, &mut prev_gauss, &mut prev_gauss2, d_scale);
                    let b = trellis_step5_gen::<M, EC_TRACEBACK>(
                        &mut self.beam,
                        u,
                        d,
                        &self.p,
                        &self.terminal,
                        k_isi,
                        &mut h_isi,
                    );
                    bits = (bits << 1) | (b as u32);
                    bit_count += 1;
                    if (bit_count & 7) == 0 && normalize_or_restart_beam5(&mut self.beam) {
                        h_isi = 0.0;
                    }
                }
            }
            out.push(bits);
        }

        dither.rng = rng;
        dither.prev_gauss = prev_gauss;
        dither.prev_gauss2 = prev_gauss2;
        dither.isi_h = h_isi;
    }
}

struct Ec7State<const M: usize> {
    p: Ciff7Coeffs,
    terminal: TerminalCost<7>,
    d_scale: f64,
    k_isi: f64,
    beam: [TrellisPath7; M],
}

impl<const M: usize> Ec7State<M> {
    fn new(osr: f64) -> Self {
        let (p, terminal) = get_asdm7ec_super512_params_for_osr(osr);
        Self {
            p,
            terminal,
            d_scale: dsd_osr_dither_scale(osr, true),
            k_isi: isi_trellis_k_for_osr(osr),
            beam: TrellisPath7::init_beam(),
        }
    }

    #[allow(dead_code)]
    fn run(&mut self, x: &[f64], width: usize, curve: &mut Curve, dither: &mut DitherState, out: &mut Vec<u32>) {
        let step = 1.0 / width as f64;
        let mut rng = dither.rng;
        let mut prev_gauss = dither.prev_gauss;
        let mut prev_gauss2 = dither.prev_gauss2;
        let mut h_isi = dither.isi_h;
        let d_scale = self.d_scale;
        let k_isi = self.k_isi;

        out.reserve(x.len() * width / 32);
        for word in x.chunks_exact(32 / width) {
            let mut bits = 0u32;
            let mut bit_count = 0usize;
            for &sample in word {
                let mut r = curve.next(sample, step);
                for _ in 0..width {
                    let u = r[0];
                    r[0] += r[1];
                    r[1] += r[2];
                    r[2] += r[3];

                    let d = next_reg_hp_gauss(&mut rng, &mut prev_gauss, &mut prev_gauss2, d_scale);
                    let b = trellis_step7_gen::<M, EC_TRACEBACK>(
                        &mut self.beam,
                        u,
                        d,
                        &self.p,
                        &self.terminal,
                        k_isi,
                        &mut h_isi,
                    );
                    bits = (bits << 1) | (b as u32);
                    bit_count += 1;
                    if (bit_count & 7) == 0 && normalize_or_restart_beam7(&mut self.beam) {
                        h_isi = 0.0;
                    }
                }
            }
            out.push(bits);
        }

        dither.rng = rng;
        dither.prev_gauss = prev_gauss;
        dither.prev_gauss2 = prev_gauss2;
        dither.isi_h = h_isi;
    }
}

#[inline(always)]
fn gather4_d2(v: [D2; 2], p: [usize; 4]) -> [D2; 2] {
    let a = [v[0].lane0(), v[0].lane1(), v[1].lane0(), v[1].lane1()];
    [D2::new([a[p[0]], a[p[1]]]), D2::new([a[p[2]], a[p[3]]])]
}

#[inline(always)]
fn gather8_d2(v: [D2; 4], p: [usize; 8]) -> [D2; 4] {
    let a = [
        v[0].lane0(), v[0].lane1(), v[1].lane0(), v[1].lane1(),
        v[2].lane0(), v[2].lane1(), v[3].lane0(), v[3].lane1(),
    ];
    [
        D2::new([a[p[0]], a[p[1]]]),
        D2::new([a[p[2]], a[p[3]]]),
        D2::new([a[p[4]], a[p[5]]]),
        D2::new([a[p[6]], a[p[7]]]),
    ]
}

impl Ec5State<4> {
    /// Register-resident SoA `D2` (`float64x2_t` NEON on ARM64) 5th-order Trellis (`M = 4`).
    fn run_d2(&mut self, x: &[f64], width: usize, curve: &mut Curve, dither: &mut DitherState, out: &mut Vec<u32>) {
        let step = 1.0 / width as f64;
        let mut rng = dither.rng;
        let mut prev_gauss = dither.prev_gauss;
        let mut prev_gauss2 = dither.prev_gauss2;
        let mut h_isi = dither.isi_h;
        let d_scale = self.d_scale;
        let k_isi = self.k_isi;
        let isi_flip = k_isi * (1.0 - ISI_TARGET_TR_TRELLIS);
        let isi_same = k_isi * (-ISI_TARGET_TR_TRELLIS);

        let mut prev_ymask: usize = ((self.beam[0].y >= 0.0) as usize)
            | (((self.beam[1].y >= 0.0) as usize) << 1)
            | (((self.beam[2].y >= 0.0) as usize) << 2)
            | (((self.beam[3].y >= 0.0) as usize) << 3);

        let load4 = |f: fn(&TrellisPath5) -> f64| -> [D2; 2] {
            [D2::new([f(&self.beam[0]), f(&self.beam[1])]), D2::new([f(&self.beam[2]), f(&self.beam[3])])]
        };
        let mut vs1 = load4(|p| p.s1);
        let mut vs2 = load4(|p| p.s2);
        let mut vs3 = load4(|p| p.s3);
        let mut vs4 = load4(|p| p.s4);
        let mut vs5 = load4(|p| p.s5);
        let mut vy = load4(|p| p.y);
        let mut vcost = load4(|p| p.cost.min(1e20));
        let mut vbits = [self.beam[0].bits, self.beam[1].bits, self.beam[2].bits, self.beam[3].bits];

        let vleak = D2::splat(self.p.leak);
        let vc1 = D2::splat(CIFFR_5_C[0]);
        let vc2 = D2::splat(CIFFR_5_C[1]);
        let vc3 = D2::splat(CIFFR_5_C[2]);
        let vc4 = D2::splat(CIFFR_5_C[3]);
        let vc5 = D2::splat(CIFFR_5_C[4]);
        let vg1 = D2::splat(self.p.g1);
        let vg2 = D2::splat(self.p.g2);
        let va1 = D2::splat(self.p.a[0]);
        let va2 = D2::splat(self.p.a[1]);
        let va3 = D2::splat(self.p.a[2]);
        let va4 = D2::splat(self.p.a[3]);
        let va5 = D2::splat(self.p.a[4]);
        let vt = self.terminal.w.map(|row| row.map(D2::splat));
        let vtb = self.terminal.b.map(D2::splat);
        let vfree = self.terminal.free.map(D2::splat);
        let vone = D2::splat(1.0);
        let vzero = D2::splat(0.0);

        out.reserve(x.len() * width / 32);
        for word in x.chunks_exact(32 / width) {
            let mut bits = 0u32;
            let mut bit_count = 0usize;
            for &sample in word {
                let mut r = curve.next(sample, step);
                for _ in 0..width {
                    let u = r[0];
                    r[0] += r[1];
                    r[1] += r[2];
                    r[2] += r[3];

                    let d = next_reg_hp_gauss(&mut rng, &mut prev_gauss, &mut prev_gauss2, d_scale);
                    let vu = D2::splat(u);
                    let vud = D2::splat(u + d);
                    let visi = D2::splat(ISI_TRELLIS_WEIGHT * h_isi);

                    let mut ns1 = [vzero; 2];
                    let mut ns2 = [vzero; 2];
                    let mut ns3 = [vzero; 2];
                    let mut ns4 = [vzero; 2];
                    let mut ns5 = [vzero; 2];
                    let mut vc_pos = [vzero; 2];
                    let mut vc_neg = [vzero; 2];
                    let mut vr_pos = [vzero; 2];
                    let mut vr_neg = [vzero; 2];

                    for g in 0..2 {
                        let s1 = vs1[g].mul(vleak).fma(vc1, vu.sub(vy[g]));
                        let s2 = vs2[g].mul(vleak).fnma(vg1, vs3[g]).fma(vc2, s1);
                        let s3 = vs3[g].mul(vleak).fma(vc3, s2);
                        let s4 = vs4[g].mul(vleak).fnma(vg2, vs5[g]).fma(vc4, s3);
                        let s5 = vs5[g].mul(vleak).fma(vc5, s4);

                        let sig_a = vud.fma(va1, s1).fma(va3, s3).fma(va5, s5);
                        let sig_b = va2.mul(s2).fma(va4, s4);
                        let sigma = sig_a.add(sig_b);

                        let e_pos = sigma.sub(vone);
                        let e_neg = sigma.add(vone);
                        let vpen = visi.mul(vy[g]);
                        let cp = vcost[g].fma(e_pos, e_pos).add(vpen.neg().max(vzero));
                        let cn = vcost[g].fma(e_neg, e_neg).add(vpen.max(vzero));

                        let mut rp = cp;
                        let mut rn = cn;
                        for dir in 0..2 {
                            let w = &vt[dir];
                            let b = vtb[dir];
                            let free = vfree[dir];
                            let qa = b.mul(vu).fma(w[0], s1).fma(w[2], s3).fma(w[4], s5);
                            let qb = w[1].mul(s2).fma(w[3], s4);
                            let q = qa.add(qb);
                            let qp = q.sub(b).abs().sub(free).max(vzero);
                            let qn = q.add(b).abs().sub(free).max(vzero);
                            rp = rp.fma(qp, qp);
                            rn = rn.fma(qn, qn);
                        }
                        ns1[g] = s1; ns2[g] = s2; ns3[g] = s3; ns4[g] = s4; ns5[g] = s5;
                        vc_pos[g] = cp; vc_neg[g] = cn;
                        vr_pos[g] = rp; vr_neg[g] = rn;
                    }

                    let pos_bits = F4::join(vr_pos[0], vr_pos[1]).bits();
                    let neg_bits = F4::join(vr_neg[0], vr_neg[1]).bits();
                    let w = select_top4_of_8_fast(pos_bits, neg_bits);
                    let p = [w[0] & 3, w[1] & 3, w[2] & 3, w[3] & 3];

                    vs1 = gather4_d2(ns1, p);
                    vs2 = gather4_d2(ns2, p);
                    vs3 = gather4_d2(ns3, p);
                    vs4 = gather4_d2(ns4, p);
                    vs5 = gather4_d2(ns5, p);

                    let b0 = ((w[0] & 4) == 0) as usize;
                    let b1 = ((w[1] & 4) == 0) as usize;
                    let b2 = ((w[2] & 4) == 0) as usize;
                    let b3 = ((w[3] & 4) == 0) as usize;
                    let y_mask = b0 | (b1 << 1) | (b2 << 2) | (b3 << 3);
                    vy = [
                        D2::new([if b0 != 0 { 1.0 } else { -1.0 }, if b1 != 0 { 1.0 } else { -1.0 }]),
                        D2::new([if b2 != 0 { 1.0 } else { -1.0 }, if b3 != 0 { 1.0 } else { -1.0 }]),
                    ];

                    let flipped = (b0 ^ ((prev_ymask >> p[0]) & 1)) != 0;
                    prev_ymask = y_mask;
                    h_isi = (h_isi + if flipped { isi_flip } else { isi_same })
                        .clamp(-ISI_MAX_H_TRELLIS, ISI_MAX_H_TRELLIS);

                    let cp_arr = [vc_pos[0].lane0(), vc_pos[0].lane1(), vc_pos[1].lane0(), vc_pos[1].lane1()];
                    let cn_arr = [vc_neg[0].lane0(), vc_neg[0].lane1(), vc_neg[1].lane0(), vc_neg[1].lane1()];
                    let mut c_sel = [
                        if b0 != 0 { cp_arr[p[0]] } else { cn_arr[p[0]] },
                        if b1 != 0 { cp_arr[p[1]] } else { cn_arr[p[1]] },
                        if b2 != 0 { cp_arr[p[2]] } else { cn_arr[p[2]] },
                        if b3 != 0 { cp_arr[p[3]] } else { cn_arr[p[3]] },
                    ];
                    let old_bits = vbits;
                    vbits = [
                        (old_bits[p[0]] << 1) | (b0 as u64),
                        (old_bits[p[1]] << 1) | (b1 as u64),
                        (old_bits[p[2]] << 1) | (b2 as u64),
                        (old_bits[p[3]] << 1) | (b3 as u64),
                    ];

                    let out_bit = ((vbits[0] >> (EC_TRACEBACK - 1)) & 1) as u8;
                    for k in 1..4 {
                        if (((vbits[k] >> (EC_TRACEBACK - 1)) & 1) as u8) != out_bit {
                            c_sel[k] = 1e20;
                        }
                    }
                    vcost = [D2::new([c_sel[0], c_sel[1]]), D2::new([c_sel[2], c_sel[3]])];

                    bits = (bits << 1) | (out_bit as u32);
                    bit_count += 1;
                    if (bit_count & 7) == 0 {
                        let base_c = vcost[0].min(vcost[1]).min_lane();
                        let vbase = D2::splat(base_c);
                        vcost[0] = vcost[0].sub(vbase).max(vzero);
                        vcost[1] = vcost[1].sub(vbase).max(vzero);

                        let mut diverged = false;
                        for g in 0..2 {
                            let c0 = vcost[g].lane0();
                            let c1 = vcost[g].lane1();
                            if (c0 < 1e19 || c1 < 1e19)
                                && (vs1[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs2[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs3[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs4[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs5[g].any_exceeds(TRELLIS_STATE_LIMIT))
                            {
                                for s in [vs1[g], vs2[g], vs3[g], vs4[g], vs5[g]] {
                                    if (c0 < 1e19 && !(s.lane0().abs() <= TRELLIS_STATE_LIMIT))
                                        || (c1 < 1e19 && !(s.lane1().abs() <= TRELLIS_STATE_LIMIT))
                                    {
                                        diverged = true;
                                        break;
                                    }
                                }
                                if diverged {
                                    break;
                                }
                            }
                        }
                        if diverged {
                            vs1 = [vzero; 2]; vs2 = [vzero; 2]; vs3 = [vzero; 2];
                            vs4 = [vzero; 2]; vs5 = [vzero; 2];
                            vcost = [D2::new([0.0, 1e20]), D2::new([1e20, 1e20])];
                            h_isi = 0.0;
                        }
                    }
                }
            }
            out.push(bits);
        }

        let store4 = |v: [D2; 2]| [v[0].lane0(), v[0].lane1(), v[1].lane0(), v[1].lane1()];
        let (a1, a2, a3, a4, a5, ay, ac) = (
            store4(vs1), store4(vs2), store4(vs3), store4(vs4), store4(vs5), store4(vy), store4(vcost),
        );
        for k in 0..4 {
            self.beam[k] = TrellisPath5 {
                s1: a1[k], s2: a2[k], s3: a3[k], s4: a4[k], s5: a5[k],
                y: ay[k], cost: ac[k], bits: vbits[k],
            };
        }
        dither.rng = rng;
        dither.prev_gauss = prev_gauss;
        dither.prev_gauss2 = prev_gauss2;
        dither.isi_h = h_isi;
    }
}

impl Ec5State<8> {
    /// Register-resident SoA `D2` (`float64x2_t` NEON on ARM64) 5th-order Trellis (`M = 8`).
    fn run_d2(&mut self, x: &[f64], width: usize, curve: &mut Curve, dither: &mut DitherState, out: &mut Vec<u32>) {
        let step = 1.0 / width as f64;
        let mut rng = dither.rng;
        let mut prev_gauss = dither.prev_gauss;
        let mut prev_gauss2 = dither.prev_gauss2;
        let mut h_isi = dither.isi_h;
        let d_scale = self.d_scale;
        let k_isi = self.k_isi;
        let isi_flip = k_isi * (1.0 - ISI_TARGET_TR_TRELLIS);
        let isi_same = k_isi * (-ISI_TARGET_TR_TRELLIS);

        let mut prev_ymask: usize = 0;
        for k in 0..8 {
            if self.beam[k].y >= 0.0 {
                prev_ymask |= 1 << k;
            }
        }

        let load8 = |f: fn(&TrellisPath5) -> f64| -> [D2; 4] {
            [
                D2::new([f(&self.beam[0]), f(&self.beam[1])]),
                D2::new([f(&self.beam[2]), f(&self.beam[3])]),
                D2::new([f(&self.beam[4]), f(&self.beam[5])]),
                D2::new([f(&self.beam[6]), f(&self.beam[7])]),
            ]
        };
        let mut vs1 = load8(|p| p.s1);
        let mut vs2 = load8(|p| p.s2);
        let mut vs3 = load8(|p| p.s3);
        let mut vs4 = load8(|p| p.s4);
        let mut vs5 = load8(|p| p.s5);
        let mut vy = load8(|p| p.y);
        let mut vcost = load8(|p| p.cost.min(1e20));
        let mut vbits = [
            self.beam[0].bits, self.beam[1].bits, self.beam[2].bits, self.beam[3].bits,
            self.beam[4].bits, self.beam[5].bits, self.beam[6].bits, self.beam[7].bits,
        ];

        let vleak = D2::splat(self.p.leak);
        let vc1 = D2::splat(CIFFR_5_C[0]);
        let vc2 = D2::splat(CIFFR_5_C[1]);
        let vc3 = D2::splat(CIFFR_5_C[2]);
        let vc4 = D2::splat(CIFFR_5_C[3]);
        let vc5 = D2::splat(CIFFR_5_C[4]);
        let vg1 = D2::splat(self.p.g1);
        let vg2 = D2::splat(self.p.g2);
        let va1 = D2::splat(self.p.a[0]);
        let va2 = D2::splat(self.p.a[1]);
        let va3 = D2::splat(self.p.a[2]);
        let va4 = D2::splat(self.p.a[3]);
        let va5 = D2::splat(self.p.a[4]);
        let vt = self.terminal.w.map(|row| row.map(D2::splat));
        let vtb = self.terminal.b.map(D2::splat);
        let vfree = self.terminal.free.map(D2::splat);
        let vone = D2::splat(1.0);
        let vzero = D2::splat(0.0);

        out.reserve(x.len() * width / 32);
        for word in x.chunks_exact(32 / width) {
            let mut bits = 0u32;
            let mut bit_count = 0usize;
            for &sample in word {
                let mut r = curve.next(sample, step);
                for _ in 0..width {
                    let u = r[0];
                    r[0] += r[1];
                    r[1] += r[2];
                    r[2] += r[3];

                    let d = next_reg_hp_gauss(&mut rng, &mut prev_gauss, &mut prev_gauss2, d_scale);
                    let vu = D2::splat(u);
                    let vud = D2::splat(u + d);
                    let visi = D2::splat(ISI_TRELLIS_WEIGHT * h_isi);

                    let mut ns1 = [vzero; 4];
                    let mut ns2 = [vzero; 4];
                    let mut ns3 = [vzero; 4];
                    let mut ns4 = [vzero; 4];
                    let mut ns5 = [vzero; 4];
                    let mut vc_pos = [vzero; 4];
                    let mut vc_neg = [vzero; 4];
                    let mut vr_pos = [vzero; 4];
                    let mut vr_neg = [vzero; 4];

                    for g in 0..4 {
                        let s1 = vs1[g].mul(vleak).fma(vc1, vu.sub(vy[g]));
                        let s2 = vs2[g].mul(vleak).fnma(vg1, vs3[g]).fma(vc2, s1);
                        let s3 = vs3[g].mul(vleak).fma(vc3, s2);
                        let s4 = vs4[g].mul(vleak).fnma(vg2, vs5[g]).fma(vc4, s3);
                        let s5 = vs5[g].mul(vleak).fma(vc5, s4);

                        let sig_a = vud.fma(va1, s1).fma(va3, s3).fma(va5, s5);
                        let sig_b = va2.mul(s2).fma(va4, s4);
                        let sigma = sig_a.add(sig_b);

                        let e_pos = sigma.sub(vone);
                        let e_neg = sigma.add(vone);
                        let vpen = visi.mul(vy[g]);
                        let cp = vcost[g].fma(e_pos, e_pos).add(vpen.neg().max(vzero));
                        let cn = vcost[g].fma(e_neg, e_neg).add(vpen.max(vzero));

                        let mut rp = cp;
                        let mut rn = cn;
                        for dir in 0..2 {
                            let w = &vt[dir];
                            let b = vtb[dir];
                            let free = vfree[dir];
                            let qa = b.mul(vu).fma(w[0], s1).fma(w[2], s3).fma(w[4], s5);
                            let qb = w[1].mul(s2).fma(w[3], s4);
                            let q = qa.add(qb);
                            let qp = q.sub(b).abs().sub(free).max(vzero);
                            let qn = q.add(b).abs().sub(free).max(vzero);
                            rp = rp.fma(qp, qp);
                            rn = rn.fma(qn, qn);
                        }
                        ns1[g] = s1; ns2[g] = s2; ns3[g] = s3; ns4[g] = s4; ns5[g] = s5;
                        vc_pos[g] = cp; vc_neg[g] = cn;
                        vr_pos[g] = rp; vr_neg[g] = rn;
                    }

                    let pos_lo = F4::join(vr_pos[0], vr_pos[1]).bits();
                    let pos_hi = F4::join(vr_pos[2], vr_pos[3]).bits();
                    let neg_lo = F4::join(vr_neg[0], vr_neg[1]).bits();
                    let neg_hi = F4::join(vr_neg[2], vr_neg[3]).bits();
                    let w = select_top8_of_16_fast(pos_lo, pos_hi, neg_lo, neg_hi);
                    let p = [w[0] & 7, w[1] & 7, w[2] & 7, w[3] & 7, w[4] & 7, w[5] & 7, w[6] & 7, w[7] & 7];

                    vs1 = gather8_d2(ns1, p);
                    vs2 = gather8_d2(ns2, p);
                    vs3 = gather8_d2(ns3, p);
                    vs4 = gather8_d2(ns4, p);
                    vs5 = gather8_d2(ns5, p);

                    let mut b = [0usize; 8];
                    let mut y_mask = 0usize;
                    for k in 0..8 {
                        b[k] = ((w[k] & 8) == 0) as usize;
                        y_mask |= b[k] << k;
                    }
                    vy = [
                        D2::new([if b[0] != 0 { 1.0 } else { -1.0 }, if b[1] != 0 { 1.0 } else { -1.0 }]),
                        D2::new([if b[2] != 0 { 1.0 } else { -1.0 }, if b[3] != 0 { 1.0 } else { -1.0 }]),
                        D2::new([if b[4] != 0 { 1.0 } else { -1.0 }, if b[5] != 0 { 1.0 } else { -1.0 }]),
                        D2::new([if b[6] != 0 { 1.0 } else { -1.0 }, if b[7] != 0 { 1.0 } else { -1.0 }]),
                    ];

                    let flipped = (b[0] ^ ((prev_ymask >> p[0]) & 1)) != 0;
                    prev_ymask = y_mask;
                    h_isi = (h_isi + if flipped { isi_flip } else { isi_same })
                        .clamp(-ISI_MAX_H_TRELLIS, ISI_MAX_H_TRELLIS);

                    let cp_arr = [
                        vc_pos[0].lane0(), vc_pos[0].lane1(), vc_pos[1].lane0(), vc_pos[1].lane1(),
                        vc_pos[2].lane0(), vc_pos[2].lane1(), vc_pos[3].lane0(), vc_pos[3].lane1(),
                    ];
                    let cn_arr = [
                        vc_neg[0].lane0(), vc_neg[0].lane1(), vc_neg[1].lane0(), vc_neg[1].lane1(),
                        vc_neg[2].lane0(), vc_neg[2].lane1(), vc_neg[3].lane0(), vc_neg[3].lane1(),
                    ];
                    let mut c_sel = [0.0f64; 8];
                    let old_bits = vbits;
                    for k in 0..8 {
                        c_sel[k] = if b[k] != 0 { cp_arr[p[k]] } else { cn_arr[p[k]] };
                        vbits[k] = (old_bits[p[k]] << 1) | (b[k] as u64);
                    }

                    let out_bit = ((vbits[0] >> (EC_TRACEBACK - 1)) & 1) as u8;
                    for k in 1..8 {
                        if (((vbits[k] >> (EC_TRACEBACK - 1)) & 1) as u8) != out_bit {
                            c_sel[k] = 1e20;
                        }
                    }
                    vcost = [
                        D2::new([c_sel[0], c_sel[1]]),
                        D2::new([c_sel[2], c_sel[3]]),
                        D2::new([c_sel[4], c_sel[5]]),
                        D2::new([c_sel[6], c_sel[7]]),
                    ];

                    bits = (bits << 1) | (out_bit as u32);
                    bit_count += 1;
                    if (bit_count & 7) == 0 {
                        let base_c = vcost[0].min(vcost[1]).min(vcost[2].min(vcost[3])).min_lane();
                        let vbase = D2::splat(base_c);
                        for g in 0..4 {
                            vcost[g] = vcost[g].sub(vbase).max(vzero);
                        }

                        let mut diverged = false;
                        for g in 0..4 {
                            let c0 = vcost[g].lane0();
                            let c1 = vcost[g].lane1();
                            if (c0 < 1e19 || c1 < 1e19)
                                && (vs1[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs2[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs3[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs4[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs5[g].any_exceeds(TRELLIS_STATE_LIMIT))
                            {
                                for s in [vs1[g], vs2[g], vs3[g], vs4[g], vs5[g]] {
                                    if (c0 < 1e19 && !(s.lane0().abs() <= TRELLIS_STATE_LIMIT))
                                        || (c1 < 1e19 && !(s.lane1().abs() <= TRELLIS_STATE_LIMIT))
                                    {
                                        diverged = true;
                                        break;
                                    }
                                }
                                if diverged {
                                    break;
                                }
                            }
                        }
                        if diverged {
                            vs1 = [vzero; 4]; vs2 = [vzero; 4]; vs3 = [vzero; 4];
                            vs4 = [vzero; 4]; vs5 = [vzero; 4];
                            vcost = [
                                D2::new([0.0, 1e20]),
                                D2::new([1e20, 1e20]),
                                D2::new([1e20, 1e20]),
                                D2::new([1e20, 1e20]),
                            ];
                            h_isi = 0.0;
                        }
                    }
                }
            }
            out.push(bits);
        }

        let store8 = |v: [D2; 4]| [
            v[0].lane0(), v[0].lane1(), v[1].lane0(), v[1].lane1(),
            v[2].lane0(), v[2].lane1(), v[3].lane0(), v[3].lane1(),
        ];
        let (a1, a2, a3, a4, a5, ay, ac) = (
            store8(vs1), store8(vs2), store8(vs3), store8(vs4), store8(vs5), store8(vy), store8(vcost),
        );
        for k in 0..8 {
            self.beam[k] = TrellisPath5 {
                s1: a1[k], s2: a2[k], s3: a3[k], s4: a4[k], s5: a5[k],
                y: ay[k], cost: ac[k], bits: vbits[k],
            };
        }
        dither.rng = rng;
        dither.prev_gauss = prev_gauss;
        dither.prev_gauss2 = prev_gauss2;
        dither.isi_h = h_isi;
    }
}

impl Ec7State<4> {
    /// Register-resident SoA `D2` (`float64x2_t` NEON on ARM64) 7th-order Trellis (`M = 4`).
    fn run_d2(&mut self, x: &[f64], width: usize, curve: &mut Curve, dither: &mut DitherState, out: &mut Vec<u32>) {
        let step = 1.0 / width as f64;
        let mut rng = dither.rng;
        let mut prev_gauss = dither.prev_gauss;
        let mut prev_gauss2 = dither.prev_gauss2;
        let mut h_isi = dither.isi_h;
        let d_scale = self.d_scale;
        let k_isi = self.k_isi;
        let isi_flip = k_isi * (1.0 - ISI_TARGET_TR_TRELLIS);
        let isi_same = k_isi * (-ISI_TARGET_TR_TRELLIS);

        let mut prev_ymask: usize = ((self.beam[0].y >= 0.0) as usize)
            | (((self.beam[1].y >= 0.0) as usize) << 1)
            | (((self.beam[2].y >= 0.0) as usize) << 2)
            | (((self.beam[3].y >= 0.0) as usize) << 3);

        let load4 = |f: fn(&TrellisPath7) -> f64| -> [D2; 2] {
            [D2::new([f(&self.beam[0]), f(&self.beam[1])]), D2::new([f(&self.beam[2]), f(&self.beam[3])])]
        };
        let mut vs1 = load4(|p| p.s1);
        let mut vs2 = load4(|p| p.s2);
        let mut vs3 = load4(|p| p.s3);
        let mut vs4 = load4(|p| p.s4);
        let mut vs5 = load4(|p| p.s5);
        let mut vs6 = load4(|p| p.s6);
        let mut vs7 = load4(|p| p.s7);
        let mut vy = load4(|p| p.y);
        let mut vcost = load4(|p| p.cost.min(1e20));
        let mut vbits = [self.beam[0].bits, self.beam[1].bits, self.beam[2].bits, self.beam[3].bits];

        let vleak = D2::splat(self.p.leak);
        let vc1 = D2::splat(CIFFR_7_C[0]);
        let vc2 = D2::splat(CIFFR_7_C[1]);
        let vc3 = D2::splat(CIFFR_7_C[2]);
        let vc4 = D2::splat(CIFFR_7_C[3]);
        let vc5 = D2::splat(CIFFR_7_C[4]);
        let vc6 = D2::splat(CIFFR_7_C[5]);
        let vc7 = D2::splat(CIFFR_7_C[6]);
        let vg1 = D2::splat(self.p.g1);
        let vg2 = D2::splat(self.p.g2);
        let vg3 = D2::splat(self.p.g3);
        let va1 = D2::splat(self.p.a[0]);
        let va2 = D2::splat(self.p.a[1]);
        let va3 = D2::splat(self.p.a[2]);
        let va4 = D2::splat(self.p.a[3]);
        let va5 = D2::splat(self.p.a[4]);
        let va6 = D2::splat(self.p.a[5]);
        let va7 = D2::splat(self.p.a[6]);
        let vt = self.terminal.w.map(|row| row.map(D2::splat));
        let vtb = self.terminal.b.map(D2::splat);
        let vfree = self.terminal.free.map(D2::splat);
        let vone = D2::splat(1.0);
        let vzero = D2::splat(0.0);

        out.reserve(x.len() * width / 32);
        for word in x.chunks_exact(32 / width) {
            let mut bits = 0u32;
            let mut bit_count = 0usize;
            for &sample in word {
                let mut r = curve.next(sample, step);
                for _ in 0..width {
                    let u = r[0];
                    r[0] += r[1];
                    r[1] += r[2];
                    r[2] += r[3];

                    let d = next_reg_hp_gauss(&mut rng, &mut prev_gauss, &mut prev_gauss2, d_scale);
                    let vu = D2::splat(u);
                    let vud = D2::splat(u + d);
                    let visi = D2::splat(ISI_TRELLIS_WEIGHT * h_isi);

                    let mut ns1 = [vzero; 2];
                    let mut ns2 = [vzero; 2];
                    let mut ns3 = [vzero; 2];
                    let mut ns4 = [vzero; 2];
                    let mut ns5 = [vzero; 2];
                    let mut ns6 = [vzero; 2];
                    let mut ns7 = [vzero; 2];
                    let mut vc_pos = [vzero; 2];
                    let mut vc_neg = [vzero; 2];
                    let mut vr_pos = [vzero; 2];
                    let mut vr_neg = [vzero; 2];

                    for g in 0..2 {
                        let s1 = vs1[g].mul(vleak).fma(vc1, vu.sub(vy[g]));
                        let s2 = vs2[g].mul(vleak).fnma(vg1, vs3[g]).fma(vc2, s1);
                        let s3 = vs3[g].mul(vleak).fma(vc3, s2);
                        let s4 = vs4[g].mul(vleak).fnma(vg2, vs5[g]).fma(vc4, s3);
                        let s5 = vs5[g].mul(vleak).fma(vc5, s4);
                        let s6 = vs6[g].mul(vleak).fnma(vg3, vs7[g]).fma(vc6, s5);
                        let s7 = vs7[g].mul(vleak).fma(vc7, s6);

                        let sig_a = vud.fma(va1, s1).fma(va3, s3).fma(va5, s5);
                        let sig_b = va2.mul(s2).fma(va4, s4).fma(va6, s6);
                        let sigma = sig_a.add(sig_b).fma(va7, s7);

                        let e_pos = sigma.sub(vone);
                        let e_neg = sigma.add(vone);
                        let vpen = visi.mul(vy[g]);
                        let cp = vcost[g].fma(e_pos, e_pos).add(vpen.neg().max(vzero));
                        let cn = vcost[g].fma(e_neg, e_neg).add(vpen.max(vzero));

                        let mut rp = cp;
                        let mut rn = cn;
                        for dir in 0..2 {
                            let w = &vt[dir];
                            let b = vtb[dir];
                            let free = vfree[dir];
                            let qa = b.mul(vu).fma(w[0], s1).fma(w[2], s3).fma(w[4], s5).fma(w[6], s7);
                            let qb = w[1].mul(s2).fma(w[3], s4).fma(w[5], s6);
                            let q = qa.add(qb);
                            let qp = q.sub(b).abs().sub(free).max(vzero);
                            let qn = q.add(b).abs().sub(free).max(vzero);
                            rp = rp.fma(qp, qp);
                            rn = rn.fma(qn, qn);
                        }
                        ns1[g] = s1; ns2[g] = s2; ns3[g] = s3; ns4[g] = s4;
                        ns5[g] = s5; ns6[g] = s6; ns7[g] = s7;
                        vc_pos[g] = cp; vc_neg[g] = cn;
                        vr_pos[g] = rp; vr_neg[g] = rn;
                    }

                    let pos_bits = F4::join(vr_pos[0], vr_pos[1]).bits();
                    let neg_bits = F4::join(vr_neg[0], vr_neg[1]).bits();
                    let w = select_top4_of_8_fast(pos_bits, neg_bits);
                    let p = [w[0] & 3, w[1] & 3, w[2] & 3, w[3] & 3];

                    vs1 = gather4_d2(ns1, p);
                    vs2 = gather4_d2(ns2, p);
                    vs3 = gather4_d2(ns3, p);
                    vs4 = gather4_d2(ns4, p);
                    vs5 = gather4_d2(ns5, p);
                    vs6 = gather4_d2(ns6, p);
                    vs7 = gather4_d2(ns7, p);

                    let b0 = ((w[0] & 4) == 0) as usize;
                    let b1 = ((w[1] & 4) == 0) as usize;
                    let b2 = ((w[2] & 4) == 0) as usize;
                    let b3 = ((w[3] & 4) == 0) as usize;
                    let y_mask = b0 | (b1 << 1) | (b2 << 2) | (b3 << 3);
                    vy = [
                        D2::new([if b0 != 0 { 1.0 } else { -1.0 }, if b1 != 0 { 1.0 } else { -1.0 }]),
                        D2::new([if b2 != 0 { 1.0 } else { -1.0 }, if b3 != 0 { 1.0 } else { -1.0 }]),
                    ];

                    let flipped = (b0 ^ ((prev_ymask >> p[0]) & 1)) != 0;
                    prev_ymask = y_mask;
                    h_isi = (h_isi + if flipped { isi_flip } else { isi_same })
                        .clamp(-ISI_MAX_H_TRELLIS, ISI_MAX_H_TRELLIS);

                    let cp_arr = [vc_pos[0].lane0(), vc_pos[0].lane1(), vc_pos[1].lane0(), vc_pos[1].lane1()];
                    let cn_arr = [vc_neg[0].lane0(), vc_neg[0].lane1(), vc_neg[1].lane0(), vc_neg[1].lane1()];
                    let mut c_sel = [
                        if b0 != 0 { cp_arr[p[0]] } else { cn_arr[p[0]] },
                        if b1 != 0 { cp_arr[p[1]] } else { cn_arr[p[1]] },
                        if b2 != 0 { cp_arr[p[2]] } else { cn_arr[p[2]] },
                        if b3 != 0 { cp_arr[p[3]] } else { cn_arr[p[3]] },
                    ];
                    let old_bits = vbits;
                    vbits = [
                        (old_bits[p[0]] << 1) | (b0 as u64),
                        (old_bits[p[1]] << 1) | (b1 as u64),
                        (old_bits[p[2]] << 1) | (b2 as u64),
                        (old_bits[p[3]] << 1) | (b3 as u64),
                    ];

                    let out_bit = ((vbits[0] >> (EC_TRACEBACK - 1)) & 1) as u8;
                    for k in 1..4 {
                        if (((vbits[k] >> (EC_TRACEBACK - 1)) & 1) as u8) != out_bit {
                            c_sel[k] = 1e20;
                        }
                    }
                    vcost = [D2::new([c_sel[0], c_sel[1]]), D2::new([c_sel[2], c_sel[3]])];

                    bits = (bits << 1) | (out_bit as u32);
                    bit_count += 1;
                    if (bit_count & 7) == 0 {
                        let base_c = vcost[0].min(vcost[1]).min_lane();
                        let vbase = D2::splat(base_c);
                        vcost[0] = vcost[0].sub(vbase).max(vzero);
                        vcost[1] = vcost[1].sub(vbase).max(vzero);

                        let mut diverged = false;
                        for g in 0..2 {
                            let c0 = vcost[g].lane0();
                            let c1 = vcost[g].lane1();
                            if (c0 < 1e19 || c1 < 1e19)
                                && (vs1[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs2[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs3[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs4[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs5[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs6[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs7[g].any_exceeds(TRELLIS_STATE_LIMIT))
                            {
                                for s in [vs1[g], vs2[g], vs3[g], vs4[g], vs5[g], vs6[g], vs7[g]] {
                                    if (c0 < 1e19 && !(s.lane0().abs() <= TRELLIS_STATE_LIMIT))
                                        || (c1 < 1e19 && !(s.lane1().abs() <= TRELLIS_STATE_LIMIT))
                                    {
                                        diverged = true;
                                        break;
                                    }
                                }
                                if diverged {
                                    break;
                                }
                            }
                        }
                        if diverged {
                            vs1 = [vzero; 2]; vs2 = [vzero; 2]; vs3 = [vzero; 2]; vs4 = [vzero; 2];
                            vs5 = [vzero; 2]; vs6 = [vzero; 2]; vs7 = [vzero; 2];
                            vcost = [D2::new([0.0, 1e20]), D2::new([1e20, 1e20])];
                            h_isi = 0.0;
                        }
                    }
                }
            }
            out.push(bits);
        }

        let store4 = |v: [D2; 2]| [v[0].lane0(), v[0].lane1(), v[1].lane0(), v[1].lane1()];
        let (a1, a2, a3, a4, a5, a6, a7, ay, ac) = (
            store4(vs1), store4(vs2), store4(vs3), store4(vs4),
            store4(vs5), store4(vs6), store4(vs7), store4(vy), store4(vcost),
        );
        for k in 0..4 {
            self.beam[k] = TrellisPath7 {
                s1: a1[k], s2: a2[k], s3: a3[k], s4: a4[k], s5: a5[k], s6: a6[k], s7: a7[k],
                y: ay[k], cost: ac[k], bits: vbits[k],
            };
        }
        dither.rng = rng;
        dither.prev_gauss = prev_gauss;
        dither.prev_gauss2 = prev_gauss2;
        dither.isi_h = h_isi;
    }
}

impl Ec7State<8> {
    /// Register-resident SoA `D2` (`float64x2_t` NEON on ARM64) 7th-order Trellis (`M = 8`).
    fn run_d2(&mut self, x: &[f64], width: usize, curve: &mut Curve, dither: &mut DitherState, out: &mut Vec<u32>) {
        let step = 1.0 / width as f64;
        let mut rng = dither.rng;
        let mut prev_gauss = dither.prev_gauss;
        let mut prev_gauss2 = dither.prev_gauss2;
        let mut h_isi = dither.isi_h;
        let d_scale = self.d_scale;
        let k_isi = self.k_isi;
        let isi_flip = k_isi * (1.0 - ISI_TARGET_TR_TRELLIS);
        let isi_same = k_isi * (-ISI_TARGET_TR_TRELLIS);

        let mut prev_ymask: usize = 0;
        for k in 0..8 {
            if self.beam[k].y >= 0.0 {
                prev_ymask |= 1 << k;
            }
        }

        let load8 = |f: fn(&TrellisPath7) -> f64| -> [D2; 4] {
            [
                D2::new([f(&self.beam[0]), f(&self.beam[1])]),
                D2::new([f(&self.beam[2]), f(&self.beam[3])]),
                D2::new([f(&self.beam[4]), f(&self.beam[5])]),
                D2::new([f(&self.beam[6]), f(&self.beam[7])]),
            ]
        };
        let mut vs1 = load8(|p| p.s1);
        let mut vs2 = load8(|p| p.s2);
        let mut vs3 = load8(|p| p.s3);
        let mut vs4 = load8(|p| p.s4);
        let mut vs5 = load8(|p| p.s5);
        let mut vs6 = load8(|p| p.s6);
        let mut vs7 = load8(|p| p.s7);
        let mut vy = load8(|p| p.y);
        let mut vcost = load8(|p| p.cost.min(1e20));
        let mut vbits = [
            self.beam[0].bits, self.beam[1].bits, self.beam[2].bits, self.beam[3].bits,
            self.beam[4].bits, self.beam[5].bits, self.beam[6].bits, self.beam[7].bits,
        ];

        let vleak = D2::splat(self.p.leak);
        let vc1 = D2::splat(CIFFR_7_C[0]);
        let vc2 = D2::splat(CIFFR_7_C[1]);
        let vc3 = D2::splat(CIFFR_7_C[2]);
        let vc4 = D2::splat(CIFFR_7_C[3]);
        let vc5 = D2::splat(CIFFR_7_C[4]);
        let vc6 = D2::splat(CIFFR_7_C[5]);
        let vc7 = D2::splat(CIFFR_7_C[6]);
        let vg1 = D2::splat(self.p.g1);
        let vg2 = D2::splat(self.p.g2);
        let vg3 = D2::splat(self.p.g3);
        let va1 = D2::splat(self.p.a[0]);
        let va2 = D2::splat(self.p.a[1]);
        let va3 = D2::splat(self.p.a[2]);
        let va4 = D2::splat(self.p.a[3]);
        let va5 = D2::splat(self.p.a[4]);
        let va6 = D2::splat(self.p.a[5]);
        let va7 = D2::splat(self.p.a[6]);
        let vt = self.terminal.w.map(|row| row.map(D2::splat));
        let vtb = self.terminal.b.map(D2::splat);
        let vfree = self.terminal.free.map(D2::splat);
        let vone = D2::splat(1.0);
        let vzero = D2::splat(0.0);

        out.reserve(x.len() * width / 32);
        for word in x.chunks_exact(32 / width) {
            let mut bits = 0u32;
            let mut bit_count = 0usize;
            for &sample in word {
                let mut r = curve.next(sample, step);
                for _ in 0..width {
                    let u = r[0];
                    r[0] += r[1];
                    r[1] += r[2];
                    r[2] += r[3];

                    let d = next_reg_hp_gauss(&mut rng, &mut prev_gauss, &mut prev_gauss2, d_scale);
                    let vu = D2::splat(u);
                    let vud = D2::splat(u + d);
                    let visi = D2::splat(ISI_TRELLIS_WEIGHT * h_isi);

                    let mut ns1 = [vzero; 4];
                    let mut ns2 = [vzero; 4];
                    let mut ns3 = [vzero; 4];
                    let mut ns4 = [vzero; 4];
                    let mut ns5 = [vzero; 4];
                    let mut ns6 = [vzero; 4];
                    let mut ns7 = [vzero; 4];
                    let mut vc_pos = [vzero; 4];
                    let mut vc_neg = [vzero; 4];
                    let mut vr_pos = [vzero; 4];
                    let mut vr_neg = [vzero; 4];

                    for g in 0..4 {
                        let s1 = vs1[g].mul(vleak).fma(vc1, vu.sub(vy[g]));
                        let s2 = vs2[g].mul(vleak).fnma(vg1, vs3[g]).fma(vc2, s1);
                        let s3 = vs3[g].mul(vleak).fma(vc3, s2);
                        let s4 = vs4[g].mul(vleak).fnma(vg2, vs5[g]).fma(vc4, s3);
                        let s5 = vs5[g].mul(vleak).fma(vc5, s4);
                        let s6 = vs6[g].mul(vleak).fnma(vg3, vs7[g]).fma(vc6, s5);
                        let s7 = vs7[g].mul(vleak).fma(vc7, s6);

                        let sig_a = vud.fma(va1, s1).fma(va3, s3).fma(va5, s5);
                        let sig_b = va2.mul(s2).fma(va4, s4).fma(va6, s6);
                        let sigma = sig_a.add(sig_b).fma(va7, s7);

                        let e_pos = sigma.sub(vone);
                        let e_neg = sigma.add(vone);
                        let vpen = visi.mul(vy[g]);
                        let cp = vcost[g].fma(e_pos, e_pos).add(vpen.neg().max(vzero));
                        let cn = vcost[g].fma(e_neg, e_neg).add(vpen.max(vzero));

                        let mut rp = cp;
                        let mut rn = cn;
                        for dir in 0..2 {
                            let w = &vt[dir];
                            let b = vtb[dir];
                            let free = vfree[dir];
                            let qa = b.mul(vu).fma(w[0], s1).fma(w[2], s3).fma(w[4], s5).fma(w[6], s7);
                            let qb = w[1].mul(s2).fma(w[3], s4).fma(w[5], s6);
                            let q = qa.add(qb);
                            let qp = q.sub(b).abs().sub(free).max(vzero);
                            let qn = q.add(b).abs().sub(free).max(vzero);
                            rp = rp.fma(qp, qp);
                            rn = rn.fma(qn, qn);
                        }
                        ns1[g] = s1; ns2[g] = s2; ns3[g] = s3; ns4[g] = s4;
                        ns5[g] = s5; ns6[g] = s6; ns7[g] = s7;
                        vc_pos[g] = cp; vc_neg[g] = cn;
                        vr_pos[g] = rp; vr_neg[g] = rn;
                    }

                    let pos_lo = F4::join(vr_pos[0], vr_pos[1]).bits();
                    let pos_hi = F4::join(vr_pos[2], vr_pos[3]).bits();
                    let neg_lo = F4::join(vr_neg[0], vr_neg[1]).bits();
                    let neg_hi = F4::join(vr_neg[2], vr_neg[3]).bits();
                    let w = select_top8_of_16_fast(pos_lo, pos_hi, neg_lo, neg_hi);
                    let p = [w[0] & 7, w[1] & 7, w[2] & 7, w[3] & 7, w[4] & 7, w[5] & 7, w[6] & 7, w[7] & 7];

                    vs1 = gather8_d2(ns1, p);
                    vs2 = gather8_d2(ns2, p);
                    vs3 = gather8_d2(ns3, p);
                    vs4 = gather8_d2(ns4, p);
                    vs5 = gather8_d2(ns5, p);
                    vs6 = gather8_d2(ns6, p);
                    vs7 = gather8_d2(ns7, p);

                    let mut b = [0usize; 8];
                    let mut y_mask = 0usize;
                    for k in 0..8 {
                        b[k] = ((w[k] & 8) == 0) as usize;
                        y_mask |= b[k] << k;
                    }
                    vy = [
                        D2::new([if b[0] != 0 { 1.0 } else { -1.0 }, if b[1] != 0 { 1.0 } else { -1.0 }]),
                        D2::new([if b[2] != 0 { 1.0 } else { -1.0 }, if b[3] != 0 { 1.0 } else { -1.0 }]),
                        D2::new([if b[4] != 0 { 1.0 } else { -1.0 }, if b[5] != 0 { 1.0 } else { -1.0 }]),
                        D2::new([if b[6] != 0 { 1.0 } else { -1.0 }, if b[7] != 0 { 1.0 } else { -1.0 }]),
                    ];

                    let flipped = (b[0] ^ ((prev_ymask >> p[0]) & 1)) != 0;
                    prev_ymask = y_mask;
                    h_isi = (h_isi + if flipped { isi_flip } else { isi_same })
                        .clamp(-ISI_MAX_H_TRELLIS, ISI_MAX_H_TRELLIS);

                    let cp_arr = [
                        vc_pos[0].lane0(), vc_pos[0].lane1(), vc_pos[1].lane0(), vc_pos[1].lane1(),
                        vc_pos[2].lane0(), vc_pos[2].lane1(), vc_pos[3].lane0(), vc_pos[3].lane1(),
                    ];
                    let cn_arr = [
                        vc_neg[0].lane0(), vc_neg[0].lane1(), vc_neg[1].lane0(), vc_neg[1].lane1(),
                        vc_neg[2].lane0(), vc_neg[2].lane1(), vc_neg[3].lane0(), vc_neg[3].lane1(),
                    ];
                    let mut c_sel = [0.0f64; 8];
                    let old_bits = vbits;
                    for k in 0..8 {
                        c_sel[k] = if b[k] != 0 { cp_arr[p[k]] } else { cn_arr[p[k]] };
                        vbits[k] = (old_bits[p[k]] << 1) | (b[k] as u64);
                    }

                    let out_bit = ((vbits[0] >> (EC_TRACEBACK - 1)) & 1) as u8;
                    for k in 1..8 {
                        if (((vbits[k] >> (EC_TRACEBACK - 1)) & 1) as u8) != out_bit {
                            c_sel[k] = 1e20;
                        }
                    }
                    vcost = [
                        D2::new([c_sel[0], c_sel[1]]),
                        D2::new([c_sel[2], c_sel[3]]),
                        D2::new([c_sel[4], c_sel[5]]),
                        D2::new([c_sel[6], c_sel[7]]),
                    ];

                    bits = (bits << 1) | (out_bit as u32);
                    bit_count += 1;
                    if (bit_count & 7) == 0 {
                        let base_c = vcost[0].min(vcost[1]).min(vcost[2].min(vcost[3])).min_lane();
                        let vbase = D2::splat(base_c);
                        for g in 0..4 {
                            vcost[g] = vcost[g].sub(vbase).max(vzero);
                        }

                        let mut diverged = false;
                        for g in 0..4 {
                            let c0 = vcost[g].lane0();
                            let c1 = vcost[g].lane1();
                            if (c0 < 1e19 || c1 < 1e19)
                                && (vs1[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs2[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs3[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs4[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs5[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs6[g].any_exceeds(TRELLIS_STATE_LIMIT)
                                    || vs7[g].any_exceeds(TRELLIS_STATE_LIMIT))
                            {
                                for s in [vs1[g], vs2[g], vs3[g], vs4[g], vs5[g], vs6[g], vs7[g]] {
                                    if (c0 < 1e19 && !(s.lane0().abs() <= TRELLIS_STATE_LIMIT))
                                        || (c1 < 1e19 && !(s.lane1().abs() <= TRELLIS_STATE_LIMIT))
                                    {
                                        diverged = true;
                                        break;
                                    }
                                }
                                if diverged {
                                    break;
                                }
                            }
                        }
                        if diverged {
                            vs1 = [vzero; 4]; vs2 = [vzero; 4]; vs3 = [vzero; 4]; vs4 = [vzero; 4];
                            vs5 = [vzero; 4]; vs6 = [vzero; 4]; vs7 = [vzero; 4];
                            vcost = [
                                D2::new([0.0, 1e20]),
                                D2::new([1e20, 1e20]),
                                D2::new([1e20, 1e20]),
                                D2::new([1e20, 1e20]),
                            ];
                            h_isi = 0.0;
                        }
                    }
                }
            }
            out.push(bits);
        }

        let store8 = |v: [D2; 4]| [
            v[0].lane0(), v[0].lane1(), v[1].lane0(), v[1].lane1(),
            v[2].lane0(), v[2].lane1(), v[3].lane0(), v[3].lane1(),
        ];
        let (a1, a2, a3, a4, a5, a6, a7, ay, ac) = (
            store8(vs1), store8(vs2), store8(vs3), store8(vs4),
            store8(vs5), store8(vs6), store8(vs7), store8(vy), store8(vcost),
        );
        for k in 0..8 {
            self.beam[k] = TrellisPath7 {
                s1: a1[k], s2: a2[k], s3: a3[k], s4: a4[k], s5: a5[k], s6: a6[k], s7: a7[k],
                y: ay[k], cost: ac[k], bits: vbits[k],
            };
        }
        dither.rng = rng;
        dither.prev_gauss = prev_gauss;
        dither.prev_gauss2 = prev_gauss2;
        dither.isi_h = h_isi;
    }
}

/// Shared x86_64 AVX2 helpers used by `mash7.rs`.
#[cfg(target_arch = "x86_64")]
pub(crate) const LANE_PERM_64: [i64; 4] = [
    0x0000_0001_0000_0000u64 as i64,
    0x0000_0003_0000_0002u64 as i64,
    0x0000_0005_0000_0004u64 as i64,
    0x0000_0007_0000_0006u64 as i64,
];

#[cfg(target_arch = "x86_64")]
pub(crate) const Y_MASK_LUT: [[f64; 4]; 16] = [
    [-1.0, -1.0, -1.0, -1.0], [ 1.0, -1.0, -1.0, -1.0], [-1.0,  1.0, -1.0, -1.0], [ 1.0,  1.0, -1.0, -1.0],
    [-1.0, -1.0,  1.0, -1.0], [ 1.0, -1.0,  1.0, -1.0], [-1.0,  1.0,  1.0, -1.0], [ 1.0,  1.0,  1.0, -1.0],
    [-1.0, -1.0, -1.0,  1.0], [ 1.0, -1.0, -1.0,  1.0], [-1.0,  1.0, -1.0,  1.0], [ 1.0,  1.0, -1.0,  1.0],
    [-1.0, -1.0,  1.0,  1.0], [ 1.0, -1.0,  1.0,  1.0], [-1.0,  1.0,  1.0,  1.0], [ 1.0,  1.0,  1.0,  1.0],
];

#[cfg(target_arch = "x86_64")]
pub(crate) const Y_BIT_LUT: [[i64; 4]; 16] = [
    [0, 0, 0, 0], [1, 0, 0, 0], [0, 1, 0, 0], [1, 1, 0, 0],
    [0, 0, 1, 0], [1, 0, 1, 0], [0, 1, 1, 0], [1, 1, 1, 0],
    [0, 0, 0, 1], [1, 0, 0, 1], [0, 1, 0, 1], [1, 1, 0, 1],
    [0, 0, 1, 1], [1, 0, 1, 1], [0, 1, 1, 1], [1, 1, 1, 1],
];

#[cfg(target_arch = "x86_64")]
pub(crate) const BLEND_HI_LUT: [[f64; 4]; 16] = [
    [ 0.0,  0.0,  0.0,  0.0], [-0.0,  0.0,  0.0,  0.0], [ 0.0, -0.0,  0.0,  0.0], [-0.0, -0.0,  0.0,  0.0],
    [ 0.0,  0.0, -0.0,  0.0], [-0.0,  0.0, -0.0,  0.0], [ 0.0, -0.0, -0.0,  0.0], [-0.0, -0.0, -0.0,  0.0],
    [ 0.0,  0.0,  0.0, -0.0], [-0.0,  0.0,  0.0, -0.0], [ 0.0, -0.0,  0.0, -0.0], [-0.0, -0.0,  0.0, -0.0],
    [ 0.0,  0.0, -0.0, -0.0], [-0.0,  0.0, -0.0, -0.0], [ 0.0, -0.0, -0.0, -0.0], [-0.0, -0.0, -0.0, -0.0],
];

#[inline(always)]
fn cmp_swap_u64(a: &mut u64, b: &mut u64) {
    let x = *a;
    let y = *b;
    *a = x.min(y);
    *b = x.max(y);
}

#[inline(always)]
fn sort8_u64(v: &mut [u64; 8]) {
    let [mut v0, mut v1, mut v2, mut v3, mut v4, mut v5, mut v6, mut v7] = *v;
    cmp_swap_u64(&mut v0, &mut v1);
    cmp_swap_u64(&mut v2, &mut v3);
    cmp_swap_u64(&mut v4, &mut v5);
    cmp_swap_u64(&mut v6, &mut v7);
    cmp_swap_u64(&mut v0, &mut v2);
    cmp_swap_u64(&mut v1, &mut v3);
    cmp_swap_u64(&mut v4, &mut v6);
    cmp_swap_u64(&mut v5, &mut v7);
    cmp_swap_u64(&mut v1, &mut v2);
    cmp_swap_u64(&mut v5, &mut v6);
    cmp_swap_u64(&mut v0, &mut v4);
    cmp_swap_u64(&mut v1, &mut v5);
    cmp_swap_u64(&mut v2, &mut v6);
    cmp_swap_u64(&mut v3, &mut v7);
    cmp_swap_u64(&mut v2, &mut v4);
    cmp_swap_u64(&mut v3, &mut v5);
    cmp_swap_u64(&mut v1, &mut v2);
    cmp_swap_u64(&mut v3, &mut v4);
    cmp_swap_u64(&mut v5, &mut v6);
    *v = [v0, v1, v2, v3, v4, v5, v6, v7];
}

#[inline(always)]
pub(crate) fn select_top8_of_16_fast(
    pos_lo: [u32; 4],
    pos_hi: [u32; 4],
    neg_lo: [u32; 4],
    neg_hi: [u32; 4],
) -> [usize; 8] {
    let mut l = [
        ((pos_lo[0] as u64) << 4) | 0,
        ((pos_lo[1] as u64) << 4) | 1,
        ((pos_lo[2] as u64) << 4) | 2,
        ((pos_lo[3] as u64) << 4) | 3,
        ((pos_hi[0] as u64) << 4) | 4,
        ((pos_hi[1] as u64) << 4) | 5,
        ((pos_hi[2] as u64) << 4) | 6,
        ((pos_hi[3] as u64) << 4) | 7,
    ];
    let mut h = [
        ((neg_lo[0] as u64) << 4) | 8,
        ((neg_lo[1] as u64) << 4) | 9,
        ((neg_lo[2] as u64) << 4) | 10,
        ((neg_lo[3] as u64) << 4) | 11,
        ((neg_hi[0] as u64) << 4) | 12,
        ((neg_hi[1] as u64) << 4) | 13,
        ((neg_hi[2] as u64) << 4) | 14,
        ((neg_hi[3] as u64) << 4) | 15,
    ];
    for i in 0..8 {
        cmp_swap_u64(&mut l[i], &mut h[i]);
    }
    sort8_u64(&mut l);
    sort8_u64(&mut h);
    [
        (l[0] & 15) as usize,
        (l[1].min(h[6]) & 15) as usize,
        (l[2].min(h[5]) & 15) as usize,
        (l[3].min(h[4]) & 15) as usize,
        (l[4].min(h[3]) & 15) as usize,
        (l[5].min(h[2]) & 15) as usize,
        (l[6].min(h[1]) & 15) as usize,
        (l[7].min(h[0]) & 15) as usize,
    ]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
pub(crate) unsafe fn permute8_pd(
    lo: std::arch::x86_64::__m256d,
    hi: std::arch::x86_64::__m256d,
    perm_lo: std::arch::x86_64::__m256i,
    perm_hi: std::arch::x86_64::__m256i,
    blend_lo: std::arch::x86_64::__m256d,
    blend_hi: std::arch::x86_64::__m256d,
) -> (std::arch::x86_64::__m256d, std::arch::x86_64::__m256d) {
    use std::arch::x86_64::*;
    let l0 = _mm256_castsi256_pd(_mm256_permutevar8x32_epi32(_mm256_castpd_si256(lo), perm_lo));
    let h0 = _mm256_castsi256_pd(_mm256_permutevar8x32_epi32(_mm256_castpd_si256(hi), perm_lo));
    let out_lo = _mm256_blendv_pd(l0, h0, blend_lo);
    let l1 = _mm256_castsi256_pd(_mm256_permutevar8x32_epi32(_mm256_castpd_si256(lo), perm_hi));
    let h1 = _mm256_castsi256_pd(_mm256_permutevar8x32_epi32(_mm256_castpd_si256(hi), perm_hi));
    let out_hi = _mm256_blendv_pd(l1, h1, blend_hi);
    (out_lo, out_hi)
}

#[inline(always)]
pub(crate) fn select_top4_of_8_fast(pos_bits: [u32; 4], neg_bits: [u32; 4]) -> [usize; 4] {
    let mut l0 = ((pos_bits[0] as u64) << 3) | 0;
    let mut l1 = ((pos_bits[1] as u64) << 3) | 1;
    let mut l2 = ((pos_bits[2] as u64) << 3) | 2;
    let mut l3 = ((pos_bits[3] as u64) << 3) | 3;
    let mut h0 = ((neg_bits[0] as u64) << 3) | 4;
    let mut h1 = ((neg_bits[1] as u64) << 3) | 5;
    let mut h2 = ((neg_bits[2] as u64) << 3) | 6;
    let mut h3 = ((neg_bits[3] as u64) << 3) | 7;

    cmp_swap_u64(&mut l0, &mut h0);
    cmp_swap_u64(&mut l1, &mut h1);
    cmp_swap_u64(&mut l2, &mut h2);
    cmp_swap_u64(&mut l3, &mut h3);

    cmp_swap_u64(&mut l0, &mut l1);
    cmp_swap_u64(&mut l2, &mut l3);
    cmp_swap_u64(&mut l0, &mut l2);
    cmp_swap_u64(&mut l1, &mut l3);
    cmp_swap_u64(&mut l1, &mut l2);

    cmp_swap_u64(&mut h0, &mut h1);
    cmp_swap_u64(&mut h2, &mut h3);
    cmp_swap_u64(&mut h0, &mut h2);
    cmp_swap_u64(&mut h1, &mut h3);
    cmp_swap_u64(&mut h1, &mut h2);

    let w0 = l0;
    let w1 = l1.min(h2);
    let w2 = l2.min(h1);
    let w3 = l3.min(h0);
    [(w0 & 7) as usize, (w1 & 7) as usize, (w2 & 7) as usize, (w3 & 7) as usize]
}

enum Any {
    Sdm5(Box<FastSdm5>),
    Sdm7(Box<FastSdm7>),
    Ec5(Box<FastEc5>),
    Ec7(Box<FastEc7>),
    Mash7(Box<Mash7Fast>),
    Cascade7(Box<DirectCascade7>),
}

/// Makes DSD of one channel using any of `rooPlayer`'s 6 canonical modulators,
/// accelerated for ARM64 Cortex-A72 NEON via `turbo.rs`.
pub struct Modulator {
    any: Any,
}

impl Modulator {
    /// `rate` is the multiple of 44.1 or 48 kHz (`64`, `128`, `256`, `512`).
    /// Both channels should use different seeds.
    pub fn new(kind: Kind, rate: u32, seed: u64) -> Self {
        let any = match kind {
            Kind::Sdm5 => Any::Sdm5(Box::new(FastSdm5::new(rate, seed))),
            Kind::Sdm7 => Any::Sdm7(Box::new(FastSdm7::new(rate, seed))),
            Kind::Ec5 => Any::Ec5(Box::new(FastEc5::new(rate, seed))),
            Kind::Ec7 => Any::Ec7(Box::new(FastEc7::new(rate, seed))),
            Kind::Mash7 => Any::Mash7(Box::new(Mash7Fast::new(rate, seed))),
            Kind::Cascade7 => Any::Cascade7(Box::new(DirectCascade7::new(rate, seed))),
        };
        Self { any }
    }

    /// Adds 32 bits, oldest first (MSB-first `u32`), for every `32 / width` samples.
    /// `x.len()` must be a multiple of `32 / width`.
    pub fn run(&mut self, x: &[f64], width: usize, out: &mut Vec<u32>) {
        debug_assert!(32 % width == 0 && x.len() % (32 / width) == 0);
        if x.is_empty() {
            return;
        }
        match &mut self.any {
            Any::Sdm5(m) => m.run(x, width, out),
            Any::Sdm7(m) => m.run(x, width, out),
            Any::Ec5(m) => m.run(x, width, out),
            Any::Ec7(m) => m.run(x, width, out),
            Any::Mash7(m) => m.run(x, width, out),
            Any::Cascade7(m) => m.run(x, width, out),
        }
    }
}

#[allow(dead_code)]
#[inline]
fn pack_lsb_bytes_to_msb_u32(lsb_bytes: &[u8], out: &mut Vec<u32>) {
    out.reserve(lsb_bytes.len() / 4);
    for c in lsb_bytes.chunks_exact(4) {
        out.push(u32::from_be_bytes([
            c[0].reverse_bits(),
            c[1].reverse_bits(),
            c[2].reverse_bits(),
            c[3].reverse_bits(),
        ]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_follows_an_overload() {
        for kind in Kind::ALL {
            let mut m = Modulator::new(kind, 64, 3);
            let mut out = Vec::new();
            let mut r = 1u32;
            // Square waves far above what fits, at 32 times 44.1 kHz
            let loud: Vec<f64> = (0..160_000)
                .map(|i| {
                    if i % 40 == 0 {
                        r = r.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    }
                    if r >> 31 == 0 { 3.0 } else { -3.0 }
                })
                .collect();
            m.run(&loud, 2, &mut out);
            out.clear();
            m.run(&vec![0.0; 320_000], 2, &mut out);
            // Averages of 1024 bits have next to nothing left of the shaped noise
            let tail = &out[out.len() / 2..];
            let worst = tail
                .chunks_exact(32)
                .map(|w| (w.iter().map(|w| w.count_ones()).sum::<u32>() as f64 / 512.0 - 1.0).abs())
                .fold(0.0, f64::max);
            assert!(worst < 0.02, "{kind:?}: {worst}");
        }
    }

    #[test]
    fn minus_3_dbfs_is_transparent_and_clean() {
        use rustfft::{num_complex::Complex, FftPlanner};
        use std::f64::consts::PI;

        let src_rate = 44_100.0 * 32.0; // 1.4112 MHz Stage-1B input
        let bh_sin12 = |n: usize| -> Vec<f64> {
            (0..n)
                .map(|i| {
                    let s = (PI * i as f64 / n as f64).sin();
                    let s2 = s * s;
                    let s4 = s2 * s2;
                    s4 * s4 * s4
                })
                .collect()
        };

        for (amp, label) in [(0.501187_f64, "-6 dBFS"), (0.707946_f64, "-3 dBFS")] {
            eprintln!("\n=== rooNAA (rooPlayer) Modulators @ 1 kHz {label} ===");
            for &(mult, fft_n) in &[(64u32, 131_072usize), (128, 262_144), (256, 262_144), (512, 524_288)] {
                let dsd_rate = 44_100.0 * mult as f64;
                let width = (mult / 32) as usize;
                let skip_bits = 65_536usize;
                let total_bits = skip_bits + fft_n;
                let total_in = total_bits / width;
                let sig_bin = ((1000.0 * fft_n as f64) / dsd_rate).round().max(1.0) as usize;
                let freq = sig_bin as f64 * dsd_rate / fft_n as f64;
                let x: Vec<f64> = (0..total_in)
                    .map(|i| amp * (2.0 * PI * freq * i as f64 / src_rate).sin())
                    .collect();
                let win = bh_sin12(fft_n);
                let mut planner = FftPlanner::<f64>::new();
                let fft = planner.plan_fft_forward(fft_n);
                let df = dsd_rate / fft_n as f64;
                let b_20 = (20.0 / df).ceil() as usize;
                let b_20k = ((20_000.0 / df).floor() as usize).min(fft_n / 2 - 1);
                let b_50k = ((50_000.0 / df).floor() as usize).min(fft_n / 2 - 1);

                eprintln!("--- DSD{mult} ({dsd_rate:.0} Hz) ---");
                for kind in Kind::ALL {
                    let mut m = Modulator::new(kind, mult, 1);
                    let mut words = Vec::with_capacity(total_bits / 32);
                    m.run(&x, width, &mut words);
                    let mut buf: Vec<Complex<f64>> = (0..fft_n)
                        .map(|i| {
                            let idx = skip_bits + i;
                            let w = words[idx >> 5];
                            let bit = (w >> (31 - (idx & 31))) & 1;
                            Complex::new((if bit == 1 { 1.0 } else { -1.0 }) * win[i], 0.0)
                        })
                        .collect();
                    fft.process(&mut buf);

                    let (mut sig_p, mut harm_p, mut n20_p, mut n20_50_p) = (0.0, 0.0, 0.0, 0.0);
                    for b in b_20..=b_50k {
                        let p = buf[b].norm_sqr();
                        if (b as isize - sig_bin as isize).abs() <= 7 {
                            sig_p += p;
                            continue;
                        }
                        if b <= b_20k {
                            let mut is_h = false;
                            for h in 2..=19 {
                                let hb = h * sig_bin;
                                if hb <= b_20k && (b as isize - hb as isize).abs() <= 4 {
                                    harm_p += p;
                                    is_h = true;
                                    break;
                                }
                            }
                            if !is_h {
                                n20_p += p;
                            }
                        } else {
                            n20_50_p += p;
                        }
                    }
                    let snr20 = 10.0 * (sig_p / n20_p.max(1e-35)).log10();
                    let thd = 10.0 * (harm_p / sig_p.max(1e-35)).max(1e-35).log10();
                    let snr50 = 10.0 * (sig_p / (n20_p + n20_50_p).max(1e-35)).log10();
                    let n20_50 = 10.0 * (n20_50_p / sig_p.max(1e-35)).max(1e-35).log10();
                    eprintln!("  {kind:<8?} | 0-20k SNR: {snr20:>7.2} dB | THD: {thd:>8.2} dB | 0-50k SNR: {snr50:>7.2} dB | 20-50k: {n20_50:>8.2} dB");
                    assert!(snr20 > 110.0, "{kind:?} DSD{mult} {label}: SNR {snr20:.2} dB");
                    assert!(thd < -115.0, "{kind:?} DSD{mult} {label}: THD {thd:.2} dB");
                }
            }
        }
    }
}
