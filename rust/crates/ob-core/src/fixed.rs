//! Fixed-point prices, quantities and notionals: plain integers whose unit is set by the
//! instrument's [`InstrumentSpec`](crate::InstrumentSpec).
//!
//! At 1 price decimal, `50000.1` is stored as `500001`; at 3 quantity decimals, `1.234`
//! as `1234`. A comparison is one integer compare, and nothing allocates. Text
//! conversion needs the scale, so it lives on `InstrumentSpec`; `Debug` shows the raw
//! integer. Values carry no instrument: never mix values of different instruments.

use core::ops::{Add, AddAssign, Sub, SubAssign};

/// A price, in the instrument's price units. Signed, so price differences can be
/// negative.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Debug)]
pub struct Px(i64);

/// A quantity, in the instrument's quantity units. Never negative.
///
/// Signed storage, so a bug shows up as an impossible negative value rather than a
/// plausible huge one; the constructors and checked arithmetic keep it non-negative.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Debug)]
pub struct Qty(i64);

/// Price × quantity, with the decimals of both. `i128` holds any product of two `i64`s.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Debug)]
pub struct Notional(i128);

// The wrappers must cost exactly as much as the integers.
const _: () = assert!(size_of::<Px>() == 8 && size_of::<Option<Px>>() == 16);
const _: () = assert!(size_of::<Qty>() == 8 && size_of::<Notional>() == 16);

impl Px {
    /// The price 0.
    pub const ZERO: Px = Px(0);

    /// A price from its raw value.
    #[inline]
    pub const fn from_raw(raw: i64) -> Px {
        Px(raw)
    }

    /// The raw value.
    #[inline]
    pub const fn raw(self) -> i64 {
        self.0
    }

    /// The exact notional of `qty` at this price (cannot overflow).
    #[inline]
    pub const fn notional(self, qty: Qty) -> Notional {
        Notional(self.0 as i128 * qty.0 as i128)
    }
}

impl Qty {
    /// The quantity 0.
    pub const ZERO: Qty = Qty(0);

    /// The largest quantity.
    pub const MAX: Qty = Qty(i64::MAX);

    /// A quantity from its raw value; `None` if negative (always a bug or bad data).
    #[inline]
    pub const fn from_raw(raw: i64) -> Option<Qty> {
        if raw < 0 { None } else { Some(Qty(raw)) }
    }

    /// The raw value.
    #[inline]
    pub const fn raw(self) -> i64 {
        self.0
    }

    /// `true` for zero.
    #[inline]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// `self + rhs`, or `None` on overflow.
    #[inline]
    pub const fn checked_add(self, rhs: Qty) -> Option<Qty> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Qty(v)),
            None => None,
        }
    }

    /// `self - rhs`, or `None` if the result would be negative.
    #[inline]
    pub const fn checked_sub(self, rhs: Qty) -> Option<Qty> {
        // Both are non-negative, so this cannot overflow.
        Qty::from_raw(self.0 - rhs.0)
    }
}

/// Checked in every build, not only in debug: overflow is a bug, so it panics rather
/// than produce a wrong quantity.
impl Add for Qty {
    type Output = Qty;
    #[inline]
    fn add(self, rhs: Qty) -> Qty {
        match self.checked_add(rhs) {
            Some(q) => q,
            None => arithmetic_bug("Qty overflow"),
        }
    }
}

impl AddAssign for Qty {
    #[inline]
    fn add_assign(&mut self, rhs: Qty) {
        *self = *self + rhs;
    }
}

/// Checked in every build: going below zero is a bug and panics. Use
/// [`Qty::checked_sub`] where it can legitimately happen.
impl Sub for Qty {
    type Output = Qty;
    #[inline]
    fn sub(self, rhs: Qty) -> Qty {
        match self.checked_sub(rhs) {
            Some(q) => q,
            None => arithmetic_bug("Qty underflow"),
        }
    }
}

impl SubAssign for Qty {
    #[inline]
    fn sub_assign(&mut self, rhs: Qty) {
        *self = *self - rhs;
    }
}

impl Notional {
    /// A notional from its raw value.
    #[inline]
    pub const fn from_raw(raw: i128) -> Notional {
        Notional(raw)
    }

    /// The raw value.
    #[inline]
    pub const fn raw(self) -> i128 {
        self.0
    }

    /// `self + rhs`, or `None` on overflow.
    #[inline]
    pub const fn checked_add(self, rhs: Notional) -> Option<Notional> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Notional(v)),
            None => None,
        }
    }
}

/// Checked in every build, like [`Qty`]'s.
impl Add for Notional {
    type Output = Notional;
    #[inline]
    fn add(self, rhs: Notional) -> Notional {
        match self.checked_add(rhs) {
            Some(n) => n,
            None => arithmetic_bug("Notional overflow"),
        }
    }
}

