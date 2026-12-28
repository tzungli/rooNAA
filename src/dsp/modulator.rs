//! One-bit modulators, ported from the DSP of rooPlayer (`crates/roo-dsp/src/dsd.rs`): the same noise
//! shaping and the same decisions, arranged for the processor of a Raspberry Pi 4.
//!
//! All of them are chains of integrators with feed-forward:
//!
//! ```text
//! s0 = leak s0 + c0 (u - y)          s(i) = leak s(i) + c(i) s(i-1) - g s(i+1)
//! level = u + sum a(i) s(i) + dither     next y = the sign of the level
//! ```
//!
//! `y` is known last, and everything depends on it, so the processor would mostly wait. Written as
//! matrices, one step is `s = A s + k (u - y)`, and the sum over the new states is
//! `(a A) s + (a k) (u - y)`. Its first part comes straight from the old states, while the chain
//! that `A` stands for is still being calculated.

use super::simd::{self, Random, D2, F4, I4};

const LEAK: f64 = 0.999999;
/// Full scale of PCM is half of what one bit can do, which is the reference level of DSD.
const SCALE: [f64; 2] = [0.50, 0.48];
/// 5th and 7th order.
const C5: [f64; 5] = [0.5, 0.5, 0.4, 0.3, 0.15];
const C7: [f64; 7] = [0.4, 0.4, 0.3, 0.3, 0.2, 0.2, 0.1];
const PATHS: usize = 4;
/// Integrator level that a stable modulator with paths does not reach.
const DIVERGED: f32 = 4.0;
const LOST: f32 = 1e30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// 5th order, decides at once.
    Sdm5,
    /// 7th order, decides at once.
    Sdm7,
    /// 5th order, follows four paths and decides 32 bits later.
    Ec5,
    /// 7th order, follows four paths and decides 32 bits later.
    Ec7,
}

impl Kind {
    /// Level of the bits for a full level of the samples.
    pub(super) fn scale(self) -> f64 {
        SCALE[matches!(self, Self::Sdm7 | Self::Ec7) as usize]
    }

    pub(super) const ALL: [Self; 4] = [Self::Sdm5, Self::Sdm7, Self::Ec5, Self::Ec7];
}

/// The noise shaping for one rate. `w`, `b` and `free` rate where a path is heading: two directions of
/// its states cost nothing up to `free`, and the square beyond.
#[derive(Clone, Copy)]
struct Shape<const N: usize> {
    /// Multiple of 44.1 or 48 kHz.
    rate: u32,
    g: [f64; 3],
    a: [f64; N],
    w: [[f64; N]; 2],
    b: [f64; 2],
    free: [f64; 2],
}

mod shapes {
    use super::Shape;

