//! Four numbers, or two of double precision, at a time: just what the modulators and filters need. NEON on the Raspberry Pi, plain arrays
//! elsewhere, so that the tests on a computer run the same code.

#[cfg(target_arch = "aarch64")]
mod imp {
    use core::arch::aarch64::*;

    #[derive(Clone, Copy)]
    pub struct F4(float32x4_t);
    #[derive(Clone, Copy)]
    pub struct U4(uint32x4_t);
    /// Which of eight numbers go to the four places.
    #[derive(Clone, Copy)]
    pub struct Pick(uint8x16_t);

    // SAFETY for this module: NEON belongs to every 64-bit ARM processor
    #[inline(always)]
    pub fn splat(v: f32) -> F4 {
        unsafe { F4(vdupq_n_f32(v)) }
    }
    #[inline(always)]
    pub fn load(v: [f32; 4]) -> F4 {
        unsafe { F4(vld1q_f32(v.as_ptr())) }
    }
    #[inline(always)]
    pub fn load_u(v: [u32; 4]) -> U4 {
        unsafe { U4(vld1q_u32(v.as_ptr())) }
    }

    impl F4 {
        #[inline(always)]
        pub fn add(self, o: F4) -> F4 {
            unsafe { F4(vaddq_f32(self.0, o.0)) }
        }
        #[inline(always)]
        pub fn sub(self, o: F4) -> F4 {
            unsafe { F4(vsubq_f32(self.0, o.0)) }
        }
        #[inline(always)]
        pub fn scale(self, by: f32) -> F4 {
            unsafe { F4(vmulq_n_f32(self.0, by)) }
        }
        /// `self + x * by`
        #[inline(always)]
        pub fn plus(self, x: F4, by: f32) -> F4 {
            unsafe { F4(vfmaq_n_f32(self.0, x.0, by)) }
        }
        /// `self + x * x`
        #[inline(always)]
        pub fn plus_square(self, x: F4) -> F4 {
            unsafe { F4(vfmaq_f32(self.0, x.0, x.0)) }
        }
        /// `max(|self - o| - free, 0)`
        #[inline(always)]
        pub fn beyond(self, o: F4, free: F4) -> F4 {
            unsafe { F4(vmaxq_f32(vsubq_f32(vabdq_f32(self.0, o.0), free.0), vdupq_n_f32(0.0))) }
        }
        #[inline(always)]
        pub fn min(self) -> f32 {
            unsafe { vminvq_f32(self.0) }
        }
        #[inline(always)]
        pub fn largest(self) -> f32 {
            unsafe { vmaxvq_f32(vabsq_f32(self.0)) }
        }
        #[inline(always)]
        pub fn array(self) -> [f32; 4] {
            let mut a = [0.0; 4];
            unsafe { vst1q_f32(a.as_mut_ptr(), self.0) };
            a
        }
        /// The four numbers of `self` stand for their places in both halves of the eight.
        #[inline(always)]
        pub fn pick(self, p: Pick) -> F4 {
            unsafe { F4(vreinterpretq_f32_u8(vqtbl1q_u8(vreinterpretq_u8_f32(self.0), vandq_u8(p.0, vdupq_n_u8(15))))) }
        }
        #[inline(always)]
        pub fn pick2(self, other: F4, p: Pick) -> F4 {
            unsafe { F4(vreinterpretq_f32_u8(vqtbl2q_u8(uint8x16x2_t(vreinterpretq_u8_f32(self.0), vreinterpretq_u8_f32(other.0)), p.0))) }
        }
    }

    impl U4 {
        #[inline(always)]
        pub fn pick(self, p: Pick) -> U4 {
            unsafe { U4(vreinterpretq_u32_u8(vqtbl1q_u8(vreinterpretq_u8_u32(self.0), vandq_u8(p.0, vdupq_n_u8(15))))) }
        }
        #[inline(always)]
        pub fn array(self) -> [u32; 4] {
            let mut a = [0; 4];
            unsafe { vst1q_u32(a.as_mut_ptr(), self.0) };
            a
        }
        /// One bit further, with a new lowest bit where `y` is positive.
        #[inline(always)]
        pub fn push(self, y: F4) -> U4 {
            unsafe {
                let positive = vshrq_n_u32::<31>(vmvnq_u32(vreinterpretq_u32_f32(y.0)));
                U4(vsliq_n_u32::<1>(positive, self.0))
            }
        }
    }

