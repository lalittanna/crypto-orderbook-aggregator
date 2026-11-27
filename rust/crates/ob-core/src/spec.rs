//! Per-instrument scale, tick and lot checks, and decimal text in and out.
//!
//! An [`InstrumentSpec`] says what one raw unit of a [`Px`] or [`Qty`] means, and the
//! smallest valid price step (tick) and quantity step (lot).
//!
//! ```
//! use ob_core::InstrumentSpec;
//! // Tick 0.1, lot 0.001.
//! let btc = InstrumentSpec::from_steps("0.1", "0.001").unwrap();
//! let px = btc.parse_px("50000.1").unwrap();
//! assert_eq!(px.raw(), 500_001);
//! assert_eq!(btc.fmt_px(px).to_string(), "50000.1");
//! ```
//!
//! **Several venues, one instrument.** Raw values are only comparable at the same scale:
//! build each venue's spec with [`InstrumentSpec::from_steps`], then move all of them to
//! the largest decimals with [`InstrumentSpec::rescaled`]. Each venue's own tick and lot
//! are still checked.

use core::fmt;

use crate::divisor::Divisor;
use crate::{Notional, Px, Qty};

/// The most decimal places a spec may use (10^18 is the largest power of ten in `i64`).
pub const MAX_DECIMALS: u8 = 18;

/// `POW10[n] = 10^n` for every allowed decimals value.
const POW10: [i64; MAX_DECIMALS as usize + 1] = {
    let mut table = [1_i64; MAX_DECIMALS as usize + 1];
    let mut i = 1;
    while i < table.len() {
        table[i] = table[i - 1] * 10;
        i += 1;
    }
    table
};

/// Scale and step sizes for one instrument (on one venue, or shared across venues).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct InstrumentSpec {
    px_decimals: u8,
    qty_decimals: u8,
    tick: i64,
    lot: i64,
    // Precomputed multiple-of tests: validation needs no division.
    tick_div: Divisor,
    lot_div: Divisor,
}

impl InstrumentSpec {
    /// A spec from decimals and positive raw steps at those decimals. `new(1, 3, 1, 1)`:
    /// prices in units of 0.1, quantities in units of 0.001, and every unit a valid step.
    pub const fn new(
        px_decimals: u8,
        qty_decimals: u8,
        tick: i64,
        lot: i64,
    ) -> Result<InstrumentSpec, SpecError> {
        if px_decimals > MAX_DECIMALS || qty_decimals > MAX_DECIMALS {
            return Err(SpecError::TooManyDecimals);
        }
        if tick <= 0 || lot <= 0 {
            return Err(SpecError::NonPositiveStep);
        }
        Ok(InstrumentSpec {
            px_decimals,
            qty_decimals,
            tick,
            lot,
            tick_div: Divisor::new(tick.unsigned_abs()),
            lot_div: Divisor::new(lot.unsigned_abs()),
        })
    }

    /// A spec from the steps as decimal text (`"0.10"`, `"0.001"`). The decimals are the
    /// steps' own, ignoring trailing zeros: the coarsest exact scale, so the most range.
    pub fn from_steps(tick: &str, lot: &str) -> Result<InstrumentSpec, SpecError> {
        let px_decimals = significant_decimals(tick.as_bytes())?;
        let qty_decimals = significant_decimals(lot.as_bytes())?;
        let tick_raw = parse_decimal(tick.as_bytes(), px_decimals).map_err(SpecError::BadStep)?;
        let lot_raw = parse_decimal(lot.as_bytes(), qty_decimals).map_err(SpecError::BadStep)?;
        InstrumentSpec::new(px_decimals, qty_decimals, tick_raw, lot_raw)
    }