impl AddAssign for Notional {
    #[inline]
    fn add_assign(&mut self, rhs: Notional) {
        *self = *self + rhs;
    }
}

/// The panic for a broken arithmetic invariant. Cold and out of line, so the normal path
/// keeps only a compare and a branch that is always predicted.
#[cold]
#[inline(never)]
#[track_caller]
fn arithmetic_bug(what: &'static str) -> ! {
    panic!("{what}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(raw: i64) -> Qty {
        Qty::from_raw(raw).unwrap_or_else(|| panic!("negative test quantity {raw}"))
    }

    #[test]
    fn raw_values_round_trip() {
        assert_eq!(Px::from_raw(-7).raw(), -7);
        assert_eq!(Px::ZERO.raw(), 0);
        assert_eq!(q(1234).raw(), 1234);
        assert_eq!(Qty::MAX.raw(), i64::MAX);
        assert_eq!(Notional::from_raw(i128::MIN).raw(), i128::MIN);
        assert_eq!(Px::default(), Px::ZERO);
        assert_eq!(Qty::default(), Qty::ZERO);
    }

    #[test]
    fn quantities_cannot_be_negative() {
        assert_eq!(Qty::from_raw(-1), None);
        assert_eq!(Qty::from_raw(0), Some(Qty::ZERO));
        assert!(Qty::ZERO.is_zero() && !q(1).is_zero());
        assert_eq!(q(1).checked_sub(q(2)), None);
        assert_eq!(q(2000).checked_sub(q(500)), Some(q(1500)));
        assert_eq!(q(5).checked_sub(q(5)), Some(Qty::ZERO));
        assert_eq!(q(1).checked_add(Qty::MAX), None);
        assert_eq!(q(0).checked_add(Qty::MAX), Some(Qty::MAX));
    }

    #[test]
    fn arithmetic_operators_give_exact_results() {
        let mut x = q(1000) + q(234);
        assert_eq!(x, q(1234));
        x -= q(234);
        assert_eq!(x, q(1000));
        x += q(1);
        assert_eq!(x - q(1001), Qty::ZERO);

        let mut n = Notional::from_raw(-5) + Notional::from_raw(7);
        assert_eq!(n, Notional::from_raw(2));
        n += Notional::from_raw(i128::MAX - 2);
        assert_eq!(n.raw(), i128::MAX);
        assert_eq!(n.checked_add(Notional::from_raw(1)), None);
        assert_eq!(
            n.checked_add(Notional::from_raw(-1)),
            Some(Notional::from_raw(i128::MAX - 1))
        );
    }

    // These also run under `cargo test --release`: the checks are not debug-only.
    #[test]
    #[should_panic(expected = "Qty overflow")]
    fn qty_add_overflow_panics_in_every_build() {
        let _ = Qty::MAX + q(1);
    }

    #[test]
    #[should_panic(expected = "Qty overflow")]
    fn qty_add_assign_overflow_panics_in_every_build() {
        let mut x = Qty::MAX;
        x += q(1);
    }

    #[test]
    #[should_panic(expected = "Qty underflow")]
    fn qty_sub_below_zero_panics_in_every_build() {
        let _ = q(1) - q(2);
    }

    #[test]
    #[should_panic(expected = "Qty underflow")]
    fn qty_sub_assign_below_zero_panics_in_every_build() {
        let mut x = q(1);
        x -= q(2);
    }

    #[test]
    #[should_panic(expected = "Notional overflow")]
    fn notional_add_overflow_panics_in_every_build() {
        let _ = Notional::from_raw(i128::MAX) + Notional::from_raw(1);
    }

    #[test]
    #[should_panic(expected = "Notional overflow")]
    fn notional_add_assign_overflow_panics_in_every_build() {
        let mut n = Notional::from_raw(i128::MIN);
        n += Notional::from_raw(-1);
    }

    #[test]
    fn ordering_matches_numeric_order() {
        assert!(Px::from_raw(500_001) > Px::from_raw(500_000));
        assert!(Px::from_raw(-1) < Px::ZERO);
        assert!(q(1) < q(10));
        assert!(Notional::from_raw(-1) < Notional::from_raw(0));
    }

    #[test]
    fn notional_is_exact_at_the_extremes() {
        assert_eq!(Px::from_raw(50_001).notional(q(1234)).raw(), 61_701_234);
        assert_eq!(Px::from_raw(-3).notional(q(4)).raw(), -12);
        let max = Px::from_raw(i64::MAX).notional(Qty::MAX);
        assert_eq!(max.raw(), i128::from(i64::MAX) * i128::from(i64::MAX));
        let min = Px::from_raw(i64::MIN).notional(Qty::MAX);
        assert_eq!(min.raw(), i128::from(i64::MIN) * i128::from(i64::MAX));
    }
}
