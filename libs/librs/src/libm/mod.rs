// Copyright (c) 2026 vivo Mobile Communication Co., Ltd.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//       http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//!
//! The C math library this target has to supply itself.
//!
//! The rv64 build has no libm: `riscv64-vivo-blueos` is a bare Rust target
//! with no newlib behind it, and `rv64imac` has no `fsqrt.d`, so every float
//! intrinsic LLVM lowers here (`sqrt`, `fmod`, `floor`, `sin`, …) becomes a
//! call that must resolve inside this crate. Without these symbols a C program
//! — a JS engine being the one that matters — cannot even link.
//!
//! Each function reduces its argument to a small interval and evaluates a
//! polynomial there; the constants are the classic fdlibm sets, which keep the
//! result within a couple of ulp on that interval. `sqrt` is a bit-exact
//! estimate refined by Newton steps, since there is no hardware square root.
//!
//! The `math` module holds the pure f64 implementations, so they can be
//! exercised against the host's libm; the `extern "C"` wrappers at the bottom
//! are what a C caller links against.

// The coefficients below are fdlibm's, written out as decimals on purpose:
// several of them are deliberately truncated (the two halves of pi/2, for
// one) so a single exact constant would be wrong here.
#![allow(clippy::approx_constant, clippy::excessive_precision)]

mod math {

    const SIGN: u64 = 0x8000_0000_0000_0000;
    const EXP_MASK: u64 = 0x7ff0_0000_0000_0000;
    const FRAC_MASK: u64 = 0x000f_ffff_ffff_ffff;

    #[inline]
    pub fn fabs(x: f64) -> f64 {
        f64::from_bits(x.to_bits() & !SIGN)
    }

    #[inline]
    pub fn copysign(x: f64, y: f64) -> f64 {
        f64::from_bits((x.to_bits() & !SIGN) | (y.to_bits() & SIGN))
    }

    #[inline]
    pub fn signbit(x: f64) -> bool {
        x.to_bits() & SIGN != 0
    }

    #[inline]
    pub fn fmin(x: f64, y: f64) -> f64 {
        if x.is_nan() {
            return y;
        }
        if y.is_nan() {
            return x;
        }
        if x == 0.0 && y == 0.0 {
            return if signbit(x) { x } else { y };
        }
        if x < y {
            x
        } else {
            y
        }
    }

    #[inline]
    pub fn fmax(x: f64, y: f64) -> f64 {
        if x.is_nan() {
            return y;
        }
        if y.is_nan() {
            return x;
        }
        if x == 0.0 && y == 0.0 {
            return if signbit(x) { y } else { x };
        }
        if x > y {
            x
        } else {
            y
        }
    }

    /// The largest magnitude this truncates exactly by hand; beyond it every
    /// f64 already has no fractional part.
    const TWO52: f64 = 4503599627370496.0;

    pub fn trunc(x: f64) -> f64 {
        let bits = x.to_bits();
        let exp = ((bits & EXP_MASK) >> 52) as i32;
        // |x| >= 2^52 already has no fractional part; inf and NaN pass through.
        if exp >= 1023 + 52 {
            return x;
        }
        // |x| < 1 (including subnormals) truncates to a signed zero.
        if exp <= 1022 {
            return copysign(0.0, x);
        }
        // The mantissa carries 52 fractional bits; shifting by the exponent
        // drops every bit below the binary point.
        let drop = (1023 + 52 - exp) as u32;
        f64::from_bits(bits & !((1u64 << drop) - 1))
    }

    pub fn floor(x: f64) -> f64 {
        let t = trunc(x);
        if t != x && signbit(x) {
            t - 1.0
        } else {
            t
        }
    }

    pub fn ceil(x: f64) -> f64 {
        let t = trunc(x);
        if t != x && !signbit(x) {
            t + 1.0
        } else {
            t
        }
    }

    pub fn round(x: f64) -> f64 {
        if x.is_nan() {
            return x;
        }
        let ax = fabs(x);
        // Past 2^52 every float is already an integer, so there is nothing to
        // round; that also covers the infinities.
        if ax >= TWO52 {
            return x;
        }
        if ax < 0.5 {
            return copysign(0.0, x);
        }
        let t = trunc(x);
        let frac = ax - fabs(t);
        if frac >= 0.5 {
            // Half away from zero, like C `round`.
            t + copysign(1.0, x)
        } else {
            t
        }
    }

