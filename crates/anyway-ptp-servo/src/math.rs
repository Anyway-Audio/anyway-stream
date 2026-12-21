// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The few floating-point functions the servos and the simulator need,
//! written here so that the crate builds without the standard library and
//! gives the same bits on every system: the platform's `ln` and `exp` differ
//! in their last bit between C libraries, which would make the simulated
//! figures in `RESULTS.md` differ between Linux, macOS and Windows.
//!
//! Only `+ - * /` and integer conversions are used, which IEEE 754 defines
//! exactly. Accuracy is about 1 ulp; none of this is on a hot path.

/// The absolute value.
#[inline]
pub fn abs(x: f64) -> f64 {
    f64::from_bits(x.to_bits() & !(1u64 << 63))
}

/// The square root (Newton's method from a bit-level first guess). Zero
/// for zero and for negative or NaN input: every caller takes the root of a
/// variance, where a negative value is rounding below zero.
pub fn sqrt(x: f64) -> f64 {
    if x.is_nan() || x <= 0.0 {
        return 0.0;
    }
    if x == f64::INFINITY {
        return x;
    }
    // Halving the exponent through the bits gives a guess within about 4 %.
    let mut y = f64::from_bits(0x1FF7_A3BE_A91D_9B1B_u64.wrapping_add(x.to_bits() >> 1));
    for _ in 0..6 {
        y = 0.5 * (y + x / y);
    }
    y
}

const LN2_HI: f64 = 6.931_471_803_691_238e-1;
const LN2_LO: f64 = 1.908_214_929_270_587_7e-10;
const LN2: f64 = core::f64::consts::LN_2;

/// The natural logarithm. NaN for negative input, minus infinity for zero.
pub fn ln(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x == f64::INFINITY {
        return x;
    }
    let mut x = x;
    let mut e: i64 = 0;
    // Subnormals: scale up first.
    if x < f64::MIN_POSITIVE {
        x *= 18_014_398_509_481_984.0; // 2^54
        e -= 54;
    }
    let bits = x.to_bits();
    e += ((bits >> 52) & 0x7ff) as i64 - 1023;
    let mut m = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | 0x3ff0_0000_0000_0000);
    // m in [1, 2): bring it into [sqrt(1/2), sqrt(2)) so the series is short.
    if m > core::f64::consts::SQRT_2 {
        m *= 0.5;
        e += 1;
    }
    let s = (m - 1.0) / (m + 1.0);
    let s2 = s * s;
    // 2 atanh(s) = 2 (s + s^3/3 + s^5/5 + ...), |s| < 0.172.
    let mut term = s;
    let mut sum = 0.0;
    let mut k = 1.0;
    while k < 26.0 {
        sum += term / k;
        term *= s2;
        k += 2.0;
    }
    let ef = e as f64;
    ef * LN2_HI + (2.0 * sum + ef * LN2_LO)
}

/// e to the power `x`.
pub fn exp(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x > 709.78 {
        return f64::INFINITY;
    }
    if x < -745.2 {
        return 0.0;
    }
    let kf = x / LN2;
    let k = if kf >= 0.0 {
        (kf + 0.5) as i64
    } else {
        (kf - 0.5) as i64
    };
    let r = (x - k as f64 * LN2_HI) - k as f64 * LN2_LO;
    // Taylor series to r^16 / 16!, |r| <= 0.35.
    let mut term = 1.0;
    let mut sum = 1.0;
    let mut n = 1.0;
    while n < 17.0 {
        term *= r / n;
        sum += term;
        n += 1.0;
    }
    scale2(sum, k)
}

/// `x * 2^k`, by steps that stay in range.
fn scale2(mut x: f64, mut k: i64) -> f64 {
    while k > 1000 {
        x *= f64::from_bits(((1000 + 1023) as u64) << 52);
        k -= 1000;
    }
    while k < -1000 {
        x *= f64::from_bits(((-1000 + 1023) as u64) << 52);
        k += 1000;
    }
    x * f64::from_bits(((k + 1023) as u64) << 52)
}

/// `x` to the power `y`, for `x > 0`; 0 for `x == 0` and `y > 0`.
pub fn powf(x: f64, y: f64) -> f64 {
    if y == 0.0 {
        return 1.0;
    }
    if x == 0.0 {
        return if y > 0.0 { 0.0 } else { f64::INFINITY };
    }
    exp(y * ln(x))
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, rel: f64) -> bool {
        (a - b).abs() <= rel * b.abs().max(1e-300)
    }

    #[test]
    fn agree_with_the_standard_library() {
        let mut x = 1e-300;
        while x < 1e300 {
            assert!(close(sqrt(x), x.sqrt(), 4e-16), "sqrt {x}");
            assert!(
                close(ln(x), x.ln(), 4e-16) || (ln(x) - x.ln()).abs() < 1e-15,
                "ln {x}"
            );
            x *= 1.37;
        }
        let mut y = -700.0;
        while y < 700.0 {
            assert!(close(exp(y), y.exp(), 2e-15), "exp {y}");
            y += 0.913;
        }
        assert!(close(powf(0.125, -0.3), 0.125f64.powf(-0.3), 1e-15));
        assert!(close(powf(0.125, 0.4), 0.125f64.powf(0.4), 1e-15));
        assert_eq!(sqrt(-1.0), 0.0);
        assert_eq!(abs(-2.5), 2.5);
    }
}