    pub(super) const SDM5: [Shape<5>; 4] = [
        Shape { rate: 512, g: [2.6753e-5, 1.8678e-4, 0.0], a: [1.167550, 0.882446, 0.571927, 0.330361, 0.211115], w: [[0.0; 5]; 2], b: [0.0; 2], free: [0.0; 2] },
        Shape { rate: 256, g: [1.0701e-4, 7.4710e-4, 0.0], a: [1.167598, 0.882338, 0.571526, 0.329978, 0.210111], w: [[0.0; 5]; 2], b: [0.0; 2], free: [0.0; 2] },
        Shape { rate: 128, g: [4.2805e-4, 2.9883e-3, 0.0], a: [1.167792, 0.881907, 0.569920, 0.328447, 0.206106], w: [[0.0; 5]; 2], b: [0.0; 2], free: [0.0; 2] },
        Shape { rate: 64, g: [1.7121e-3, 1.1952e-2, 0.0], a: [1.168565, 0.880190, 0.563485, 0.322320, 0.190215], w: [[0.0; 5]; 2], b: [0.0; 2], free: [0.0; 2] },
    ];
    pub(super) const SDM7: [Shape<7>; 4] = [
        Shape { rate: 512, g: [1.9437e-5, 9.4667e-5, 2.9441e-4], a: [1.388919, 1.223895, 1.003589, 0.595969, 0.380464, 0.162117, 0.072051], w: [[0.0; 7]; 2], b: [0.0; 2], free: [0.0; 2] },
        Shape { rate: 256, g: [7.7748e-5, 3.7867e-4, 1.1776e-3], a: [1.389009, 1.223628, 1.002543, 0.594685, 0.378470, 0.161060, 0.070423], w: [[0.0; 7]; 2], b: [0.0; 2], free: [0.0; 2] },
        Shape { rate: 128, g: [3.1099e-4, 1.5146e-3, 4.7103e-3], a: [1.389371, 1.222558, 0.998359, 0.589548, 0.370519, 0.156853, 0.064007], w: [[0.0; 7]; 2], b: [0.0; 2], free: [0.0; 2] },
        Shape { rate: 64, g: [1.2439e-3, 6.0581e-3, 1.8839e-2], a: [1.390815, 1.218295, 0.981571, 0.568986, 0.339084, 0.140386, 0.039812], w: [[0.0; 7]; 2], b: [0.0; 2], free: [0.0; 2] },
    ];
    pub(super) const EC5: [Shape<5>; 4] = [
        Shape { rate: 512, g: [2.314086e-5, 1.727497e-4, 0.0], a: [1.476273, 1.143898, 1.443468, 0.556438, 1.535153], w: [[7.416916, 6.183784, 4.844527, 2.731201, 3.643603], [0.810953, 3.090492, 4.446254, 2.600235, 5.427743]], b: [3.708462, 0.405477], free: [5.654061, 2.932277] },
        Shape { rate: 256, g: [9.256321e-5, 6.909942e-4, 0.0], a: [1.476773, 1.144680, 1.445096, 0.557084, 1.537086], w: [[7.419636, 6.185463, 4.848151, 2.732770, 3.647596], [0.815438, 3.094864, 4.453937, 2.604400, 5.438641]], b: [3.709822, 0.407719], free: [5.642650, 2.907582] },
        Shape { rate: 128, g: [3.702494e-4, 2.763905e-3, 0.0], a: [1.478769, 1.147808, 1.451621, 0.559678, 1.544847], w: [[7.429962, 6.203530, 4.867415, 2.744176, 3.658530], [0.813694, 3.099411, 4.469049, 2.612764, 5.456997]], b: [3.714985, 0.406847], free: [5.651616, 2.925978] },
        Shape { rate: 64, g: [1.480943e-3, 1.105448e-2, 0.0], a: [1.482903, 1.153478, 1.460985, 0.562286, 1.541802], w: [[7.442440, 6.220012, 4.881799, 2.740500, 3.623454], [0.812483, 3.104261, 4.487334, 2.608794, 5.424849]], b: [3.721224, 0.406242], free: [5.667273, 2.921530] },
    ];
    pub(super) const EC7: [Shape<7>; 4] = [
        Shape { rate: 512, g: [1.560771e-5, 8.514199e-5, 2.754698e-4], a: [1.698021, 1.932226, 2.359742, 1.691829, 1.757485, 0.840828, 1.186154], w: [[27.997084, 29.042265, 28.717284, 19.899499, 16.677424, 8.546941, 8.529664], [3.113464, 15.404388, 24.475066, 20.367397, 20.731335, 10.987636, 13.490645]], b: [11.198845, 1.245387], free: [16.899422, 8.606800] },
        Shape { rate: 256, g: [6.243076e-5, 3.405665e-4, 1.101871e-3], a: [1.698883, 1.934295, 2.363504, 1.695009, 1.759966, 0.842087, 1.186087], w: [[28.009425, 29.060477, 28.743826, 19.919760, 16.683047, 8.551440, 8.512988], [3.128292, 15.431931, 24.519898, 20.403686, 20.757107, 11.000362, 13.483878]], b: [11.203781, 1.251318], free: [16.876719, 8.552989] },
        Shape { rate: 128, g: [2.497219e-4, 1.362243e-3, 4.407364e-3], a: [1.702280, 1.942450, 2.378325, 1.707522, 1.769565, 0.846933, 1.185429], w: [[28.062443, 29.176427, 28.902640, 20.039315, 16.734890, 8.584503, 8.457378], [3.117251, 15.458106, 24.625097, 20.504228, 20.823158, 11.033183, 13.431801]], b: [11.224989, 1.246902], free: [16.900840, 8.599895] },
        Shape { rate: 64, g: [9.988688e-4, 5.448600e-3, 1.762752e-2], a: [1.715089, 1.973319, 2.434438, 1.754647, 1.803254, 0.863544, 1.177134], w: [[28.259857, 29.585041, 29.467682, 20.459195, 16.881940, 8.680890, 8.191503], [3.116775, 15.606362, 25.067865, 20.901875, 21.068405, 11.144425, 13.198658]], b: [11.303954, 1.246711], free: [17.000320, 8.621740] },
    ];}