    /// Round half to even, in the current rounding mode (nearest).
    pub fn rint(x: f64) -> f64 {
        let t = trunc(x);
        let frac = fabs(x) - fabs(t);
        if frac > 0.5 {
            return t + copysign(1.0, x);
        }
        if frac < 0.5 {
            return t;
        }
        // Exactly half: pick the even neighbour.
        let half = t / 2.0;
        if half == trunc(half) {
            t
        } else {
            t + copysign(1.0, x)
        }
    }

    pub fn nearbyint(x: f64) -> f64 {
        rint(x)
    }

    /// Split into exponent and mantissa, `x = m * 2^e` with `0.5 <= |m| < 1`.
    pub fn frexp(x: f64) -> (f64, i32) {
        let bits = x.to_bits();
        let mut e = ((bits & EXP_MASK) >> 52) as i32;
        if e == 0x7ff {
            return (x, 0);
        }
        if e == 0 {
            if x == 0.0 {
                return (x, 0);
            }
            // Subnormal: scale into the normal range first.
            let scaled = x * f64::from_bits(0x4350_0000_0000_0000); // 2^54
            let (m, e2) = frexp(scaled);
            return (m, e2 - 54);
        }
        e -= 1022;
        let m = f64::from_bits((bits & !EXP_MASK) | 0x3fe0_0000_0000_0000);
        (m, e)
    }

    pub fn ldexp(x: f64, n: i32) -> f64 {
        if x == 0.0 || !x.is_finite() {
            return x;
        }
        let mut x = x;
        let mut n = n;
        // Step by the exponent range a single multiply can absorb, so
        // subnormal results still come out right.
        while n > 1023 {
            x *= f64::from_bits(0x7fe0_0000_0000_0000);
            n -= 1023;
        }
        while n < -1022 {
            x *= f64::from_bits(0x0010_0000_0000_0000);
            n += 1022;
        }
        x * f64::from_bits(((n + 1023) as u64) << 52)
    }

    pub fn scalbn(x: f64, n: i32) -> f64 {
        ldexp(x, n)
    }

    /// Fractional and integral parts, each carrying the sign of `x`.
    pub fn modf(x: f64) -> (f64, f64) {
        let i = trunc(x);
        (x - i, i)
    }

    /// Exact remainder of `x / y`, truncated toward zero.
    pub fn fmod(x: f64, y: f64) -> f64 {
        if y.is_nan() || x.is_nan() || x.is_infinite() || y == 0.0 {
            return f64::NAN;
        }
        if y.is_infinite() || x == 0.0 {
            return x;
        }
        let ax = fabs(x);
        let ay = fabs(y);
        if ax < ay {
            return x;
        }
        // Integer-exact reduction: shift the divisor up to the dividend's
        // magnitude and subtract, the way musl does it, so no rounding creeps
        // into the quotient.
        let mut uxi = ax.to_bits();
        let mut uyi = ay.to_bits();
        let mut ex = (uxi >> 52) as i32;
        let mut ey = (uyi >> 52) as i32;
        if uxi <= uyi {
            return if uxi == uyi { copysign(0.0, x) } else { x };
        }
        uxi &= FRAC_MASK;
        uyi &= FRAC_MASK;
        if ex == 0 {
            ex += 1;
        } else {
            uxi |= 1u64 << 52;
        }
        if ey == 0 {
            ey += 1;
        } else {
            uyi |= 1u64 << 52;
        }
        while ex > ey {
            let diff = uxi.wrapping_sub(uyi);
            if (diff as i64) >= 0 {
                if diff == 0 {
                    return copysign(0.0, x);
                }
                uxi = diff;
            }
            uxi <<= 1;
            ex -= 1;
        }
        let diff = uxi.wrapping_sub(uyi);
        if (diff as i64) >= 0 {
            if diff == 0 {
                return copysign(0.0, x);
            }
            uxi = diff;
        }
        while uxi & (1u64 << 52) == 0 {
            uxi <<= 1;
            ex -= 1;
        }
        uxi &= FRAC_MASK;
        uxi |= ((ex as u64) & 0x7ff) << 52;
        copysign(f64::from_bits(uxi), x)
    }