    /// Two numbers of double precision.
    #[derive(Clone, Copy)]
    pub struct D2(float64x2_t);

    impl D2 {
        #[inline(always)]
        pub fn new(v: [f64; 2]) -> D2 {
            unsafe { D2(vld1q_f64(v.as_ptr())) }
        }
        #[inline(always)]
        pub fn add(self, o: D2) -> D2 {
            unsafe { D2(vaddq_f64(self.0, o.0)) }
        }
        /// `self + x * by[I]`
        #[inline(always)]
        pub fn plus<const I: i32>(self, x: D2, by: D2) -> D2 {
            unsafe { D2(vfmaq_laneq_f64::<I>(self.0, x.0, by.0)) }
        }
        #[inline(always)]
        pub fn array(self) -> [f64; 2] {
            unsafe { [vgetq_lane_f64::<0>(self.0), vgetq_lane_f64::<1>(self.0)] }
        }
    }

    /// Four whole numbers.
    #[derive(Clone, Copy)]
    pub struct I4(int32x4_t);

    impl I4 {
        #[inline(always)]
        pub fn array(self) -> [i32; 4] {
            // Two halves in two registers are faster than four numbers
            let (a, b) = unsafe { (vgetq_lane_s64::<0>(vreinterpretq_s64_s32(self.0)), vgetq_lane_s64::<1>(vreinterpretq_s64_s32(self.0))) };
            [a as i32, (a >> 32) as i32, b as i32, (b >> 32) as i32]
        }
        /// The number that this is a multiple of 2^-22 of.
        #[inline(always)]
        pub fn float(self) -> F4 {
            unsafe { F4(vcvtq_n_f32_s32::<22>(self.0)) }
        }
    }

    impl F4 {
        /// `self + x * by[I]`
        #[inline(always)]
        pub fn plus_lane<const I: i32>(self, x: F4, by: F4) -> F4 {
            unsafe { F4(vfmaq_laneq_f32::<I>(self.0, x.0, by.0)) }
        }
        #[inline(always)]
        pub fn join(a: D2, b: D2) -> F4 {
            unsafe { F4(vcvt_high_f32_f64(vcvt_f32_f64(a.0), b.0)) }
        }
        /// As a whole number of 2^-22.
        #[inline(always)]
        pub fn fixed(self) -> I4 {
            unsafe { I4(vcvtq_n_s32_f32::<22>(self.0)) }
        }
    }

    /// Two generators of random numbers side by side (xoshiro256++).
    #[derive(Clone)]
    pub struct Random {
        s: [uint64x2_t; 4],
        last: int16x8_t,
    }

    impl Random {
        pub fn new(seeds: [[u64; 2]; 4]) -> Self {
            unsafe { Self { s: seeds.map(|s| vld1q_u64(s.as_ptr())), last: vdupq_n_s16(0) } }
        }

        /// Adds to each of the eight numbers `scale` times a random one: the sum of two from -128 to
        /// 127, less the sum before.
        #[inline(always)]
        pub fn add_to(&mut self, [a, b]: [I4; 2], scale: i16) -> [I4; 2] {
            unsafe {
                let s = &mut self.s;
                let sum = vaddq_u64(s[0], s[3]);
                let x = vaddq_u64(vsriq_n_u64::<41>(vshlq_n_u64::<23>(sum), sum), s[0]);
                let t = vshlq_n_u64::<17>(s[1]);
                s[2] = veorq_u64(s[2], s[0]);
                s[3] = veorq_u64(s[3], s[1]);
                s[1] = veorq_u64(s[1], s[2]);
                s[0] = veorq_u64(s[0], s[3]);
                s[2] = veorq_u64(s[2], t);
                s[3] = vsriq_n_u64::<19>(vshlq_n_u64::<45>(s[3]), s[3]);
                let v = vpaddlq_s8(vreinterpretq_s8_u64(x));
                let high = vsubq_s16(v, vextq_s16::<7>(self.last, v));
                self.last = v;
                [I4(vmlal_n_s16(a.0, vget_low_s16(high), scale)), I4(vmlal_high_n_s16(b.0, high, scale))]
            }
        }
    }