    /// The same spec at finer decimals, to share a scale with another venue. Steps convert
    /// exactly; fewer decimals are refused ([`SpecError::CannotCoarsen`]).
    pub const fn rescaled(
        self,
        px_decimals: u8,
        qty_decimals: u8,
    ) -> Result<InstrumentSpec, SpecError> {
        if px_decimals > MAX_DECIMALS || qty_decimals > MAX_DECIMALS {
            return Err(SpecError::TooManyDecimals);
        }
        if px_decimals < self.px_decimals || qty_decimals < self.qty_decimals {
            return Err(SpecError::CannotCoarsen);
        }
        let px_factor = POW10[(px_decimals - self.px_decimals) as usize];
        let qty_factor = POW10[(qty_decimals - self.qty_decimals) as usize];
        match (
            self.tick.checked_mul(px_factor),
            self.lot.checked_mul(qty_factor),
        ) {
            (Some(tick), Some(lot)) => InstrumentSpec::new(px_decimals, qty_decimals, tick, lot),
            _ => Err(SpecError::RangeTooSmall),
        }
    }

    /// Checks that `max_px` and `max_qty` fit this scale, so a scale that could overflow
    /// is refused up front rather than when a large value arrives.
    pub fn ensure_headroom(&self, max_px: &str, max_qty: &str) -> Result<(), SpecError> {
        let fits = |text: &str, decimals| match parse_decimal(text.as_bytes(), decimals) {
            Ok(_) => Ok(()),
            Err(ParseFixedError::Overflow) => Err(SpecError::RangeTooSmall),
            Err(e) => Err(SpecError::BadStep(e)),
        };
        fits(max_px, self.px_decimals)?;
        fits(max_qty, self.qty_decimals)
    }

    /// Decimal places of a raw [`Px`].
    pub const fn px_decimals(&self) -> u8 {
        self.px_decimals
    }

    /// Decimal places of a raw [`Qty`].
    pub const fn qty_decimals(&self) -> u8 {
        self.qty_decimals
    }

    /// Decimal places of a raw [`Notional`]: price plus quantity decimals.
    pub const fn notional_decimals(&self) -> u8 {
        self.px_decimals + self.qty_decimals
    }

    /// The smallest price step, as a raw [`Px`].
    pub const fn tick(&self) -> Px {
        Px::from_raw(self.tick)
    }

    /// Parses text into a [`Px`] exactly ([`parse_decimal`]) and checks the tick.
    pub fn parse_px(&self, text: impl AsRef<[u8]>) -> Result<Px, ParseFixedError> {
        self.px_from_raw(parse_decimal(text.as_ref(), self.px_decimals)?)
    }

    /// Parses text into a [`Qty`] and checks it is a non-negative multiple of the lot.
    /// Zero is valid: it removes a level.
    pub fn parse_qty(&self, text: impl AsRef<[u8]>) -> Result<Qty, ParseFixedError> {
        self.qty_from_raw(parse_decimal(text.as_ref(), self.qty_decimals)?)
    }

    /// Checks a raw price (at this spec's decimals) against the tick.
    #[inline]
    pub fn px_from_raw(&self, raw: i64) -> Result<Px, ParseFixedError> {
        if !self.tick_div.divides(raw) {
            return Err(ParseFixedError::OffTick);
        }
        Ok(Px::from_raw(raw))
    }

    /// Checks a raw quantity (at this spec's decimals): non-negative and a multiple of the
    /// lot.
    #[inline]
    pub fn qty_from_raw(&self, raw: i64) -> Result<Qty, ParseFixedError> {
        let qty = Qty::from_raw(raw).ok_or(ParseFixedError::Negative)?;
        if !self.lot_div.divides(raw) {
            return Err(ParseFixedError::OffLot);
        }
        Ok(qty)
    }

    /// A [`Px`] as decimal text: `spec.fmt_px(px).to_string()`.
    pub fn fmt_px(&self, px: Px) -> FixedDisplay {
        FixedDisplay {
            raw: i128::from(px.raw()),
            decimals: self.px_decimals,
        }
    }

    /// A [`Qty`] as decimal text.
    pub fn fmt_qty(&self, qty: Qty) -> FixedDisplay {
        FixedDisplay {
            raw: i128::from(qty.raw()),
            decimals: self.qty_decimals,
        }
    }