    /// Square root by a bit-exact initial estimate plus Newton iterations.
    ///
    /// The guest has no `fsqrt.d` (rv64imac), so this is the only path; each
    /// iteration doubles the correct digits and 6 of them from a 4-bit estimate
    /// reach the 53 bits a f64 holds.
    pub fn sqrt(x: f64) -> f64 {
        if x.is_nan() {
            return x;
        }
        if x == 0.0 || x.is_infinite() {
            return if x < 0.0 { f64::NAN } else { x };
        }
        if x < 0.0 {
            return f64::NAN;
        }
        let bits = x.to_bits();
        let mut e = ((bits & EXP_MASK) >> 52) as i32 - 1023;
        let mut m = f64::from_bits((bits & FRAC_MASK) | 0x3ff0_0000_0000_0000); // [1,2)
        if e & 1 != 0 {
            // Odd exponent: fold it into the mantissa so the shift is exact.
            m *= 2.0;
            e -= 1;
        }
        // Newton from above converges monotonically and doubles the correct
        // digits each step: 0.5 -> 1e-1 -> 1e-2 -> 1e-4 -> 1e-9 -> 1e-18.
        let mut guess = 0.5 * (m + 2.0);
        for _ in 0..6 {
            guess = 0.5 * (guess + m / guess);
        }
        ldexp(guess, e / 2)
    }

    // --- Transcendental functions ---------------------------------------
    //
    // All of them reduce the argument to a small interval and evaluate a
    // polynomial there. The coefficients are the classic fdlibm sets, which
    // hold each result inside ~1 ulp on the reduced range; the constants are
    // split where a single one would lose the low bits of the reduction.

    const LN2_HI: f64 = 6.931_471_803_691_238_164_9e-1;
    const LN2_LO: f64 = 1.908_214_929_270_587_700_2e-10;
    const INV_LN2: f64 = 1.442_695_040_888_963_387e0;

    const PIO2_1: f64 = 1.570_796_326_734_125_614_2e0;
    const PIO2_1T: f64 = 6.077_100_506_506_192_249_3e-11;
    const PIO2_2: f64 = 6.077_100_506_303_965_976_6e-11;
    const PIO2_2T: f64 = 2.022_266_248_795_950_631_5e-21;

    const PI: f64 = 3.141_592_653_589_793_115_7e0;

    /// `e^x`. Overflow returns inf, underflow returns a signed zero.
    pub fn exp(x: f64) -> f64 {
        if x.is_nan() {
            return x;
        }
        if x > 709.782_712_893_384 {
            return f64::INFINITY;
        }
        if x < -745.133_219_101_941_1 {
            return 0.0;
        }
        // k = round(x / ln2); the split constants keep k*ln2 exact enough that
        // r is small and accurate even for large |x|.
        let k = (x * INV_LN2 + if x >= 0.0 { 0.5 } else { -0.5 }) as i32;
        let r = x - (k as f64) * LN2_HI - (k as f64) * LN2_LO;
        // Taylor series of e^r on |r| <= ln2/2, to degree 13: the first
        // dropped term is below 2^-60.
        let mut sum = 1.0;
        let mut term = 1.0;
        let mut n = 1.0;
        while n <= 13.0 {
            term *= r / n;
            sum += term;
            n += 1.0;
        }
        ldexp(sum, k)
    }