    /// The four smallest of eight ranks (none negative): where they were, +1 for the first half and
    /// -1 for the second.
    #[inline(always)]
    pub fn best_four(p: F4, n: F4) -> (Pick, F4) {
        unsafe {
            // The lowest three bits say which one it is. As integers, positive numbers keep their order
            let tag = |v: F4, t: [u32; 4]| vorrq_u32(vbicq_u32(vreinterpretq_u32_f32(v.0), vdupq_n_u32(7)), vld1q_u32(t.as_ptr()));
            let (a, b) = (tag(p, [0, 1, 2, 3]), tag(n, [4, 5, 6, 7]));
            // Sorts both halves at the same time
            let two = |x, y| (vreinterpretq_u64_u32(x), vreinterpretq_u64_u32(y));
            let (x, y) = two(a, b);
            let (u, v) = (vreinterpretq_u32_u64(vzip1q_u64(x, y)), vreinterpretq_u32_u64(vzip2q_u64(x, y)));
            let (lo, hi) = (vminq_u32(u, v), vmaxq_u32(u, v));
            let (u, v) = (vuzp1q_u32(lo, hi), vuzp2q_u32(lo, hi));
            // Now [first of a, first of b, last of a, last of b] of the pairs
            let (lo, hi) = (vminq_u32(u, v), vmaxq_u32(u, v));
            // lo: smallest of a, of b, and the lower of the upper pairs. hi: upper of the lower pairs, largest
            let (x, y) = two(lo, hi);
            let (m1, m2) = (vreinterpretq_u32_u64(vzip2q_u64(x, x)), vreinterpretq_u32_u64(vzip1q_u64(y, y)));
            let (second, third) = (vminq_u32(m1, m2), vmaxq_u32(m1, m2));
            // smallest: [a, b, .., ..], second: [a, b, a, b], third likewise, largest: [.., .., a, b]
            // Lowest four of two sorted rows: the smaller of a(i) and b(3 - i)
            let a01 = vzip1q_u32(lo, second); // a0 a1 b0 b1
            let a23 = vzip1q_u32(third, vextq_u32::<2>(hi, hi)); // a2 a3 b2 b3
            let first = a01; // a0 a1 b0 b1
            let other = vrev64q_u32(vextq_u32::<2>(a23, a23)); // b3 b2 a3 a2
            let four = vminq_u32(first, other);
            let which = vandq_u32(four, vdupq_n_u32(7));
            let y = vbslq_f32(vdupq_n_u32(0x8000_0000), vreinterpretq_f32_u32(vshlq_n_u32::<29>(four)), vdupq_n_f32(1.0));
            let bytes = vmlaq_n_u32(vdupq_n_u32(0x0302_0100), which, 0x0404_0404);
            (Pick(vreinterpretq_u8_u32(bytes)), F4(y))
        }
    }
}

#[cfg(not(target_arch = "aarch64"))]
mod imp {
    #[derive(Clone, Copy)]
    pub struct F4([f32; 4]);
    #[derive(Clone, Copy)]
    pub struct U4([u32; 4]);
    #[derive(Clone, Copy)]
    pub struct Pick([usize; 4]);

    pub fn splat(v: f32) -> F4 {
        F4([v; 4])
    }
    pub fn load(v: [f32; 4]) -> F4 {
        F4(v)
    }
    pub fn load_u(v: [u32; 4]) -> U4 {
        U4(v)
    }

    #[inline(always)]
    fn map(f: impl Fn(usize) -> f32) -> F4 {
        F4(std::array::from_fn(f))
    }

    impl F4 {
        #[inline(always)]
        pub fn add(self, o: F4) -> F4 {
            map(|i| self.0[i] + o.0[i])
        }
        #[inline(always)]
        pub fn sub(self, o: F4) -> F4 {
            map(|i| self.0[i] - o.0[i])
        }
        #[inline(always)]
        pub fn scale(self, by: f32) -> F4 {
            map(|i| self.0[i] * by)
        }
        #[inline(always)]
        pub fn plus(self, x: F4, by: f32) -> F4 {
            map(|i| self.0[i] + x.0[i] * by)
        }
        #[inline(always)]
        pub fn plus_square(self, x: F4) -> F4 {
            map(|i| self.0[i] + x.0[i] * x.0[i])
        }
        #[inline(always)]
        pub fn beyond(self, o: F4, free: F4) -> F4 {
            map(|i| ((self.0[i] - o.0[i]).abs() - free.0[i]).max(0.0))
        }
        pub fn min(self) -> f32 {
            self.0.into_iter().fold(f32::INFINITY, f32::min)
        }
        pub fn largest(self) -> f32 {
            self.0.into_iter().fold(0.0, |m, v| if v.is_nan() { v } else { m.max(v.abs()) })
        }
        pub fn array(self) -> [f32; 4] {
            self.0
        }
        #[inline(always)]
        pub fn pick(self, p: Pick) -> F4 {
            map(|i| self.0[p.0[i] & 3])
        }
        #[inline(always)]
        pub fn pick2(self, other: F4, p: Pick) -> F4 {
            map(|i| if p.0[i] < 4 { self.0[p.0[i]] } else { other.0[p.0[i] - 4] })
        }
    }