    /// A [`Notional`] as decimal text.
    pub fn fmt_notional(&self, notional: Notional) -> FixedDisplay {
        FixedDisplay {
            raw: notional.raw(),
            decimals: self.notional_decimals(),
        }
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why a decimal value was rejected. One byte and `Copy`, so it is cheap to return;
/// callers add the context.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ParseFixedError {
    /// The input was empty, or was only a sign.
    Empty,
    /// A character other than a digit, one leading `-`, or one `.`.
    InvalidChar,
    /// A `.` with no digit before or after it, such as `".5"` or `"5."`.
    MissingDigits,
    /// A non-zero digit beyond the instrument's decimals: rejected, never rounded.
    ExceedsPrecision,
    /// Too large for an `i64` at the instrument's scale.
    Overflow,
    /// A negative quantity.
    Negative,
    /// A price that is not a multiple of the instrument's tick.
    OffTick,
    /// A quantity that is not a multiple of the instrument's lot.
    OffLot,
}

/// What a [`ParseFixedError`] means for the caller.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ErrorClass {
    /// Not a number: corrupt or truncated data.
    Malformed,
    /// A number the instrument's settings can't hold: the venue changed its tick or lot,
    /// or the settings are wrong. Retrying can't fix it.
    SpecMismatch,
    /// A well-formed value that makes no sense, such as a negative quantity.
    Invalid,
}

impl ParseFixedError {
    /// The error's class, so callers can choose a policy without matching every variant.
    pub const fn class(self) -> ErrorClass {
        match self {
            Self::Empty | Self::InvalidChar | Self::MissingDigits => ErrorClass::Malformed,
            Self::ExceedsPrecision | Self::Overflow | Self::OffTick | Self::OffLot => {
                ErrorClass::SpecMismatch
            }
            Self::Negative => ErrorClass::Invalid,
        }
    }
}

impl fmt::Display for ParseFixedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ParseFixedError::Empty => "empty decimal",
            ParseFixedError::InvalidChar => "invalid character in decimal",
            ParseFixedError::MissingDigits => "decimal point without digits on both sides",
            ParseFixedError::ExceedsPrecision => "more decimal places than the instrument allows",
            ParseFixedError::Overflow => "decimal out of range for the instrument's scale",
            ParseFixedError::Negative => "negative quantity",
            ParseFixedError::OffTick => "price is not a multiple of the tick size",
            ParseFixedError::OffLot => "quantity is not a multiple of the lot size",
        })
    }
}

impl core::error::Error for ParseFixedError {}

/// Why an [`InstrumentSpec`] could not be built.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SpecError {
    /// More than [`MAX_DECIMALS`] decimal places.
    TooManyDecimals,
    /// A tick or lot of zero or less.
    NonPositiveStep,
    /// A step or limit that is not a valid decimal.
    BadStep(ParseFixedError),
    /// The scale can't hold the required values (or the rescaled steps) in an `i64`.
    RangeTooSmall,
    /// Fewer decimals were asked for, which could lose precision.
    CannotCoarsen,
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpecError::TooManyDecimals => write!(f, "more than {MAX_DECIMALS} decimal places"),
            SpecError::NonPositiveStep => f.write_str("tick and lot must be positive"),
            SpecError::BadStep(e) => write!(f, "invalid step or limit: {e}"),
            SpecError::RangeTooSmall => f.write_str("scale cannot represent the required range"),
            SpecError::CannotCoarsen => f.write_str("cannot rescale to fewer decimals"),
        }
    }
}