fn shape<const N: usize>(of: &[Shape<N>; 4], rate: u32) -> Shape<N> {
    *of.iter().find(|s| s.rate <= rate).unwrap_or(&of[3])
}

/// `a + b * c`, in one step where the processor has it.
#[inline(always)]
fn fma(a: f64, b: f64, c: f64) -> f64 {
    if cfg!(target_arch = "aarch64") { b.mul_add(c, a) } else { a + b * c }
}

/// Leaves up to 0.72 (-2.85 dBFS) alone and bends what is above, so that it stays below 0.78,
/// where the modulators are still stable. With the usual headroom of -3 dB nothing gets there.
#[inline(always)]
fn soft_knee(x: f64) -> f64 {
    let over = x.abs() - 0.72;
    if over <= 0.0 { x } else { (0.72 + 0.06 * over / (0.06 + over)).copysign(x) }
}

/// Noise, high-passed so that little of it is audible: a number of 8 bits, less the one before. Their
/// difference has the triangular distribution that dither needs.
#[derive(Clone)]
struct Dither {
    random: Random,
    /// Kept as a variable: a product with a constant would become two slower steps.
    level: i16,
}

impl Dither {
    /// Whole numbers stand for multiples of this in the modulators that calculate with them.
    const UNIT: f64 = 1.0 / 1_048_576.0;
    const LEVEL: i16 = (0.0125 * 0.707 / 104.5 / Self::UNIT) as i16;

    fn new(seed: u64) -> Self {
        let mut x = seed;
        let mut next = || {
            x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let z = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        Self { random: Random::new(std::array::from_fn(|_| [next(), next()])), level: std::hint::black_box(Self::LEVEL) }
    }

    #[inline(always)]
    fn add_to(&mut self, levels: [I4; 4]) -> [I4; 4] {
        self.random.add_to(levels, self.level)
    }
}

/// Fills the bits between two samples with a cubic curve, three additions per bit.
struct Curve {
    /// The last three samples.
    x: [f64; 3],
    scale: f64,
}

impl Curve {
    /// The curve between the two samples in the middle. Moves on by one sample.
    #[inline(always)]
    fn next(&mut self, sample: f64, step: f64) -> [f64; 4] {
        self.between(soft_knee(sample) * self.scale, step)
    }

    #[inline(always)]
    fn between(&mut self, p3: f64, step: f64) -> [f64; 4] {
        let [p0, p1, p2] = self.x;
        self.x = [p1, p2, p3];
        let (m1, m2) = (0.5 * (p2 - p0), 0.5 * (p3 - p1));
        let a = (2.0 * (p1 - p2) + m1 + m2) * step * step * step;
        let b = (3.0 * (p2 - p1) - 2.0 * m1 - m2) * step * step;
        let c = m1 * step;
        [p1, a + b + c, 6.0 * a + 2.0 * b, 6.0 * a]
    }
}

/// One step as `A` (by `c`, `g` and the leak) and `k`.
struct Loop<const N: usize> {
    c: [f64; N],
    /// What is taken of the next state.
    g: [f64; N],
    k: [f64; N],
    leak: f64,
}

impl<const N: usize> Loop<N> {
    fn new(c: [f64; N], s: &Shape<N>, leak: f64) -> Self {
        let mut g = [0.0; N];
        for (i, v) in s.g.iter().enumerate() {
            if 2 * i + 2 < N {
                g[2 * i + 1] = *v;
            }
        }
        let mut k = c;
        for i in 1..N {
            k[i] *= k[i - 1];
        }
        Self { c, g, k, leak }
    }