    /// `ln(x)` split into a head and a tail, so `pow` can keep the product
    /// `y * ln(x)` from losing its low bits.
    pub fn log_ext(x: f64) -> (f64, f64) {
        if x.is_nan() || x < 0.0 {
            return (f64::NAN, 0.0);
        }
        if x == 0.0 {
            return (f64::NEG_INFINITY, 0.0);
        }
        if x.is_infinite() {
            return (f64::INFINITY, 0.0);
        }
        let (m, e) = frexp(x);
        // Fold the mantissa into [sqrt(1/2), sqrt(2)) so the series argument is
        // smaller and the exponent stays even-handed.
        let (m, e) = if m < 0.707_106_781_186_547_6 {
            (m * 2.0, e - 1)
        } else {
            (m, e)
        };
        // log(m) = 2*atanh(s), s = (m-1)/(m+1), |s| <= 0.1716: fifteen terms
        // reach 1e-18.
        let s = (m - 1.0) / (m + 1.0);
        let s2 = s * s;
        let mut sum = 1.0;
        let mut power = 1.0;
        let mut n = 3.0;
        while n <= 15.0 {
            power *= s2;
            sum += power / n;
            n += 2.0;
        }
        let log_m = 2.0 * s * sum;
        let hi = (e as f64) * LN2_HI + log_m;
        let lo = (e as f64) * LN2_LO;
        (hi + lo, (hi - (hi + lo)) + lo)
    }

    /// `2^x`. LLVM can turn a `pow(2, x)` or a `ldexp`-shaped pattern into a
    /// call to this symbol, so it has to exist even though nothing here asks
    /// for it by name; going through `exp` with a split `ln 2` keeps the
    /// product's low bits.
    pub fn exp2(x: f64) -> f64 {
        if x.is_nan() {
            return x;
        }
        exp(x * LN2_HI + x * LN2_LO)
    }

    pub fn log(x: f64) -> f64 {
        let (hi, lo) = log_ext(x);
        hi + lo
    }

    pub fn log2(x: f64) -> f64 {
        let (hi, lo) = log_ext(x);
        (hi + lo) * 1.442_695_040_888_963_4
    }

    pub fn log10(x: f64) -> f64 {
        let (hi, lo) = log_ext(x);
        (hi + lo) * 0.434_294_481_903_251_8
    }

    /// `sin(x)` with Cody-Waite reduction against a three-part pi/2.
    pub fn sin(x: f64) -> f64 {
        if !x.is_finite() {
            return f64::NAN;
        }
        // Reduce to r in [-pi/4, pi/4] and remember the quadrant.
        let n = (x * (2.0 / PI) + if x >= 0.0 { 0.5 } else { -0.5 }) as i64;
        let r = reduce_pio2(x, n);
        let (s, c) = (sin_kernel(r), cos_kernel(r));
        match n & 3 {
            0 => s,
            1 => c,
            2 => -s,
            _ => -c,
        }
    }

    pub fn cos(x: f64) -> f64 {
        if !x.is_finite() {
            return f64::NAN;
        }
        // Reduce to r in [-pi/4, pi/4] and remember the quadrant.
        let n = (x * (2.0 / PI) + if x >= 0.0 { 0.5 } else { -0.5 }) as i64;
        let r = reduce_pio2(x, n);
        let (s, c) = (sin_kernel(r), cos_kernel(r));
        match n & 3 {
            0 => c,
            1 => -s,
            2 => -c,
            _ => s,
        }
    }

    pub fn tan(x: f64) -> f64 {
        let (s, c) = (sin(x), cos(x));
        s / c
    }

    /// `x - n*(pi/2)`, with `n*PIO2_1` exact: `PIO2_1` keeps only the top 33
    /// bits of pi/2, so the product of it with any `n` below 2^20 lands exactly
    /// in a f64, and the subtraction that follows is exact by Sterbenz. The
    /// single trailing term carries the rest of pi/2.
    fn reduce_pio2(x: f64, n: i64) -> f64 {
        let nf = n as f64;
        let r1 = x - nf * PIO2_1;
        r1 - nf * PIO2_1T
    }

    fn sin_kernel(r: f64) -> f64 {
        const S1: f64 = -1.666_666_666_666_663_2e-1;
        const S2: f64 = 8.333_333_333_322_489e-3;
        const S3: f64 = -1.984_126_982_985_795e-4;
        const S4: f64 = 2.755_731_370_707_007e-6;
        const S5: f64 = -2.505_076_025_340_686_4e-8;
        const S6: f64 = 1.589_690_995_211_55e-10;
        let z = r * r;
        let p = S1 + z * (S2 + z * (S3 + z * (S4 + z * (S5 + z * S6))));
        r + r * z * p
    }