impl core::error::Error for SpecError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            SpecError::BadStep(e) => Some(e),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parses `[-]digits[.digits]` into a raw integer at `decimals` places, exactly:
/// `parse_decimal(b"50000.1", 1) == Ok(500001)`. Digits beyond `decimals` must be zeros;
/// nothing is rounded.
///
/// The reference implementation of the format: any other parser of it must match this
/// exactly, errors included.
///
/// # Panics
/// If `decimals > MAX_DECIMALS`: a caller bug, since every [`InstrumentSpec`] is in range.
#[track_caller]
pub fn parse_decimal(s: &[u8], decimals: u8) -> Result<i64, ParseFixedError> {
    assert!(
        decimals <= MAX_DECIMALS,
        "decimals {decimals} > {MAX_DECIMALS}"
    );
    let decimals = usize::from(decimals);
    let (negative, digits) = match s {
        [b'-', rest @ ..] => (true, rest),
        _ => (false, s),
    };
    if digits.is_empty() {
        return Err(ParseFixedError::Empty);
    }

    let (int_part, frac_part) = match digits.iter().position(|&b| b == b'.') {
        Some(dot) => (&digits[..dot], Some(&digits[dot + 1..])),
        None => (digits, None),
    };
    if int_part.is_empty() || frac_part.is_some_and(<[u8]>::is_empty) {
        return Err(ParseFixedError::MissingDigits);
    }

    let mut int_value: i64 = 0;
    for &b in int_part {
        let d = digit(b)?;
        int_value = int_value
            .checked_mul(10)
            .and_then(|v| v.checked_add(d))
            .ok_or(ParseFixedError::Overflow)?;
    }

    // Fraction digit i is worth 10^(decimals - 1 - i); digits past `decimals` must be 0.
    let mut frac_value: i64 = 0;
    for (i, &b) in frac_part.unwrap_or(&[]).iter().enumerate() {
        let d = digit(b)?;
        if i < decimals {
            frac_value += d * POW10[decimals - 1 - i];
        } else if d != 0 {
            return Err(ParseFixedError::ExceedsPrecision);
        }
    }

    let magnitude = int_value
        .checked_mul(POW10[decimals])
        .and_then(|v| v.checked_add(frac_value))
        .ok_or(ParseFixedError::Overflow)?;
    Ok(if negative { -magnitude } else { magnitude })
}

#[inline]
fn digit(b: u8) -> Result<i64, ParseFixedError> {
    if b.is_ascii_digit() {
        Ok(i64::from(b - b'0'))
    } else {
        Err(ParseFixedError::InvalidChar)
    }
}

/// Fraction digits of a step, ignoring trailing zeros: `"0.10"` → 1, `"1"` → 0.
fn significant_decimals(step: &[u8]) -> Result<u8, SpecError> {
    let frac = match step.iter().position(|&b| b == b'.') {
        Some(dot) => &step[dot + 1..],
        None => &[],
    };
    let significant = frac
        .iter()
        .rposition(|&b| b != b'0')
        .map_or(0, |last| last + 1);
    match u8::try_from(significant) {
        Ok(d) if d <= MAX_DECIMALS => Ok(d),
        _ => Err(SpecError::TooManyDecimals),
    }
}

// ---------------------------------------------------------------------------
// Display
// ---------------------------------------------------------------------------

/// A raw value and its decimals, printable with `{}`; made by [`InstrumentSpec`]'s
/// `fmt_px`, `fmt_qty` and `fmt_notional`.
#[derive(Clone, Copy, Debug)]
pub struct FixedDisplay {
    raw: i128,
    decimals: u8,
}

impl fmt::Display for FixedDisplay {
    /// Plain decimal text without trailing zeros (`500001` at 1 decimal → `"50000.1"`),
    /// built in a stack buffer; padding such as `{:>12}` is honoured.
    // `(x % 10) as u8` is 0..=9: the narrowing casts can't truncate.
    #[allow(clippy::cast_possible_truncation)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // An i128 has at most 39 digits; with a sign and a point, 41 bytes.
        let mut buf = [0u8; 48];
        let mut pos = buf.len();
        let mut push = |b: u8| {
            pos -= 1;
            buf[pos] = b;
        };