    /// `A s`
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

    /// `row A`
    fn before(&self, row: &[f64; N]) -> [f64; N] {
        std::array::from_fn(|i| {
            let mut unit = [0.0; N];
            unit[i] = 1.0;
            dot(row, &self.step(&unit))
        })
    }
}

fn dot<const N: usize>(a: &[f64; N], b: &[f64; N]) -> f64 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

/// The modulators that decide at once, sixteen bits at a time.
///
/// Decided one by one, every bit has to pass through all integrators before the next one can be decided,
/// and the processor mostly waits. But the step is linear apart from the sign, so sixteen steps are one
/// matrix. With `w = A s - k y`, which already holds the last decision, a step is
///
/// ```text
/// level = a w + (1 + a k) u + dither     next w = A w + A k u - k y
/// ```
///
/// What the states and the input add to sixteen levels is calculated for all of them together. What the
/// bits add is looked up, for four of them at a time. Only the few sums between those groups are done in
/// turn, with whole numbers, which takes a third of the time. What the next states will add to their
/// sixteen levels is a matrix as well, so it is prepared before the bits are known. What the bits add to
/// those is looked up in whole numbers too, so nothing in the chain from bit to bit waits for a product.
///
/// The states need double precision. For the levels single precision is enough, because their errors go
/// through the noise shaping like those of the one-bit decision, which are ten million times larger.
///
/// `H` pairs hold the states: nothing and the first one, then each resonator. A state acts on its own
/// pair and those after it.
struct Direct<const N: usize, const H: usize> {
    clamp: f64,
    w: [D2; H],
    /// What the states add to the next sixteen levels, without the bits before, and what those bits add.
    ahead: Levels,
    known: [I4; 4],
    /// What each state adds to the next states.
    by_state: [[[D2; H]; 2]; H],
    /// What each state adds to the levels.
    to_levels: [[Levels; 2]; H],
    /// What a straight line through the bits of one sample adds, by its first value and its slope.
    by_line: [[Column<H>; 2]; BITS / 2],
    /// The line for the bits between the samples in the middle of four, from all of them.
    fit: [D2; 4],
    /// What four bits add, one if negative and the oldest highest.
    by_bits: [[Pattern<H>; 16]; 4],
    /// What the first, second and third four bits add to the levels after them, two in one number.
    between: [[[u64; 8]; 16]; 3],
    /// What a positive bit takes from the level one, two and three bits later.
    taken: [i32; 3],
    /// The samples as the modulator gets them, after the last three before.
    held: Vec<f64>,
}

const BITS: usize = 16;

type Levels = [F4; 4];

#[derive(Clone, Copy)]
struct Column<const H: usize> {
    levels: Levels,
    next: [D2; H],
}

/// Of a size that finds a pattern without a product.
#[derive(Clone, Copy)]
#[repr(align(64))]
struct Pattern<const H: usize> {
    next: [D2; H],
    ahead: [I4; 4],
}

fn levels(v: &[f64; BITS]) -> Levels {
    std::array::from_fn(|i| simd::load(std::array::from_fn(|j| v[4 * i + j] as f32)))
}

fn whole(v: f64) -> i32 {
    (v / Dither::UNIT).round() as i32
}

/// Two whole numbers in one. Added up like this, the first one sometimes carries a unit to the second,
/// which is as little as rounding.
#[inline(always)]
fn both(a: i32, b: i32) -> u64 {
    a as u32 as u64 | (b as u32 as u64) << 32
}

/// The curve after one bit.
#[inline(always)]
fn along(r: [f64; 4]) -> [f64; 4] {
    [r[0] + r[1], r[1] + r[2], r[2] + r[3], r[3]]
}

/// The straight line that is nearest to the curve between two samples, for `width` bits: its first value and
/// its slope, by least squares. Its average and its first moment are the same, and what differs is far above
/// the audible range. `x` are the samples around it.
fn line(x: [f64; 4], width: usize) -> [f64; 2] {
    let mut r = Curve { x: [x[0], x[1], x[2]], scale: 1.0 }.between(x[3], 1.0 / width as f64);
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

impl<const N: usize, const H: usize> Direct<N, H> {
    fn new(shape: Shape<N>, c: [f64; N], clamp: f64, width: usize) -> Self {
        let of = Loop::new(c, &shape, LEAK);
        let gain = 1.0 + dot(&shape.a, &of.k);
        // What becomes of states and inputs while the bits are left out, and of one positive bit
        let respond = |mut w: [f64; N], input: &dyn Fn(usize) -> f64, bit: Option<usize>| {
            let levels: [f64; BITS] = std::array::from_fn(|i| {
                let u = input(i);
                let level = dot(&shape.a, &w) + gain * u;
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
            let (l, w) = respond(none, &|n| if !(from..from + width).contains(&n) { 0.0 } else if slope { (n - from) as f64 } else { 1.0 }, None);
            Column { levels: levels(&l), next: pairs(&w) }
        };
        let one: [_; BITS] = std::array::from_fn(|i| respond(none, &|_| 0.0, Some(i)));
        // The sum over the four bits of a group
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
            w: [D2::new([0.0; 2]); H],
            ahead: [simd::splat(0.0); 4],
            known: [simd::splat(0.0).fixed(); 4],
            by_state: std::array::from_fn(|h| [0, 1].map(|j| pairs(&of_state(h, j).1))),
            to_levels: std::array::from_fn(|h| [0, 1].map(|j| levels(&of_state(h, j).0))),
            by_line: std::array::from_fn(|l| [of_line(l, false), of_line(l, true)]),
            fit: units.map(D2::new),
            by_bits: std::array::from_fn(|g| {
                std::array::from_fn(|p| {
                    let w = four(g, p).1;
                    let ahead = respond(w, &|_| 0.0, None).0.map(whole);
                    Pattern { next: pairs(&w), ahead: std::array::from_fn(|i| simd::load_i(std::array::from_fn(|j| ahead[4 * i + j]))) }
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

    /// Sixteen bits, one if negative and the oldest highest, from the lines of `L` samples and the three
    /// samples before.
    #[inline(always)]
    fn sixteen<const L: usize>(&self, w: &mut [D2; H], ahead: &mut Levels, known: &mut [I4; 4], x: &[f64], noise: &mut Dither) -> u32 {
        let x = &x[..L + 3];
        let mut now = *ahead;
        // What the states add to the next ones. The first pair holds one state, the others two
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

    /// Decides four bits in turn.
    #[inline(always)]
    fn four(&self, [a, b]: [u64; 2]) -> usize {
        let (l0, l1, l2, l3) = (a as i32, (a >> 32) as i32, b as i32, (b >> 32) as i32);
        let t = &self.taken;
        // All ones if negative, which turns the sign of what is taken
        let s0 = l0 >> 31;
        let s1 = l1.wrapping_sub(t[0] ^ s0) >> 31;
        let s2 = l2.wrapping_sub(t[1] ^ s0).wrapping_sub(t[0] ^ s1) >> 31;
        let s3 = l3.wrapping_sub(t[2] ^ s0).wrapping_sub(t[1] ^ s1).wrapping_sub(t[0] ^ s2) >> 31;
        (s0 & 8 | s1 & 4 | s2 & 2 | s3 & 1) as usize
    }

    fn run(&mut self, x: &[f64], width: usize, scale: f64, dither: &mut Dither, out: &mut Vec<u32>) {
        self.held.extend(x.iter().map(|x| soft_knee(*x) * scale));
        match BITS / width {
            1 => self.words::<1>(dither, out),
            2 => self.words::<2>(dither, out),
            4 => self.words::<4>(dither, out),
            _ => self.words::<8>(dither, out),
        }
        self.held.drain(..x.len());
    }

    /// `L` samples for sixteen bits.
    fn words<const L: usize>(&mut self, dither: &mut Dither, out: &mut Vec<u32>) {
        let (mut w, mut ahead, mut known, mut noise) = (self.w, self.ahead, self.known, dither.clone());
        // Both halves of a word by the same code, which leaves the compiler enough registers
        let mut word = 0u32;
        for (i, x) in self.held.windows(L + 3).step_by(L).enumerate() {
            word = word << 16 | self.sixteen::<L>(&mut w, &mut ahead, &mut known, x, &mut noise);
            if i % 2 == 0 {
                continue;
            }
            out.push(!word);
            let (first, last) = (w[0].array()[1], w[H - 1].array()[1]);
            if !(first.abs() <= self.clamp && last.abs() <= self.clamp) {
                w = w.map(|w| D2::new(w.array().map(|v| if v.is_finite() { v.clamp(-self.clamp, self.clamp) } else { 0.0 })));
                ahead = self.look_ahead(&w);
                known = [simd::splat(0.0).fixed(); 4];
            }
        }
        (self.w, self.ahead, self.known, *dither) = (w, ahead, known, noise);
    }
}

/// The modulators that follow several paths and decide later, which one was best.
///
/// Eight bits are decided at a time, 25 to 32 bits later. The integrators do not leak: single precision
/// would hardly notice it, and the paths are watched anyway.
struct Paths<const N: usize> {
    shape: Shape<N>,
    of: Loop<N>,
    s: [[f32; PATHS]; N],
    y: [f32; PATHS],
    cost: [f32; PATHS],
    bits: [u32; PATHS],
}

/// Numbers for products with single states. In lanes of registers, because the compiler would fetch each of
/// them again for every bit otherwise.
#[derive(Clone, Copy)]
struct Factors([F4; 2]);

impl Factors {
    fn new<const N: usize>(v: &[f64; N]) -> Self {
        Self([0, 4].map(|from| simd::load(std::array::from_fn(|i| v.get(from + i).map_or(0.0, |v| *v as f32)))))
    }

    /// `sum + x * factor[i]`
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

impl<const N: usize> Paths<N> {
    fn new(shape: Shape<N>, c: [f64; N]) -> Self {
        Self { of: Loop::new(c, &shape, 1.0), shape, s: [[0.0; PATHS]; N], y: [1.0; PATHS], cost: ONE_PATH, bits: [0xAAAA_AAAA; PATHS] }
    }

    fn run(&mut self, x: &[f64], width: usize, curve: &mut Curve, dither: &mut Dither, out: &mut Vec<u32>) {
        let of = &self.of;
        let (c, less, k) = (Factors::new(&of.c), Factors::new(&of.g.map(|g| -g)), Factors::new(&of.k));
        let rows = [self.shape.a, self.shape.w[0], self.shape.w[1]].map(|r| Factors::new(&of.before(&r)));
        // The level, and the two directions that rate a path
        let gains = Factors::new(&[dot(&self.shape.a, &of.k), dot(&self.shape.w[0], &of.k), dot(&self.shape.w[1], &of.k)]);
        let b = self.shape.b.map(|v| v as f32);
        let free = self.shape.free.map(|v| simd::splat(v as f32));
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
        let mut noise = dither.clone();
        let step = 1.0 / width as f64;
        let mut inputs = [0.0f32; 32];
        for word in x.chunks_exact(32 / width) {
            for (inputs, sample) in inputs.chunks_exact_mut(width).zip(word) {
                let mut r = curve.next(*sample, step);
                for u in inputs {
                    *u = r[0] as f32;
                    r = along(r);
                }
            }
            let noises = [0, 1].map(|_| noise.add_to([simd::splat(0.0).fixed(); 4]).map(|n| n.float().array()));
            let noises = noises.as_flattened().as_flattened();
            let mut decided = 0u32;
            for (inputs, noises) in inputs.chunks_exact(8).zip(noises.chunks_exact(8)) {
                for (u, n) in inputs.iter().zip(noises) {
                    let (u, n) = (*u, *n);
                    // Two chains of sums run side by side: what the next bit costs, which ends with the choice
                    // of the four best, and the states after it with what the bit after that needs of them,
                    // which do not depend on the choice. This processor looks only a few products ahead, so
                    // the lines below take turns between both, and `now` keeps the compiler from sorting them.
                    let v = simd::splat(u).sub(y).now();
                    let mut z = s;
                    z[1] = c.plus(s[1], s[0], 1).now();
                    let level = gains.plus(t[0], v, 0).now();
                    let q = [gains.plus(t[1], v, 1).now(), gains.plus(t[2], v, 2).now()];

                    // What +1 and -1 would cost every path, and where it would go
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
                    let mut sums = rows.map(|r| new[0].times_lane::<0>(r.0[0]).now());
                    let mut add = |new: &[F4; N], i: usize| {
                        if i < N {
                            for (t, r) in sums.iter_mut().zip(&rows) {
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
                    t = sums.map(|t| t.pick(pick).now());
                    s = new.map(|s| s.pick(pick).now());
                    cost = up.pick2(down, pick);
                    y = new_y;
                    bits = bits.pick(pick).push(y);
                }
                // The oldest eight bits of the best path count, and paths with others are lost
                let (costs, all) = (cost.array(), bits.array());
                let best = (1..PATHS).fold(0, |b, i| if costs[i] < costs[b] { i } else { b });
                let oldest = all[best] >> 24;
                decided = decided << 8 | oldest;
                if all.iter().any(|b| b >> 24 != oldest) {
                    cost = cost.add(simd::load(all.map(|b| if b >> 24 == oldest { 0.0 } else { LOST })));
                }
            }
            out.push(!decided);
            // Only the differences count
            cost = cost.sub(simd::splat(cost.min()));
            let costs = cost.array();
            let far = s.iter().map(|s| s.largest()).fold(0.0, |m, v| if v <= m { m } else { v });
            if !(far <= DIVERGED) {
                // A path that got lost may have any state; one that is alive must not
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
        (self.y, self.bits, *dither) = (y.array(), bits.array(), noise);
    }
}

enum Any {
    Direct5(Direct<5, 3>),
    Direct7(Direct<7, 4>),
    Paths5(Paths<5>),
    Paths7(Paths<7>),
}

/// Makes DSD of one channel.
pub struct Modulator {
    any: Any,
    curve: Curve,
    dither: Dither,
}

impl Modulator {
    /// `rate` is the multiple of 44.1 or 48 kHz. Both channels need different seeds.
    pub fn new(kind: Kind, rate: u32, seed: u64) -> Self {
        // Bits for one sample
        let width = rate as usize / 32;
        let (any, scale) = match kind {
            Kind::Sdm5 => (Any::Direct5(Direct::new(shape(&shapes::SDM5, rate), C5, 6.0, width)), SCALE[0]),
            Kind::Sdm7 => (Any::Direct7(Direct::new(shape(&shapes::SDM7, rate), C7, 8.0, width)), SCALE[1]),
            Kind::Ec5 => (Any::Paths5(Paths::new(shape(&shapes::EC5, rate), C5)), SCALE[0]),
            Kind::Ec7 => (Any::Paths7(Paths::new(shape(&shapes::EC7, rate), C7)), SCALE[1]),
        };
        Self { any, curve: Curve { x: [0.0; 3], scale }, dither: Dither::new(seed) }
    }

    /// Adds 32 bits, oldest first, for every `32 / width` samples. `x.len()` must be a multiple of that.
    pub fn run(&mut self, x: &[f64], width: usize, out: &mut Vec<u32>) {
        debug_assert!(32 % width == 0 && x.len() % (32 / width) == 0);
        let (curve, dither) = (&mut self.curve, &mut self.dither);
        match &mut self.any {
            Any::Direct5(m) => m.run(x, width, curve.scale, dither, out),
            Any::Direct7(m) => m.run(x, width, curve.scale, dither, out),
            Any::Paths5(m) => m.run(x, width, curve, dither, out),
            Any::Paths7(m) => m.run(x, width, curve, dither, out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One bit after the other, as the formulas say.
    struct Stepwise<const N: usize> {
        shape: Shape<N>,
        of: Loop<N>,
        clamp: f64,
        s: [f64; N],
        y: f64,
    }

    impl<const N: usize> Stepwise<N> {
        fn new(shape: Shape<N>, c: [f64; N], clamp: f64) -> Self {
            Self { of: Loop::new(c, &shape, LEAK), shape, clamp, s: [0.0; N], y: 0.0 }
        }

        fn run(&mut self, x: &[f64], width: usize, curve: &mut Curve, dither: &mut Dither, out: &mut Vec<u32>) {
            let (k, gain, row) = (&self.of.k, dot(&self.shape.a, &self.of.k), self.of.before(&self.shape.a));
            let (mut s, mut y, mut noise) = (self.s, self.y, dither.clone());
            let step = 1.0 / width as f64;
            let mut ready = Vec::new();
            let mut next_noise = || {
                if ready.is_empty() {
                    let some = noise.add_to([simd::splat(0.0).fixed(); 4]).map(|v| v.array());
                    ready = some.as_flattened().iter().rev().map(|v| *v as f64 * Dither::UNIT).collect();
                }
                ready.pop().unwrap()
            };
            for word in x.chunks_exact(32 / width) {
                let mut bits = 0u32;
                for sample in word {
                    let mut r = curve.next(*sample, step);
                    for _ in 0..width {
                        let u = r[0];
                        r = [r[0] + r[1], r[1] + r[2], r[2] + r[3], r[3]];
                        let v = u - y;
                        let mut sum = row[0] * s[0];
                        for i in 1..N {
                            sum = fma(sum, row[i], s[i]);
                        }
                        let level = fma(sum + (u + next_noise()), gain, v);
                        y = 1f64.copysign(level);
                        bits = bits << 1 | (level.to_bits() >> 63) as u32;
                        let z = self.of.step(&s);
                        for i in 0..N {
                            s[i] = fma(z[i], k[i], v);
                        }
                    }
                }
                out.push(!bits);
                if !(s[0].abs() <= self.clamp && s[N - 1].abs() <= self.clamp) {
                    s = s.map(|v| if v.is_finite() { v.clamp(-self.clamp, self.clamp) } else { 0.0 });
                }
            }
            (self.s, self.y, *dither) = (s, y, noise);
        }
    }

    #[test]
    fn many_at_a_time_decide_like_one_at_a_time() {
        fn check<const N: usize, const H: usize>(shapes: &[Shape<N>; 4], c: [f64; N]) {
            for s in shapes {
                let width = s.rate as usize / 32;
                // Straight, because the bits of the higher rates follow straight lines
                let ramp = |i: i32| i as f64 / 6400.0 - 0.5;
                let x: Vec<f64> = (0..6400).map(ramp).collect();
                let (mut a, mut b) = (Vec::new(), Vec::new());
                let curve = || Curve { x: [-3, -2, -1].map(|i| 0.5 * ramp(i)), scale: 0.5 };
                let mut many = Direct::<N, H>::new(*s, c, 8.0, width);
                many.held = curve().x.to_vec();
                many.run(&x, width, 0.5, &mut Dither::new(1), &mut a);
                Stepwise::new(*s, c, 8.0).run(&x, width, &mut curve(), &mut Dither::new(1), &mut b);
                // Rounding grows until one decision differs at some time, and from then on nothing is alike
                let same = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
                println!("order {N}, {}: {} of {} bits alike", s.rate, same * 32, a.len() * 32);
                assert!(same * 32 >= 1024, "order {N}, {}: {same}", s.rate);
            }
        }
        check::<5, 3>(&shapes::SDM5, C5);
        check::<7, 4>(&shapes::SDM7, C7);
    }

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
            let worst = tail.chunks_exact(32).map(|w| (w.iter().map(|w| w.count_ones()).sum::<u32>() as f64 / 512.0 - 1.0).abs()).fold(0.0, f64::max);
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
            eprintln!("\n=== rooNAA Modulators @ 1 kHz {label} ===");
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
                    eprintln!("  {kind:<6?} | 0-20k SNR: {snr20:>7.2} dB | THD: {thd:>8.2} dB | 0-50k SNR: {snr50:>7.2} dB | 20-50k: {n20_50:>8.2} dB");
                    assert!(snr20 > 115.0, "{kind:?} DSD{mult} {label}: SNR {snr20:.2} dB");
                    assert!(thd < -120.0, "{kind:?} DSD{mult} {label}: THD {thd:.2} dB");
                }
            }
        }
    }
}
