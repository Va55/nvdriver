//! IEEE binary32 (`f32`) arithmetic with integers, because the kernel cannot use the FPU.
//!
//! NVIDIA's HDMI FRL capacity and its VFE voltage/frequency curves are calculated in this format.
//! Rounding only the final result changes which side of a whole number some of them land on.
use core::cmp::Ordering;
use core::ops::{Add, Div, Mul, Sub};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Scalar(u32);

const SIGN: u32 = 1 << 31;
const HIDDEN: u32 = 1 << 23;
const INF: u32 = 255 << 23;
const NAN: Scalar = Scalar(0x7fc0_0000);

impl Scalar {
    pub(crate) const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// Neither infinite nor NaN.
    pub(crate) fn is_finite(self) -> bool {
        self.magnitude() < INF
    }

    pub(crate) fn abs(self) -> Self {
        Self(self.magnitude())
    }

    fn magnitude(self) -> u32 {
        self.0 & !SIGN
    }

    // For a nonzero finite operand, abs(value) = significand * 2^scale.
    fn parts(self) -> (u64, i32) {
        let exponent = (self.magnitude() >> 23) as i32;
        let fraction = self.0 & (HIDDEN - 1);
        if exponent != 0 {
            return (u64::from(fraction | HIDDEN), exponent - 150);
        }
        let shift = fraction.leading_zeros() - 8;
        (u64::from(fraction << shift), -149 - shift as i32)
    }

    // Round to nearest, breaking ties towards an even last bit. The carry
    // out of bit 23 increments the exponent, including at the normal boundary.
    fn rounded(sign: u32, value: u64, scale: i32) -> Self {
        if value == 0 {
            return Self(sign);
        }
        let high = 63 - value.leading_zeros() as i32;
        let exponent = (scale + high + 127).max(1);
        if exponent >= 255 {
            return Self(sign | INF);
        }
        let shift = exponent - 150 - scale;
        let mantissa = if shift <= 0 {
            value << -shift
        } else if shift >= 64 {
            0
        } else {
            let top = value >> shift;
            let lost = value - (top << shift);
            let half = 1u64 << (shift - 1);
            top + u64::from(lost > half || (lost == half && top & 1 == 1))
        };
        Self(sign | ((((exponent - 1) as u32) << 23) + mantissa as u32))
    }

    // _nv026932rm returns a saturated signed integer. Keep the bit
    // pattern for RM's word-sized arithmetic and signed comparisons.
    fn integer(self, upward: bool) -> i32 {
        if self.magnitude() == 0 {
            return 0;
        }
        let negative = self.0 & SIGN != 0;
        if self.magnitude() >= 158 << 23 {
            return if negative && self.magnitude() <= INF {
                i32::MIN
            } else {
                i32::MAX
            };
        }
        let (m, s) = self.parts();
        let whole = if s >= 0 {
            (m << s) as i32
        } else {
            let shift = (-s).min(24);
            let n = m >> shift;
            n as i32 + i32::from(upward != negative && (n << shift) != m)
        };
        if negative {
            -whole
        } else {
            whole
        }
    }

    pub(crate) fn floor(self) -> i32 {
        self.integer(false)
    }
    pub(crate) fn ceil(self) -> i32 {
        self.integer(true)
    }
    /// The whole part: rounds towards zero.
    pub(crate) fn trunc(self) -> i32 {
        self.integer(self.0 & SIGN != 0)
    }
}

impl From<u32> for Scalar {
    fn from(value: u32) -> Self {
        Self::rounded(0, u64::from(value), 0)
    }
}

impl From<i64> for Scalar {
    fn from(value: i64) -> Self {
        Self::rounded(u32::from(value < 0) << 31, value.unsigned_abs(), 0)
    }
}

impl PartialEq for Scalar {
    fn eq(&self, other: &Self) -> bool {
        self.magnitude() <= INF
            && (self.0 == other.0 || (self.magnitude() | other.magnitude()) == 0)
    }
}
impl PartialOrd for Scalar {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if self.magnitude() > INF || other.magnitude() > INF {
            return None;
        }
        let key = |v: Self| {
            if v.0 & SIGN != 0 {
                -(v.magnitude() as i32)
            } else {
                v.0 as i32
            }
        };
        Some(key(*self).cmp(&key(*other)))
    }
}