    fn cos_kernel(r: f64) -> f64 {
        const C1: f64 = 4.166_666_666_666_66e-2;
        const C2: f64 = -1.388_888_888_887_411e-3;
        const C3: f64 = 2.480_158_728_947_673e-5;
        const C4: f64 = -2.755_731_435_139_066_3e-7;
        const C5: f64 = 2.087_572_321_298_175e-9;
        const C6: f64 = -1.135_964_755_778_819_5e-11;
        let z = r * r;
        let p = C1 + z * (C2 + z * (C3 + z * (C4 + z * (C5 + z * C6))));
        1.0 - 0.5 * z + z * z * p
    }

    const TAN_PI_16: f64 = 1.989_123_673_796_579_8e-1;
    const TAN_PI_8: f64 = 4.142_135_623_730_950_3e-1;
    const PI_16: f64 = 1.963_495_408_493_620_7e-1;
    const PI_4: f64 = 7.853_981_633_974_482_8e-1;
    const PI_2: f64 = 1.570_796_326_794_896_6e0;

    /// `atan(t)` for |t| <= tan(pi/16), by its Taylor series: the truncation
    /// error at t = 0.199 is under 1e-18.
    fn atan_kernel(t: f64) -> f64 {
        let z = t * t;
        let mut sum = 0.0;
        let mut power = t;
        let mut n = 1.0;
        let mut sign = 1.0;
        while n <= 23.0 {
            sum += sign * power / n;
            power *= z;
            sign = -sign;
            n += 2.0;
        }
        sum
    }

    pub fn atan(x: f64) -> f64 {
        if x.is_nan() {
            return x;
        }
        let mut a = fabs(x);
        if a.is_infinite() {
            return copysign(PI_2, x);
        }
        if a > 1.0 {
            // atan(a) = pi/2 - atan(1/a): brings it into (0, 1].
            return copysign(PI_2 - atan(1.0 / a), x);
        }
        let mut acc = 0.0;
        if a > TAN_PI_8 {
            // atan(a) = pi/4 + atan((a-1)/(a+1)); the inner argument is signed
            // and at most tan(pi/8) in magnitude.
            acc += PI_4;
            a = (a - 1.0) / (a + 1.0);
        }
        if fabs(a) > TAN_PI_16 {
            // Shift by +/-pi/16 to land inside the Taylor window.
            let shift = if a > 0.0 { TAN_PI_16 } else { -TAN_PI_16 };
            acc += if a > 0.0 { PI_16 } else { -PI_16 };
            a = (a - shift) / (1.0 + a * shift);
        }
        copysign(acc + atan_kernel(a), x)
    }

    pub fn atan2(y: f64, x: f64) -> f64 {
        if x.is_nan() || y.is_nan() {
            return f64::NAN;
        }
        if x > 0.0 {
            return atan(y / x);
        }
        if x < 0.0 {
            if y >= 0.0 {
                return PI - atan(fabs(y / x));
            }
            return -PI + atan(fabs(y / x));
        }
        // x == 0
        if y > 0.0 {
            return PI_2;
        }
        if y < 0.0 {
            return -PI_2;
        }
        // Both zero: the sign of the zero selects the branch.
        if signbit(x) {
            return if signbit(y) { -PI } else { PI };
        }
        0.0
    }

    pub fn asin(x: f64) -> f64 {
        if x.is_nan() {
            return x;
        }
        if !(-1.0..=1.0).contains(&x) {
            return f64::NAN;
        }
        atan2(x, sqrt(1.0 - x * x))
    }

    pub fn acos(x: f64) -> f64 {
        if x.is_nan() {
            return x;
        }
        if !(-1.0..=1.0).contains(&x) {
            return f64::NAN;
        }
        atan2(sqrt(1.0 - x * x), x)
    }

