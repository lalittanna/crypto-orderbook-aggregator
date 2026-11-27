//! "Is `n` a multiple of `d`?" without a division instruction.
//!
//! With `d` known only at run time, `n % d` needs a hardware divide, which takes tens of
//! cycles. Compilers avoid it for constant divisors with the method below; this
//! precomputes the same constants once per divisor (a tick or a lot).
//!
//! The method (Granlund & Montgomery 1994; Hacker's Delight section 10-17; Lemire et al. 2019):
//! write `d = odd · 2^k`, and let `inv` be the inverse of `odd` modulo 2^64
//! (`odd · inv ≡ 1`). Then `n` is a multiple of `d` exactly when
//! `rotate_right(n · inv, k) <= u64::MAX / d` (wrapping multiply): one multiply, one
//! rotate, one compare.

/// A precomputed divisibility test for a fixed positive divisor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Divisor {
    inv: u64,
    shift: u32,
    limit: u64,
}

impl Divisor {
    /// The test for `d`.
    ///
    /// # Panics
    /// If `d` is 0 (callers check first).
    pub(crate) const fn new(d: u64) -> Divisor {
        assert!(d != 0, "divisor must be non-zero");
        let shift = d.trailing_zeros();
        let odd = d >> shift;
        // Newton's iteration: `odd` is its own inverse modulo 8 (3 correct bits), and each
        // step doubles the correct bits: 3 → 6 → 12 → 24 → 48 → 96 ≥ 64.
        let mut inv = odd;
        let mut i = 0;
        while i < 5 {
            inv = inv.wrapping_mul(2_u64.wrapping_sub(odd.wrapping_mul(inv)));
            i += 1;
        }
        Divisor {
            inv,
            shift,
            limit: u64::MAX / d,
        }
    }

    /// `n / d` by a shift and a multiply, for an `n` that **is** a multiple (check with
    /// [`Divisor::divides`] first). Otherwise the result is meaningless, but never a panic.
    #[inline]
    pub(crate) const fn exact_quotient(&self, n: i64) -> i64 {
        let q = (n.unsigned_abs() >> self.shift)
            .wrapping_mul(self.inv)
            .cast_signed();
        if n < 0 { q.wrapping_neg() } else { q }
    }

    /// `true` if `n` is a multiple of the divisor (sign doesn't matter).
    #[inline]
    pub(crate) const fn divides(&self, n: i64) -> bool {
        n.unsigned_abs()
            .wrapping_mul(self.inv)
            .rotate_right(self.shift)
            <= self.limit
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_wrap)]
mod tests {
    use super::*;

    #[test]
    fn the_odd_part_is_inverted_and_the_power_of_two_split_off() {
        for d in [
            1_u64,
            3,
            5,
            7,
            9,
            25,
            125,
            999_999_999_999_999_999,
            u64::MAX,
            2,
            10,
            1024,
            3 << 40,
            1 << 63,
        ] {
            let div = Divisor::new(d);
            assert_eq!(div.shift, d.trailing_zeros(), "d = {d}");
            assert_eq!((d >> div.shift).wrapping_mul(div.inv), 1, "d = {d}");
            assert_eq!(div.limit, u64::MAX / d, "d = {d}");
        }
    }

    #[test]
    #[should_panic(expected = "divisor must be non-zero")]
    fn a_zero_divisor_is_refused() {
        let _ = Divisor::new(0);
    }

    #[test]
    fn exact_quotient_matches_division_for_multiples() {
        for d in [1_u64, 2, 3, 5, 10, 25, 64, 125, 1000, 999_983, 3 << 40] {
            let div = Divisor::new(d);
            let d = d.cast_signed();
            for k in [-1_000_000_i64, -7, -1, 0, 1, 2, 7, 600_000, 1_000_000_007] {
                if let Some(n) = k.checked_mul(d) {
                    assert_eq!(div.exact_quotient(n), k, "{n} / {d}");
                }
            }
        }
        // The extremes of i64: the most negative value and the largest divisors.
        for k in [0_u32, 1, 10, 62] {
            let d = 1_i64 << k;
            assert_eq!(Divisor::new(1 << k).exact_quotient(i64::MIN), i64::MIN / d);
        }
        let max = Divisor::new(i64::MAX.cast_unsigned());
        assert_eq!(max.exact_quotient(i64::MAX), 1);
        assert_eq!(max.exact_quotient(-i64::MAX), -1);
    }

    #[test]
    fn matches_the_remainder_operator() {
        // Miri interprets ~100× slower than native: same coverage of shapes, fewer values.
        let max = if cfg!(miri) { 20 } else { 300 };
        let mut divisors: Vec<u64> = (1..=max).collect();
        divisors.extend([1_000, 1024, 5_000, 10_u64.pow(18), 3 << 40, i64::MAX as u64]);
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        for &d in &divisors {
            let div = Divisor::new(d);
            let check = |n: i64| {
                assert_eq!(
                    div.divides(n),
                    n.unsigned_abs().is_multiple_of(d),
                    "n = {n}, d = {d}"
                );
            };
            let span: i64 = if cfg!(miri) { 50 } else { 2_000 };
            for n in -span..=span {
                check(n);
            }
            for edge in [i64::MAX, i64::MIN, i64::MAX - 1, i64::MIN + 1] {
                check(edge);
            }
            for _ in 0..(if cfg!(miri) { 20 } else { 2_000 }) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                check(x as i64);
                if let Some(m) = (x % 1_000).checked_mul(d) {
                    check(m as i64); // exact multiples
                    check(m.wrapping_add(1) as i64); // just past a multiple
                }
            }
        }
    }
}