        // At most 36 decimals (a notional's), and 10^36 fits a u128.
        let scale = 10_u128.pow(u32::from(self.decimals));
        let magnitude = self.raw.unsigned_abs();
        let (mut int_part, mut frac_part) = (magnitude / scale, magnitude % scale);

        if frac_part != 0 {
            // Drop trailing zeros, then write the remaining fractional digits backwards.
            let mut width = self.decimals;
            while frac_part % 10 == 0 {
                frac_part /= 10;
                width -= 1;
            }
            for _ in 0..width {
                push(b'0' + (frac_part % 10) as u8);
                frac_part /= 10;
            }
            push(b'.');
        }
        loop {
            push(b'0' + (int_part % 10) as u8);
            int_part /= 10;
            if int_part == 0 {
                break;
            }
        }
        if self.raw < 0 {
            push(b'-');
        }

        // Only ASCII digits, '.' and '-' were written, so this can't fail.
        let text = core::str::from_utf8(&buf[pos..]).map_err(|_| fmt::Error)?;
        f.pad(text)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_wrap)]
mod tests {
    use super::*;

    fn btc() -> InstrumentSpec {
        InstrumentSpec::from_steps("0.1", "0.001").unwrap()
    }

    #[test]
    fn error_is_one_byte_and_results_stay_small() {
        assert_eq!(size_of::<ParseFixedError>(), 1);
        assert_eq!(size_of::<Result<Px, ParseFixedError>>(), 16);
    }

    #[test]
    fn steps_define_the_scale() {
        let s = btc();
        assert_eq!((s.px_decimals(), s.qty_decimals()), (1, 3));
        assert_eq!((s.tick().raw(), s.lot), (1, 1));
        // Trailing zeros in the published step don't add decimals.
        assert_eq!(InstrumentSpec::from_steps("0.10", "0.0010").unwrap(), s);
        // Whole-number steps (e.g. a contract traded in lots of 5) need no decimals.
        let s = InstrumentSpec::from_steps("5", "100").unwrap();
        assert_eq!((s.px_decimals(), s.tick().raw(), s.lot), (0, 5, 100));
    }

    #[test]
    fn parses_exchange_values_exactly() {
        let s = btc();
        assert_eq!(s.parse_px("50000.1").unwrap().raw(), 500_001);
        assert_eq!(s.parse_px(b"50000").unwrap().raw(), 500_000);
        assert_eq!(s.parse_px("007.50").unwrap().raw(), 75);
        assert_eq!(s.parse_px("-1.5").unwrap().raw(), -15);
        assert_eq!(s.parse_qty("0.001").unwrap().raw(), 1);
        assert_eq!(s.parse_qty("12.345").unwrap().raw(), 12_345);
        assert_eq!(s.parse_qty("0").unwrap(), Qty::ZERO);
    }

    #[test]
    fn equal_values_with_different_scales_are_equal() {
        // One price, however many trailing zeros it is written with.
        let s = btc();
        assert_eq!(s.parse_px("50000.0"), s.parse_px("50000.00"));
        assert_eq!(s.parse_px("50000.0"), s.parse_px("50000"));
        assert_eq!(s.parse_qty("0.000"), Ok(Qty::ZERO));
        assert_eq!(s.parse_px("-0"), Ok(Px::ZERO));
    }

    #[test]
    fn precision_beyond_the_scale_is_rejected_not_rounded() {
        let s = btc();
        assert_eq!(s.parse_px("50000.100").unwrap().raw(), 500_001); // extra zeros are fine
        assert_eq!(
            s.parse_px("50000.15"),
            Err(ParseFixedError::ExceedsPrecision)
        );
        assert_eq!(
            s.parse_qty("0.0015"),
            Err(ParseFixedError::ExceedsPrecision)
        );
    }