    impl U4 {
        #[inline(always)]
        pub fn pick(self, p: Pick) -> U4 {
            U4(std::array::from_fn(|i| self.0[p.0[i] & 3]))
        }
        pub fn array(self) -> [u32; 4] {
            self.0
        }
        #[inline(always)]
        pub fn push(self, y: F4) -> U4 {
            U4(std::array::from_fn(|i| self.0[i] << 1 | (y.0[i] > 0.0) as u32))
        }
    }

    #[derive(Clone, Copy)]
    pub struct D2([f64; 2]);

    impl D2 {
        #[inline(always)]
        pub fn new(v: [f64; 2]) -> D2 {
            D2(v)
        }
        #[inline(always)]
        pub fn add(self, o: D2) -> D2 {
            D2([self.0[0] + o.0[0], self.0[1] + o.0[1]])
        }
        #[inline(always)]
        pub fn plus<const I: i32>(self, x: D2, by: D2) -> D2 {
            let by = by.0[I as usize];
            D2([self.0[0] + x.0[0] * by, self.0[1] + x.0[1] * by])
        }
        #[inline(always)]
        pub fn array(self) -> [f64; 2] {
            self.0
        }
    }

    #[derive(Clone, Copy)]
    pub struct I4([i32; 4]);

    impl I4 {
        #[inline(always)]
        pub fn array(self) -> [i32; 4] {
            self.0
        }
        pub fn float(self) -> F4 {
            F4(self.0.map(|v| v as f32 / 4_194_304.0))
        }
    }

    impl F4 {
        #[inline(always)]
        pub fn plus_lane<const I: i32>(self, x: F4, by: F4) -> F4 {
            self.plus(x, by.0[I as usize])
        }
        #[inline(always)]
        pub fn join(a: D2, b: D2) -> F4 {
            F4([a.0[0] as f32, a.0[1] as f32, b.0[0] as f32, b.0[1] as f32])
        }
        #[inline(always)]
        pub fn fixed(self) -> I4 {
            I4(self.0.map(|v| (v * 4_194_304.0) as i32))
        }
    }

    #[derive(Clone)]
    pub struct Random {
        s: [[u64; 4]; 2],
        last: i16,
    }

    impl Random {
        pub fn new(seeds: [[u64; 2]; 4]) -> Self {
            Self { s: [0, 1].map(|lane| seeds.map(|s| s[lane])), last: 0 }
        }

        pub fn add_to(&mut self, mut to: [I4; 2], scale: i16) -> [I4; 2] {
            for (s, to) in self.s.iter_mut().zip(&mut to) {
                let x = s[0].wrapping_add(s[3]).rotate_left(23).wrapping_add(s[0]).to_le_bytes();
                let t = s[1] << 17;
                s[2] ^= s[0];
                s[3] ^= s[1];
                s[1] ^= s[2];
                s[0] ^= s[3];
                s[2] ^= t;
                s[3] = s[3].rotate_left(45);
                for (to, x) in to.0.iter_mut().zip(x.chunks_exact(2)) {
                    let v = x[0] as i8 as i16 + x[1] as i8 as i16;
                    *to = to.wrapping_add((v - self.last) as i32 * scale as i32);
                    self.last = v;
                }
            }
            to
        }
    }

    #[inline(always)]
    pub fn best_four(p: F4, n: F4) -> (Pick, F4) {
        let key = |i: usize| (if i < 4 { p.0[i] } else { n.0[i - 4] }).to_bits() & !7 | i as u32;
        let mut a: [u32; 8] = std::array::from_fn(key);
        a.sort_unstable();
        let at: [usize; 4] = std::array::from_fn(|i| (a[i] & 7) as usize);
        (Pick(at), F4(at.map(|i| if i < 4 { 1.0 } else { -1.0 })))
    }
}

pub use imp::*;
