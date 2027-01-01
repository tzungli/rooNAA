//! Four numbers, or two of double precision, at a time: just what the filters need. NEON on the Raspberry Pi, plain arrays
//! elsewhere, so that the tests on a computer run the same code.

#![allow(dead_code)]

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
    /// No instruction, but one more thing that the compiler has to keep in order.
    #[inline(always)]
    fn now(mut v: float32x4_t) -> float32x4_t {
        unsafe { std::arch::asm!("/* {0:v} */", inout(vreg) v, options(nomem, nostack, preserves_flags)) };
        v
    }
    #[inline(always)]
    fn now_u(v: uint32x4_t) -> uint32x4_t {
        unsafe { vreinterpretq_u32_f32(now(vreinterpretq_f32_u32(v))) }
    }
    #[inline(always)]
    pub fn load_u(v: [u32; 4]) -> U4 {
        unsafe { U4(vld1q_u32(v.as_ptr())) }
    }

    #[inline(always)]
    pub fn load_i(v: [i32; 4]) -> I4 {
        unsafe { I4(vld1q_s32(v.as_ptr())) }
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
        /// `self + x * x`
        #[inline(always)]
        pub fn plus_square(self, x: F4) -> F4 {
            unsafe { F4(vfmaq_f32(self.0, x.0, x.0)) }
        }
        /// `|self - o|`
        #[inline(always)]
        pub fn distance(self, o: F4) -> F4 {
            unsafe { F4(vabdq_f32(self.0, o.0)) }
        }
        #[inline(always)]
        pub fn above_zero(self) -> F4 {
            unsafe { F4(vmaxq_f32(self.0, vdupq_n_f32(0.0))) }
        }
        /// Calculated in the order of these calls, however the compiler would arrange it.
        #[inline(always)]
        pub fn now(self) -> F4 {
            F4(now(self.0))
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
        #[inline(always)]
        pub fn bits(self) -> [u32; 4] {
            let mut a = [0u32; 4];
            unsafe { vst1q_u32(a.as_mut_ptr(), vreinterpretq_u32_f32(self.0)) };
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
        /// One bit further, with a new lowest bit where `y` is negative.
        #[inline(always)]
        pub fn push(self, y: F4) -> U4 {
            unsafe {
                U4(vsraq_n_u32::<31>(vaddq_u32(self.0, self.0), vreinterpretq_u32_f32(y.0)))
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
        pub fn splat(v: f64) -> D2 {
            unsafe { D2(vdupq_n_f64(v)) }
        }
        /// # Safety
        /// `ptr` must be valid for reading 2 `f64` values.
        #[inline(always)]
        pub unsafe fn load(ptr: *const f64) -> D2 {
            D2(vld1q_f64(ptr))
        }
        /// # Safety
        /// `ptr` must be valid for writing 2 `f64` values.
        #[inline(always)]
        pub unsafe fn store(self, ptr: *mut f64) {
            vst1q_f64(ptr, self.0);
        }
        #[inline(always)]
        pub fn add(self, o: D2) -> D2 {
            unsafe { D2(vaddq_f64(self.0, o.0)) }
        }
        #[inline(always)]
        pub fn sub(self, o: D2) -> D2 {
            unsafe { D2(vsubq_f64(self.0, o.0)) }
        }
        #[inline(always)]
        pub fn mul(self, o: D2) -> D2 {
            unsafe { D2(vmulq_f64(self.0, o.0)) }
        }
        /// `self + a * b`
        #[inline(always)]
        pub fn fma(self, a: D2, b: D2) -> D2 {
            unsafe { D2(vfmaq_f64(self.0, a.0, b.0)) }
        }
        /// `self - a * b`
        #[inline(always)]
        pub fn fnma(self, a: D2, b: D2) -> D2 {
            unsafe { D2(vfmsq_f64(self.0, a.0, b.0)) }
        }
        #[inline(always)]
        pub fn abs(self) -> D2 {
            unsafe { D2(vabsq_f64(self.0)) }
        }
        #[inline(always)]
        pub fn neg(self) -> D2 {
            unsafe { D2(vnegq_f64(self.0)) }
        }
        #[inline(always)]
        pub fn max(self, o: D2) -> D2 {
            unsafe { D2(vmaxq_f64(self.0, o.0)) }
        }
        #[inline(always)]
        pub fn min(self, o: D2) -> D2 {
            unsafe { D2(vminq_f64(self.0, o.0)) }
        }
        #[inline(always)]
        pub fn lane0(self) -> f64 {
            unsafe { vgetq_lane_f64::<0>(self.0) }
        }
        #[inline(always)]
        pub fn lane1(self) -> f64 {
            unsafe { vgetq_lane_f64::<1>(self.0) }
        }
        #[inline(always)]
        pub fn min_lane(self) -> f64 {
            self.lane0().min(self.lane1())
        }
        #[inline(always)]
        pub fn any_exceeds(self, limit: f64) -> bool {
            let a = self.abs();
            !(a.lane0() <= limit && a.lane1() <= limit)
        }
        /// `self * by[I]`
        #[inline(always)]
        pub fn times<const I: i32>(self, by: D2) -> D2 {
            unsafe { D2(vmulq_laneq_f64::<I>(self.0, by.0)) }
        }
        /// The first two of the four numbers.
        #[inline(always)]
        pub fn single(self) -> F4 {
            unsafe { F4(vcombine_f32(vcvt_f32_f64(self.0), vdup_n_f32(0.0))) }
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
        pub fn add(self, o: I4) -> I4 {
            unsafe { I4(vaddq_s32(self.0, o.0)) }
        }
        /// Two numbers in each, which is faster than four on their own.
        #[inline(always)]
        pub fn halves(self) -> [u64; 2] {
            unsafe { [vgetq_lane_u64::<0>(vreinterpretq_u64_s32(self.0)), vgetq_lane_u64::<1>(vreinterpretq_u64_s32(self.0))] }
        }
        #[cfg(test)]
        pub fn array(self) -> [i32; 4] {
            unsafe { std::mem::transmute(self.0) }
        }
        /// The number that this is a multiple of 2^-20 of.
        #[inline(always)]
        pub fn float(self) -> F4 {
            unsafe { F4(vcvtq_n_f32_s32::<20>(self.0)) }
        }
    }

    impl F4 {
        /// `self + x * by[I]`
        #[inline(always)]
        pub fn plus_lane<const I: i32>(self, x: F4, by: F4) -> F4 {
            unsafe { F4(vfmaq_laneq_f32::<I>(self.0, x.0, by.0)) }
        }
        /// `self * by[I]`
        #[inline(always)]
        pub fn times_lane<const I: i32>(self, by: F4) -> F4 {
            unsafe { F4(vmulq_laneq_f32::<I>(self.0, by.0)) }
        }
        #[inline(always)]
        pub fn join(a: D2, b: D2) -> F4 {
            unsafe { F4(vcvt_high_f32_f64(vcvt_f32_f64(a.0), b.0)) }
        }
        /// As a whole number of 2^-20.
        #[inline(always)]
        pub fn fixed(self) -> I4 {
            unsafe { I4(vcvtq_n_s32_f32::<20>(self.0)) }
        }
    }

    /// Two generators of random numbers side by side (xoshiro256++).
    #[derive(Clone)]
    pub struct Random {
        s: [uint64x2_t; 4],
        last: int8x16_t,
    }

    impl Random {
        pub fn new(seeds: [[u64; 2]; 4]) -> Self {
            unsafe { Self { s: seeds.map(|s| vld1q_u64(s.as_ptr())), last: vdupq_n_s8(0) } }
        }

        /// Adds to each of the sixteen numbers `scale` times a random one from -128 to 127, less the one
        /// before.
        #[inline(always)]
        pub fn add_to(&mut self, [a, b, c, d]: [I4; 4], scale: i16) -> [I4; 4] {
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
                let v = vreinterpretq_s8_u64(x);
                let before = vextq_s8::<15>(self.last, v);
                self.last = v;
                let (low, high) = (vsubl_s8(vget_low_s8(v), vget_low_s8(before)), vsubl_high_s8(v, before));
                [
                    I4(vmlal_n_s16(a.0, vget_low_s16(low), scale)),
                    I4(vmlal_high_n_s16(b.0, low, scale)),
                    I4(vmlal_n_s16(c.0, vget_low_s16(high), scale)),
                    I4(vmlal_high_n_s16(d.0, high, scale)),
                ]
            }
        }
    }

    /// Finds the four smallest of eight ranks (none negative), in steps, so that other work fits in between.
    #[derive(Clone, Copy)]
    pub struct Order(uint32x4_t, uint32x4_t);

    #[inline(always)]
    fn low(x: uint32x4_t, y: uint32x4_t) -> uint32x4_t {
        unsafe { vreinterpretq_u32_u64(vzip1q_u64(vreinterpretq_u64_u32(x), vreinterpretq_u64_u32(y))) }
    }
    #[inline(always)]
    fn high(x: uint32x4_t, y: uint32x4_t) -> uint32x4_t {
        unsafe { vreinterpretq_u32_u64(vzip2q_u64(vreinterpretq_u64_u32(x), vreinterpretq_u64_u32(y))) }
    }

    impl Order {
        /// The lowest three bits say which one it is. As integers, positive numbers keep their order.
        #[inline(always)]
        pub fn new(p: F4, n: F4) -> Self {
            unsafe {
                let tag = |v: F4, t: [u32; 4]| now_u(vorrq_u32(now_u(vbicq_u32(vreinterpretq_u32_f32(v.0), vdupq_n_u32(7))), vld1q_u32(t.as_ptr())));
                Self(tag(p, [0, 1, 2, 3]), tag(n, [4, 5, 6, 7]))
            }
        }
        /// Sorts both halves at the same time. Afterwards: [first of a, first of b, last of a, last of b] of
        /// the pairs.
        #[inline(always)]
        pub fn halves(self) -> Self {
            unsafe {
                let (u, v) = (now_u(low(self.0, self.1)), now_u(high(self.0, self.1)));
                let (lo, hi) = (now_u(vminq_u32(u, v)), now_u(vmaxq_u32(u, v)));
                Self(now_u(vuzp1q_u32(lo, hi)), now_u(vuzp2q_u32(lo, hi)))
            }
        }
        #[inline(always)]
        pub fn pairs(self) -> Self {
            unsafe { Self(now_u(vminq_u32(self.0, self.1)), now_u(vmaxq_u32(self.0, self.1))) }
        }
        /// Afterwards the two candidates for each of the four places.
        #[inline(always)]
        pub fn sorted(self) -> Self {
            unsafe {
                let (lo, hi) = (self.0, self.1);
                // lo: smallest of a, of b, and the lower of the upper pairs. hi: upper of the lower pairs, largest
                let (m1, m2) = (now_u(high(lo, lo)), now_u(low(hi, hi)));
                let (second, third) = (now_u(vminq_u32(m1, m2)), now_u(vmaxq_u32(m1, m2)));
                // smallest: [a, b, .., ..], second: [a, b, a, b], third likewise, largest: [.., .., a, b]
                // Lowest four of two sorted rows: the smaller of a(i) and b(3 - i)
                let first = now_u(vzip1q_u32(lo, second)); // a0 a1 b0 b1
                let a23 = now_u(vzip1q_u32(third, now_u(vextq_u32::<2>(hi, hi)))); // a2 a3 b2 b3
                Self(first, now_u(vrev64q_u32(now_u(vextq_u32::<2>(a23, a23))))) // b3 b2 a3 a2
            }
        }
        /// Where they were, and +1 for the first half and -1 for the second.
        #[inline(always)]
        pub fn best(self) -> (Pick, F4) {
            unsafe {
                let four = now_u(vminq_u32(self.0, self.1));
                let which = vandq_u32(four, vdupq_n_u32(7));
                let bytes = now_u(vmlaq_n_u32(vdupq_n_u32(0x0302_0100), which, 0x0404_0404));
                let y = vbslq_f32(vdupq_n_u32(0x8000_0000), vreinterpretq_f32_u32(vshlq_n_u32::<29>(four)), vdupq_n_f32(1.0));
                (Pick(vreinterpretq_u8_u32(bytes)), F4(now(y)))
            }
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
        fn scale(self, by: f32) -> F4 {
            map(|i| self.0[i] * by)
        }
        #[inline(always)]
        fn plus(self, x: F4, by: f32) -> F4 {
            map(|i| self.0[i] + x.0[i] * by)
        }
        #[inline(always)]
        pub fn plus_square(self, x: F4) -> F4 {
            map(|i| self.0[i] + x.0[i] * x.0[i])
        }
        #[inline(always)]
        pub fn distance(self, o: F4) -> F4 {
            map(|i| (self.0[i] - o.0[i]).abs())
        }
        #[inline(always)]
        pub fn above_zero(self) -> F4 {
            map(|i| self.0[i].max(0.0))
        }
        #[inline(always)]
        pub fn now(self) -> F4 {
            self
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
        pub fn bits(self) -> [u32; 4] {
            [
                self.0[0].to_bits(),
                self.0[1].to_bits(),
                self.0[2].to_bits(),
                self.0[3].to_bits(),
            ]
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

    pub fn load_i(v: [i32; 4]) -> I4 {
        I4(v)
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
            U4(std::array::from_fn(|i| self.0[i] << 1 | (y.0[i] < 0.0) as u32))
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
        pub fn splat(v: f64) -> D2 {
            D2([v, v])
        }
        /// # Safety
        /// `ptr` must be valid for reading 2 `f64` values.
        #[inline(always)]
        pub unsafe fn load(ptr: *const f64) -> D2 {
            D2([*ptr, *ptr.add(1)])
        }
        /// # Safety
        /// `ptr` must be valid for writing 2 `f64` values.
        #[inline(always)]
        pub unsafe fn store(self, ptr: *mut f64) {
            *ptr = self.0[0];
            *ptr.add(1) = self.0[1];
        }
        #[inline(always)]
        pub fn add(self, o: D2) -> D2 {
            D2([self.0[0] + o.0[0], self.0[1] + o.0[1]])
        }
        #[inline(always)]
        pub fn sub(self, o: D2) -> D2 {
            D2([self.0[0] - o.0[0], self.0[1] - o.0[1]])
        }
        #[inline(always)]
        pub fn mul(self, o: D2) -> D2 {
            D2([self.0[0] * o.0[0], self.0[1] * o.0[1]])
        }
        /// `self + a * b`
        #[inline(always)]
        pub fn fma(self, a: D2, b: D2) -> D2 {
            D2([a.0[0].mul_add(b.0[0], self.0[0]), a.0[1].mul_add(b.0[1], self.0[1])])
        }
        /// `self - a * b`
        #[inline(always)]
        pub fn fnma(self, a: D2, b: D2) -> D2 {
            D2([(-a.0[0]).mul_add(b.0[0], self.0[0]), (-a.0[1]).mul_add(b.0[1], self.0[1])])
        }
        #[inline(always)]
        pub fn abs(self) -> D2 {
            D2([self.0[0].abs(), self.0[1].abs()])
        }
        #[inline(always)]
        pub fn neg(self) -> D2 {
            D2([-self.0[0], -self.0[1]])
        }
        #[inline(always)]
        pub fn max(self, o: D2) -> D2 {
            D2([self.0[0].max(o.0[0]), self.0[1].max(o.0[1])])
        }
        #[inline(always)]
        pub fn min(self, o: D2) -> D2 {
            D2([self.0[0].min(o.0[0]), self.0[1].min(o.0[1])])
        }
        #[inline(always)]
        pub fn lane0(self) -> f64 {
            self.0[0]
        }
        #[inline(always)]
        pub fn lane1(self) -> f64 {
            self.0[1]
        }
        #[inline(always)]
        pub fn min_lane(self) -> f64 {
            self.0[0].min(self.0[1])
        }
        #[inline(always)]
        pub fn any_exceeds(self, limit: f64) -> bool {
            !(self.0[0].abs() <= limit && self.0[1].abs() <= limit)
        }
        #[inline(always)]
        pub fn times<const I: i32>(self, by: D2) -> D2 {
            D2(self.0.map(|v| v * by.0[I as usize]))
        }
        #[inline(always)]
        pub fn single(self) -> F4 {
            F4([self.0[0] as f32, self.0[1] as f32, 0.0, 0.0])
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
        pub fn add(self, o: I4) -> I4 {
            I4(std::array::from_fn(|i| self.0[i].wrapping_add(o.0[i])))
        }
        #[inline(always)]
        pub fn halves(self) -> [u64; 2] {
            [0, 2].map(|i| self.0[i] as u32 as u64 | (self.0[i + 1] as u32 as u64) << 32)
        }
        #[cfg(test)]
        pub fn array(self) -> [i32; 4] {
            self.0
        }
        pub fn float(self) -> F4 {
            F4(self.0.map(|v| v as f32 / 1_048_576.0))
        }
    }

    impl F4 {
        #[inline(always)]
        pub fn plus_lane<const I: i32>(self, x: F4, by: F4) -> F4 {
            self.plus(x, by.0[I as usize])
        }
        #[inline(always)]
        pub fn times_lane<const I: i32>(self, by: F4) -> F4 {
            self.scale(by.0[I as usize])
        }
        #[inline(always)]
        pub fn join(a: D2, b: D2) -> F4 {
            F4([a.0[0] as f32, a.0[1] as f32, b.0[0] as f32, b.0[1] as f32])
        }
        #[inline(always)]
        pub fn fixed(self) -> I4 {
            I4(self.0.map(|v| (v * 1_048_576.0) as i32))
        }
    }

    #[derive(Clone)]
    pub struct Random {
        s: [[u64; 4]; 2],
        last: i8,
    }

    impl Random {
        pub fn new(seeds: [[u64; 2]; 4]) -> Self {
            Self { s: [0, 1].map(|lane| seeds.map(|s| s[lane])), last: 0 }
        }

        pub fn add_to(&mut self, mut to: [I4; 4], scale: i16) -> [I4; 4] {
            for (s, to) in self.s.iter_mut().zip(to.chunks_exact_mut(2)) {
                let x = s[0].wrapping_add(s[3]).rotate_left(23).wrapping_add(s[0]).to_le_bytes();
                let t = s[1] << 17;
                s[2] ^= s[0];
                s[3] ^= s[1];
                s[1] ^= s[2];
                s[0] ^= s[3];
                s[2] ^= t;
                s[3] = s[3].rotate_left(45);
                for (to, x) in to.iter_mut().flat_map(|t| &mut t.0).zip(x) {
                    let v = x as i8;
                    *to = to.wrapping_add((v as i32 - self.last as i32) * scale as i32);
                    self.last = v;
                }
            }
            to
        }
    }

    pub struct Order([u32; 8]);

    impl Order {
        #[inline(always)]
        pub fn new(p: F4, n: F4) -> Self {
            Self(std::array::from_fn(|i| (if i < 4 { p.0[i] } else { n.0[i - 4] }).to_bits() & !7 | i as u32))
        }
        pub fn halves(self) -> Self {
            self
        }
        pub fn pairs(self) -> Self {
            self
        }
        #[inline(always)]
        pub fn sorted(mut self) -> Self {
            self.0.sort_unstable();
            self
        }
        #[inline(always)]
        pub fn best(self) -> (Pick, F4) {
            let at: [usize; 4] = std::array::from_fn(|i| (self.0[i] & 7) as usize);
            (Pick(at), F4(at.map(|i| if i < 4 { 1.0 } else { -1.0 })))
        }
    }
}

pub use imp::*;