    #[test]
    fn off_tick_and_off_lot_values_are_rejected() {
        let s = InstrumentSpec::from_steps("0.5", "0.002").unwrap();
        assert_eq!(s.parse_px("100.5").unwrap().raw(), 1005);
        assert_eq!(s.parse_px("100.3"), Err(ParseFixedError::OffTick));
        assert_eq!(s.parse_qty("1.004").unwrap().raw(), 1004);
        assert_eq!(s.parse_qty("1.001"), Err(ParseFixedError::OffLot));
    }

    #[test]
    fn rejects_malformed_input() {
        use ParseFixedError::*;
        let cases = [
            ("", Empty),
            ("-", Empty),
            (".5", MissingDigits),
            ("5.", MissingDigits),
            ("-.5", MissingDigits),
            ("1.2.3", InvalidChar),
            ("+1", InvalidChar),
            ("1e5", InvalidChar),
            (" 1", InvalidChar),
            ("1,000", InvalidChar),
            ("--1", InvalidChar),
            ("NaN", InvalidChar),
        ];
        for (input, expected) in cases {
            assert_eq!(btc().parse_px(input), Err(expected), "input {input:?}");
            assert_eq!(expected.class(), ErrorClass::Malformed);
        }
    }

    #[test]
    fn overflow_is_detected_at_the_exact_boundary() {
        // At 1 decimal the largest price is i64::MAX / 10 = 922337203685477580.7
        let s = InstrumentSpec::new(1, 3, 1, 1).unwrap();
        assert_eq!(s.parse_px("922337203685477580.7").unwrap().raw(), i64::MAX);
        assert_eq!(
            s.parse_px("922337203685477580.8"),
            Err(ParseFixedError::Overflow)
        );
        assert_eq!(
            s.parse_px("99999999999999999999"),
            Err(ParseFixedError::Overflow)
        );
    }

    #[test]
    fn negative_quantities_are_rejected() {
        assert_eq!(btc().parse_qty("-0.001"), Err(ParseFixedError::Negative));
        assert_eq!(ParseFixedError::Negative.class(), ErrorClass::Invalid);
    }

    #[test]
    fn errors_are_classified_for_policy() {
        use ErrorClass::*;
        use ParseFixedError::*;
        let all = [
            (Empty, Malformed),
            (InvalidChar, Malformed),
            (MissingDigits, Malformed),
            (ExceedsPrecision, SpecMismatch),
            (Overflow, SpecMismatch),
            (OffTick, SpecMismatch),
            (OffLot, SpecMismatch),
            (Negative, Invalid),
        ];
        for (e, class) in all {
            assert_eq!(e.class(), class, "{e:?}");
        }
    }

    #[test]
    fn raw_values_are_checked_like_text() {
        // Raw values go through the same tick and lot checks as text.
        let s = InstrumentSpec::from_steps("0.5", "0.002").unwrap();
        assert_eq!(s.px_from_raw(1005), Ok(Px::from_raw(1005)));
        assert_eq!(s.px_from_raw(-5), Ok(Px::from_raw(-5)));
        assert_eq!(s.px_from_raw(1003), Err(ParseFixedError::OffTick));
        assert_eq!(s.qty_from_raw(0), Ok(Qty::ZERO));
        assert_eq!(s.qty_from_raw(1004).map(Qty::raw), Ok(1004));
        assert_eq!(s.qty_from_raw(1001), Err(ParseFixedError::OffLot));
        assert_eq!(s.qty_from_raw(-2), Err(ParseFixedError::Negative));
    }

    #[test]
    fn errors_display_and_chain() {
        use ParseFixedError::*;
        let all = [
            Empty,
            InvalidChar,
            MissingDigits,
            ExceedsPrecision,
            Overflow,
            Negative,
            OffTick,
            OffLot,
        ];
        let texts: Vec<String> = all.iter().map(ToString::to_string).collect();
        for (i, t) in texts.iter().enumerate() {
            assert!(
                !t.is_empty() && !texts[..i].contains(t),
                "{t:?} not distinct"
            );
        }
        assert_eq!(
            SpecError::BadStep(InvalidChar).to_string(),
            "invalid step or limit: invalid character in decimal"
        );
        assert_eq!(
            SpecError::TooManyDecimals.to_string(),
            "more than 18 decimal places"
        );
        use core::error::Error;
        assert_eq!(
            SpecError::BadStep(Overflow)
                .source()
                .map(ToString::to_string),
            Some(Overflow.to_string())
        );
        assert!(SpecError::CannotCoarsen.source().is_none());
    }