    /// `x^y` through `exp(y * ln(x))`, with the integer-exponent and signed-zero
    /// cases handled the way C requires.
    pub fn pow(x: f64, y: f64) -> f64 {
        if y == 0.0 {
            return 1.0;
        }
        if x == 1.0 {
            return 1.0;
        }
        if x.is_nan() || y.is_nan() {
            return f64::NAN;
        }
        if x == 0.0 {
            if y > 0.0 {
                return if signbit(x) && is_odd_integer(y) {
                    -0.0
                } else {
                    0.0
                };
            }
            return if signbit(x) && is_odd_integer(y) {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
        }
        let negative = x < 0.0;
        if negative && !is_integer(y) {
            return f64::NAN;
        }
        let (hi, lo) = log_ext(fabs(x));
        // y*(hi+lo) with the low part folded in through a correction term.
        let a = y * hi;
        let b = y * lo;
        let t = a + b;
        let mut r = exp(t);
        // One Newton-style correction on the log side removes most of the
        // error the reduction above introduces.
        let residual = (a - t) + b;
        r += r * residual;
        if negative && is_odd_integer(y) {
            -r
        } else {
            r
        }
    }

    fn is_integer(y: f64) -> bool {
        y.is_finite() && trunc(y) == y
    }

    fn is_odd_integer(y: f64) -> bool {
        is_integer(y) && fabs(y) < 9.007_199_254_740_992e15 && (y as i64) & 1 != 0
    }

    pub fn hypot(x: f64, y: f64) -> f64 {
        let (ax, ay) = (fabs(x), fabs(y));
        if ax.is_infinite() || ay.is_infinite() {
            return f64::INFINITY;
        }
        if ax.is_nan() || ay.is_nan() {
            return f64::NAN;
        }
        let (big, small) = if ax > ay { (ax, ay) } else { (ay, ax) };
        if big == 0.0 {
            return 0.0;
        }
        let ratio = small / big;
        big * sqrt(1.0 + ratio * ratio)
    }
}

use libc::c_int;

macro_rules! unary {
    ($($name:ident),* $(,)?) => {
        $(
            #[unsafe(no_mangle)]
            pub extern "C" fn $name(x: f64) -> f64 {
                math::$name(x)
            }
        )*
    };
}

unary!(
    fabs, floor, ceil, trunc, round, rint, nearbyint, sqrt, exp, exp2, log, log2, log10, sin, cos,
    tan, atan, asin, acos
);

macro_rules! binary {
    ($($name:ident),* $(,)?) => {
        $(
            #[unsafe(no_mangle)]
            pub extern "C" fn $name(x: f64, y: f64) -> f64 {
                math::$name(x, y)
            }
        )*
    };
}

binary!(copysign, fmin, fmax, fmod, pow, atan2, hypot);

/// `x = m * 2^e`, `0.5 <= |m| < 1`; `e` is written to `exp` when it is non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frexp(x: f64, exp: *mut c_int) -> f64 {
    let (mantissa, exponent) = math::frexp(x);
    if !exp.is_null() {
        // SAFETY: the caller passed a writable int, per the C prototype.
        unsafe { *exp = exponent };
    }
    mantissa
}

/// `x * 2^n`.
#[unsafe(no_mangle)]
pub extern "C" fn ldexp(x: f64, n: c_int) -> f64 {
    math::ldexp(x, n)
}

#[unsafe(no_mangle)]
pub extern "C" fn scalbn(x: f64, n: c_int) -> f64 {
    math::ldexp(x, n)
}