impl Add for Scalar {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        let (a, b) = if self.magnitude() < rhs.magnitude() {
            (rhs, self)
        } else {
            (self, rhs)
        };
        let same_sign = (a.0 ^ b.0) & SIGN == 0;
        if a.magnitude() > INF || (!same_sign && b.magnitude() == INF) {
            return NAN;
        }
        if !same_sign && a.magnitude() == b.magnitude() {
            return Self(0);
        }
        if b.magnitude() == 0 || a.magnitude() == INF {
            return a;
        }
        let (x, s) = a.parts();
        let (y, t) = b.parts();
        // Beyond 25 places b cannot reach the nearest rounding midpoint,
        // even immediately below a power of two.
        if s - t > 25 {
            return a;
        }
        let aligned = x << (s - t);
        Self::rounded(
            a.0 & SIGN,
            if same_sign { aligned + y } else { aligned - y },
            t,
        )
    }
}

impl Sub for Scalar {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        self + Self(rhs.0 ^ SIGN)
    }
}

impl Mul for Scalar {
    type Output = Self;
    fn mul(self, rhs: Self) -> Self {
        let sign = (self.0 ^ rhs.0) & SIGN;
        let a = self.magnitude();
        let b = rhs.magnitude();
        if a >= INF || b >= INF {
            return if a > INF || b > INF || a == 0 || b == 0 {
                NAN
            } else {
                Self(sign | INF)
            };
        }
        if a == 0 || b == 0 {
            return Self(sign);
        }
        let (x, s) = self.parts();
        let (y, t) = rhs.parts();
        Self::rounded(sign, x * y, s + t)
    }
}

impl Div for Scalar {
    type Output = Self;
    fn div(self, rhs: Self) -> Self {
        let sign = (self.0 ^ rhs.0) & SIGN;
        let a = self.magnitude();
        let b = rhs.magnitude();
        if a > INF || b > INF || (a == b && (a == 0 || a == INF)) {
            return NAN;
        }
        if b == 0 || a == INF {
            return Self(sign | INF);
        }
        if a == 0 || b == INF {
            return Self(sign);
        }
        let (x, s) = self.parts();
        let (y, t) = rhs.parts();
        let numerator = x << 32;
        // Both significands have 24 bits. Keep extra quotient bits and
        // fold any nonzero remainder into the sticky bit.
        let q = numerator / y;
        Self::rounded(sign, q | u64::from(q * y != numerator), s - t - 32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_rounding_is_directed_and_saturating() {
        for (f, down, up, cut) in [
            (-1.0f32, -1, -1, -1),
            (-1.125, -2, -1, -1),
            (-0.25, -1, 0, 0),
            (0.25, 0, 1, 0),
            (1.125, 1, 2, 1),
            (f32::NEG_INFINITY, i32::MIN, i32::MIN, i32::MIN),
            (f32::INFINITY, i32::MAX, i32::MAX, i32::MAX),
            (f32::NAN, i32::MAX, i32::MAX, i32::MAX),
        ] {
            let v = Scalar(f.to_bits());
            assert_eq!((v.floor(), v.ceil(), v.trunc()), (down, up, cut));
        }
    }

    #[test]
    fn host_binary32_matches_even_on_ties_underflow_and_zero_divisors() {
        let cases = [
            0.0f32,
            -0.0,
            0.25,
            1.0,
            -1.0,
            3.0,
            999700.0,
            16_777_216.0,
            f32::from_bits(1),
            f32::MIN_POSITIVE,
            f32::MAX,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
        ];
        for a in cases {
            for b in cases {
                let x = Scalar(a.to_bits());
                let y = Scalar(b.to_bits());
                for (got, want) in [
                    (x + y, a + b),
                    (x - y, a - b),
                    (x * y, a * b),
                    (x / y, a / b),
                ] {
                    if want.is_nan() {
                        assert!(f32::from_bits(got.0).is_nan());
                    } else {
                        assert_eq!(got.0, want.to_bits(), "{a} and {b}");
                    }
                }
                assert_eq!(x.partial_cmp(&y), a.partial_cmp(&b));
            }
        }
        for n in [0, 1, 16_777_217, 16_777_219, u32::MAX] {
            assert_eq!(Scalar::from(n).0, (n as f32).to_bits());
        }
        for n in [0, -1, 16_777_217, -16_777_219, i64::MAX, i64::MIN] {
            assert_eq!(Scalar::from(n).0, (n as f32).to_bits());
        }
    }
}