    #[test]
    #[should_panic(expected = "decimals 19 > 18")]
    fn the_reference_parser_refuses_more_than_max_decimals() {
        let _ = parse_decimal(b"1", MAX_DECIMALS + 1);
    }

    #[test]
    fn a_per_instrument_scale_fits_values_a_global_one_cannot() {
        // A meme coin: tick 0.00000001, quantities in whole coins, sizes in the trillions.
        let meme = InstrumentSpec::from_steps("0.00000001", "1").unwrap();
        assert_eq!(
            meme.parse_qty("5000000000000").unwrap().raw(),
            5_000_000_000_000
        );
        meme.ensure_headroom("1", "1000000000000000").unwrap();
        // A single 8-decimal scale overflows on the same size.
        let global8 = InstrumentSpec::new(8, 8, 1, 1).unwrap();
        assert_eq!(
            global8.parse_qty("5000000000000"),
            Err(ParseFixedError::Overflow)
        );
        // An 18-decimal token quantity works where 8 decimals would reject it.
        let token = InstrumentSpec::from_steps("0.01", "0.000000000000000001").unwrap();
        assert_eq!(
            token.parse_qty("1.000000000000000001").unwrap().raw(),
            1_000_000_000_000_000_001
        );
    }

    #[test]
    fn headroom_check_refuses_a_scale_that_is_too_small() {
        btc().ensure_headroom("10000000", "1000000").unwrap();
        let fine = InstrumentSpec::from_steps("0.000000000000000001", "1").unwrap();
        assert_eq!(
            fine.ensure_headroom("100", "1"),
            Err(SpecError::RangeTooSmall)
        );
        let tiny_lot = InstrumentSpec::from_steps("1", "0.000000000000000001").unwrap();
        assert_eq!(
            tiny_lot.ensure_headroom("1", "100"),
            Err(SpecError::RangeTooSmall)
        );
        assert_eq!(
            btc().ensure_headroom("1e7", "1"),
            Err(SpecError::BadStep(ParseFixedError::InvalidChar))
        );
    }

    #[test]
    fn venues_with_different_ticks_share_one_scale() {
        // Venue A quotes in 0.1, venue B in 0.01: compare them at 2 decimals.
        let a = InstrumentSpec::from_steps("0.1", "0.001").unwrap();
        let b = InstrumentSpec::from_steps("0.01", "0.0001").unwrap();
        let (pd, qd) = (
            a.px_decimals().max(b.px_decimals()),
            a.qty_decimals().max(b.qty_decimals()),
        );
        let (a, b) = (a.rescaled(pd, qd).unwrap(), b.rescaled(pd, qd).unwrap());
        assert_eq!((a.tick().raw(), b.tick().raw()), (10, 1));
        assert_eq!((a.lot, b.lot), (10, 1)); // 0.001 at 4 decimals is 10 units
        let pa = a.parse_px("50000.1").unwrap();
        let pb = b.parse_px("50000.11").unwrap();
        assert!(pb > pa); // directly comparable
        // Venue A's own tick is still enforced at the shared scale.
        assert_eq!(a.parse_px("50000.11"), Err(ParseFixedError::OffTick));
        assert_eq!(a.rescaled(1, 4), Err(SpecError::CannotCoarsen));
    }