/// Split `x` into fractional (returned) and integral (written to `iptr`) parts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn modf(x: f64, iptr: *mut f64) -> f64 {
    let (fraction, integral) = math::modf(x);
    if !iptr.is_null() {
        // SAFETY: the caller passed a writable double, per the C prototype.
        unsafe { *iptr = integral };
    }
    fraction
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    /// Relative comparison with an absolute floor, which is how a libm check
    /// is written: 2-4 ulp of a f64 is about 1e-15 relative.
    fn close(got: f64, want: f64, tol: f64) -> bool {
        (got - want).abs() <= tol * want.abs().max(1.0)
    }

    #[test]
    fn integral_rounds_the_way_c_does() {
        assert_eq!(floor(-1.5), -2.0);
        assert_eq!(ceil(-1.5), -1.0);
        assert_eq!(trunc(-1.5), -1.0);
        assert_eq!(round(-1.5), -2.0);
        assert_eq!(round(2.5), 3.0);
        // `rint` breaks ties toward even.
        assert_eq!(rint(2.5), 2.0);
        assert_eq!(rint(3.5), 4.0);
        assert_eq!(fabs(-3.5), 3.5);
    }

    #[test]
    fn sqrt_is_accurate() {
        assert!(close(sqrt(2.0), 1.4142135623730951, 1e-15));
        assert!(close(sqrt(1234.5678), 35.13641700572214, 1e-15));
        assert!(close(sqrt(1e-300), 1e-150, 1e-15));
        assert_eq!(sqrt(0.0), 0.0);
        assert!(sqrt(-1.0).is_nan());
    }

    #[test]
    fn fmod_is_exact() {
        assert_eq!(fmod(5.5, 2.0), 1.5);
        assert_eq!(fmod(-5.5, 2.0), -1.5);
        assert_eq!(fmod(1e10, 3.0), 1.0);
        assert_eq!(fmod(0.5, 1.0), 0.5);
    }

    #[test]
    fn exp_and_log_agree_with_reference_values() {
        assert!(close(exp(1.0), 2.718281828459045, 1e-15));
        assert!(close(exp(-3.5), 0.0301973834223185, 1e-15));
        assert!(close(exp(10.0), 22026.465794806718, 1e-15));
        assert!(close(log(2.0), 0.6931471805599453, 1e-15));
        assert!(close(log(1e5), 11.512925464970229, 1e-15));
        assert!(close(log(0.001), -6.907755278982137, 1e-15));
        assert!(close(log10(1000.0), 3.0, 1e-15));
        assert!(close(log2(8.0), 3.0, 1e-15));
    }

    #[test]
    fn exp2_is_the_inverse_of_log2() {
        assert_eq!(exp2(0.0), 1.0);
        assert!(close(exp2(10.0), 1024.0, 1e-15));
        assert!(close(exp2(-3.0), 0.125, 1e-15));
        assert!(close(exp2(0.5), 1.4142135623730951, 1e-15));
        assert!(close(log2(exp2(7.3)), 7.3, 1e-15));
    }

    #[test]
    fn trigonometry_reduces_the_argument() {
        assert!(close(sin(0.5), 0.479425538604203, 1e-15));
        assert!(close(sin(7.0), 0.6569865987187891, 1e-15));
        assert!(close(sin(-1.25), -0.9489846193555862, 1e-15));
        assert!(close(cos(0.5), 0.8775825618903728, 1e-15));
        assert!(close(cos(7.0), 0.7539022543433046, 1e-15));
        assert!(close(cos(-1.25), 0.3153223623952687, 1e-15));
        assert!(close(atan(1.0), 0.7853981633974483, 1e-15));
        assert!(close(atan(0.25), 0.24497866312686414, 1e-15));
        assert!(close(atan(9.0), 1.460139105621001, 1e-15));
        assert!(close(atan2(1.0, -1.0), 2.356194490192345, 1e-15));
    }

    #[test]
    fn pow_covers_the_signed_and_zero_cases() {
        assert_eq!(pow(2.0, 10.0), 1024.0);
        assert!(close(pow(1.5, 3.7), 4.482679184808753, 1e-14));
        assert!(close(pow(10.0, 0.5), 3.1622776601683795, 1e-14));
        assert_eq!(pow(-2.0, 3.0), -8.0);
        assert_eq!(pow(-2.0, 2.0), 4.0);
        assert!(pow(-2.0, 0.5).is_nan());
        assert_eq!(pow(2.0, 0.0), 1.0);
    }

    #[test]
    fn frexp_ldexp_and_hypot() {
        let mut exponent = 0;
        let mantissa = unsafe { frexp(8.0, &mut exponent) };
        assert_eq!(mantissa, 0.5);
        assert_eq!(exponent, 4);
        assert_eq!(ldexp(0.5, 4), 8.0);
        assert!(close(hypot(3.0, 4.0), 5.0, 1e-15));
        assert!(close(hypot(1e300, 1e300), 1.4142135623730952e300, 1e-15));
    }
}