    #[test]
    fn invalid_specs_are_refused() {
        assert_eq!(
            InstrumentSpec::new(19, 0, 1, 1),
            Err(SpecError::TooManyDecimals)
        );
        assert_eq!(
            InstrumentSpec::new(1, 1, 0, 1),
            Err(SpecError::NonPositiveStep)
        );
        assert_eq!(
            InstrumentSpec::from_steps("0", "1"),
            Err(SpecError::NonPositiveStep)
        );
        assert_eq!(
            InstrumentSpec::from_steps("0.0000000000000000001", "1"),
            Err(SpecError::TooManyDecimals)
        );
        assert_eq!(
            InstrumentSpec::from_steps("abc", "1"),
            Err(SpecError::BadStep(ParseFixedError::InvalidChar))
        );
        assert_eq!(
            InstrumentSpec::new(1, 1, 1, 0),
            Err(SpecError::NonPositiveStep)
        );
        assert_eq!(
            InstrumentSpec::from_steps("-0.1", "0.001"),
            Err(SpecError::NonPositiveStep)
        );
        let big = InstrumentSpec::new(0, 0, i64::MAX, 1).unwrap();
        assert_eq!(big.rescaled(1, 0), Err(SpecError::RangeTooSmall));
        assert_eq!(big.rescaled(19, 0), Err(SpecError::TooManyDecimals));
        let one = InstrumentSpec::new(0, 0, 1, 1).unwrap();
        assert_eq!(one.rescaled(0, 19), Err(SpecError::TooManyDecimals));
        // Exactly the maximum is allowed, on both scales.
        let max = one.rescaled(MAX_DECIMALS, MAX_DECIMALS).unwrap();
        assert_eq!((max.px_decimals(), max.qty_decimals()), (18, 18));
        assert_eq!(max.tick().raw(), 1_000_000_000_000_000_000);
    }

    #[test]
    fn display_is_plain_and_trims_trailing_zeros() {
        let s = btc();
        assert_eq!(s.fmt_px(Px::from_raw(500_001)).to_string(), "50000.1");
        assert_eq!(s.fmt_px(Px::from_raw(500_000)).to_string(), "50000");
        assert_eq!(s.fmt_px(Px::from_raw(-5)).to_string(), "-0.5");
        assert_eq!(s.fmt_px(Px::ZERO).to_string(), "0");
        assert_eq!(s.fmt_qty(Qty::from_raw(1).unwrap()).to_string(), "0.001");
        assert_eq!(
            format!("[{:>8}]", s.fmt_qty(Qty::from_raw(1500).unwrap())),
            "[     1.5]"
        );
        let s8 = InstrumentSpec::new(8, 8, 1, 1).unwrap();
        assert_eq!(
            s8.fmt_px(Px::from_raw(i64::MIN)).to_string(),
            "-92233720368.54775808"
        );
    }

    #[test]
    fn notional_uses_combined_decimals() {
        let s = btc();
        let n = s
            .parse_px("50000.1")
            .unwrap()
            .notional(s.parse_qty("1.234").unwrap());
        assert_eq!(s.notional_decimals(), 4);
        assert_eq!(s.fmt_notional(n).to_string(), "61700.1234");
        // The widest case: 36 decimals and the most negative i128.
        let widest = InstrumentSpec::new(MAX_DECIMALS, MAX_DECIMALS, 1, 1).unwrap();
        assert_eq!(
            widest
                .fmt_notional(Notional::from_raw(i128::MIN))
                .to_string(),
            "-170.141183460469231731687303715884105728"
        );
    }

    #[test]
    fn display_then_parse_round_trips_at_every_scale() {
        // A deterministic pseudo-random sweep (xorshift) over many magnitudes.
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for decimals in 0..=MAX_DECIMALS {
            let s = InstrumentSpec::new(decimals, decimals, 1, 1).unwrap();
            for _ in 0..(if cfg!(miri) { 30 } else { 10_000 }) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let raw = x as i64 >> (x % 40); // spread values over many magnitudes
                let p = Px::from_raw(raw);
                assert_eq!(
                    s.parse_px(s.fmt_px(p).to_string()),
                    Ok(p),
                    "raw {raw} at {decimals}"
                );
            }
        }
    }
}
