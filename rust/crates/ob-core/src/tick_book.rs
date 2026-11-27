//! A price-indexed order book for deep books.
//!
//! [`OrderBook`](crate::OrderBook) keeps each side as a sorted array, which suits a few
//! dozen levels. With about a thousand, every update first binary-searches (with
//! unpredictable branches), and every insert or removal shifts the levels better than it.
//! Here each side stores quantities **indexed by price in ticks**:
//!
//! ```text
//! qty:  [ q | 0 | q | q | 0 | ... ]   one slot per tick, in a circular window of WINDOW ticks
//! bits: [ 1   0   1   1   0   ... ]   which ticks hold a level (64 per word)
//! best, worst: the occupied ticks at the two ends
//! ```
//!
//! An update, insert or removal is an array write and a bit flip: O(1), no search, no
//! shifting. Only removing the best or the worst level scans the bitmap (64 ticks per
//! word) to find the next one. Reading best-first walks the set bits a word at a time.
//!
//! **Capacity rules**, which keep it exact (refused and dropped levels are reported, so a
//! caller knows where its exact knowledge of the book ends):
//! * at most `CAP` levels per side: as in `OrderBook`, a level worse than all of a full
//!   side is refused ([`LevelChange::OutOfDepth`]); a better one drops the worst;
//! * every level less than [`WINDOW`] ticks from the best (so the circular index never
//!   aliases): a level that would stretch the side further is refused if it would be the
//!   worst, or else worst levels are dropped until it fits.

use crate::book::{BookLevels, Level, LevelChange, Side, SnapshotError};
use crate::divisor::Divisor;
use crate::{Px, Qty};

/// Ticks in each side's window (a multiple of 64).
pub const WINDOW: usize = 8192;
const WORDS: usize = WINDOW / 64;
const MASK: u64 = WINDOW as u64 - 1;
/// `WINDOW` as an `i64` (far below `i64::MAX`).
#[allow(clippy::cast_possible_wrap)] // 8192
const WINDOW_I: i64 = WINDOW as i64;

/// A count below `WINDOW` as an `i64` (never wraps: WINDOW is 8192).
#[inline(always)]
#[allow(clippy::cast_possible_wrap)]
const fn ticks(n: usize) -> i64 {
    n as i64
}

#[inline(always)]
const fn slot(t: i64) -> usize {
    // `t` mod WINDOW: the mask keeps the value below WINDOW, so it fits a usize.
    (t.cast_unsigned() & MASK) as usize
}

/// One side of a [`TickBook`].
#[derive(Clone, Debug)]
#[repr(C, align(64))]
pub struct TickSide<const CAP: usize, const BID: bool> {
    /// Quantity per tick slot, meaningful only where `bits` marks a level.
    qty: [i64; WINDOW],
    bits: [u64; WORDS],
    len: usize,
    /// The occupied ticks at the two ends (meaningful when `len > 0`).
    best: i64,
    worst: i64,
    /// Price of one tick, raw: a level's price is its tick index × `tick_raw`.
    tick_raw: i64,
}

impl<const CAP: usize, const BID: bool> TickSide<CAP, BID> {
    const SIDE: Side = if BID { Side::Bid } else { Side::Ask };

    const fn new(tick_raw: i64) -> Self {
        assert!(CAP > 0, "book capacity must be at least 1");
        TickSide {
            qty: [0; WINDOW],
            bits: [0; WORDS],
            len: 0,
            best: 0,
            worst: 0,
            tick_raw,
        }
    }

    /// `true` if `a` is a better price than `b` on this side (ticks or raw prices: the
    /// tick is positive, so the order is the same).
    #[inline(always)]
    const fn better(a: i64, b: i64) -> bool {
        if BID { a > b } else { a < b }
    }

    /// Number of levels.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// `true` if the side has no levels.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn level_at(&self, t: i64) -> Level {
        // Only positive quantities are stored (they come from `Qty`).
        let qty = Qty::from_raw(self.qty[slot(t)]).unwrap_or(Qty::ZERO);
        Level::new(Px::from_raw(t * self.tick_raw), qty)
    }

    /// The best level, if any.
    #[inline]
    pub fn best(&self) -> Option<Level> {
        (self.len > 0).then(|| self.level_at(self.best))
    }

    /// The worst level held, if any.
    #[inline]
    pub fn worst(&self) -> Option<Level> {
        (self.len > 0).then(|| self.level_at(self.worst))
    }

    /// The level `depth` places from the top (0 = best). Walks the levels: O(depth).
    pub fn level(&self, depth: usize) -> Option<Level> {
        self.iter().nth(depth)
    }

    /// Levels from best to worst.
    pub fn iter(&self) -> TickLevels<'_, CAP, BID> {
        let start = slot(self.best);
        let word = start >> 6;
        let first = TickLevels::<CAP, BID>::first_mask(start & 63);
        TickLevels {
            side: self,
            start,
            word,
            bits: if self.len > 0 {
                self.bits[word] & first
            } else {
                0
            },
            steps: 0,
            left: self.len,
        }
    }

    #[inline(always)]
    fn occupied(&self, t: i64) -> bool {
        let s = slot(t);
        self.bits[s >> 6] >> (s & 63) & 1 == 1
    }

    #[inline(always)]
    fn flip(&mut self, t: i64) {
        let s = slot(t);
        self.bits[s >> 6] ^= 1 << (s & 63);
    }

    /// The nearest occupied tick below `t`, looking at most `WINDOW - 1` ticks down.
    fn below(&self, t: i64) -> Option<i64> {
        let mut pos = t - 1;
        let mut left = WINDOW - 1;
        while left > 0 {
            let s = slot(pos);
            let bit = s & 63;
            // Bits `bit + 1 - take ..= bit` of this word are ticks `pos + 1 - take ..= pos`.
            let take = (bit + 1).min(left);
            let mut m = self.bits[s >> 6] & (u64::MAX >> (63 - bit));
            if take < bit + 1 {
                m &= !((1_u64 << (bit + 1 - take)) - 1);
            }
            if m != 0 {
                let hi = 63 - m.leading_zeros() as usize;
                return Some(pos - ticks(bit - hi));
            }
            pos -= ticks(take);
            left -= take;
        }
        None
    }

    /// The nearest occupied tick above `t`, looking at most `WINDOW - 1` ticks up.
    fn above(&self, t: i64) -> Option<i64> {
        let mut pos = t + 1;
        let mut left = WINDOW - 1;
        while left > 0 {
            let s = slot(pos);
            let bit = s & 63;
            // Bits `bit ..= bit + take - 1` are ticks `pos ..= pos + take - 1`.
            let take = (64 - bit).min(left);
            let mut m = self.bits[s >> 6] >> bit;
            if take < 64 - bit {
                m &= (1_u64 << take) - 1;
            }
            if m != 0 {
                return Some(pos + i64::from(m.trailing_zeros()));
            }
            pos += ticks(take);
            left -= take;
        }
        None
    }

    #[inline]
    fn toward_worse(&self, t: i64) -> Option<i64> {
        if BID { self.below(t) } else { self.above(t) }
    }

    #[inline]
    fn toward_better(&self, t: i64) -> Option<i64> {
        if BID { self.above(t) } else { self.below(t) }
    }

    fn remove(&mut self, t: i64) {
        self.flip(t);
        self.len -= 1;
        if self.len > 0 {
            // All levels lie within the window, so a neighbour is always found.
            if t == self.best {
                self.best = self.toward_worse(t).unwrap_or(self.worst);
            }
            if t == self.worst {
                self.worst = self.toward_better(t).unwrap_or(self.best);
            }
        }
    }

    fn insert(&mut self, t: i64, qty: i64) {
        self.flip(t);
        self.qty[slot(t)] = qty;
        if self.len == 0 {
            (self.best, self.worst) = (t, t);
        } else if Self::better(t, self.best) {
            self.best = t;
        } else if Self::better(self.worst, t) {
            self.worst = t;
        }
        self.len += 1;
    }

    /// Sets the quantity at tick `t`; zero removes the level. Also returns the tick of
    /// the innermost level dropped to make room, if any were.
    fn set(&mut self, t: i64, qty: i64) -> (LevelChange, Option<i64>) {
        if self.len > 0 {
            let inside = !Self::better(t, self.best) && !Self::better(self.worst, t);
            // Only a tick between worst and best can be held, and only there is its slot
            // unambiguous (the side spans fewer than WINDOW ticks).
            if inside && self.occupied(t) {
                if qty == 0 {
                    self.remove(t);
                    return (LevelChange::Removed, None);
                }
                self.qty[slot(t)] = qty;
                return (LevelChange::Updated, None);
            }
        }
        if qty == 0 {
            return (LevelChange::RemovedAbsent, None);
        }
        if self.len == 0 {
            self.insert(t, qty);
            return (LevelChange::Inserted, None);
        }
        if Self::better(self.worst, t) {
            // It would be the new worst: refuse if full, or if too far from the best.
            if self.len == CAP || (t - self.best).abs() >= WINDOW_I {
                return (LevelChange::OutOfDepth, None);
            }
            self.insert(t, qty);
            return (LevelChange::Inserted, None);
        }
        // Better than the worst: make room by dropping worst levels if needed.
        let best = if Self::better(t, self.best) {
            t
        } else {
            self.best
        };
        let mut dropped = None;
        while self.len > 0 && ((best - self.worst).abs() >= WINDOW_I || self.len == CAP) {
            let w = self.worst;
            self.remove(w);
            dropped = Some(w);
        }
        self.insert(t, qty);
        (LevelChange::Inserted, dropped)
    }

    /// Checks a best-first snapshot without changing anything.
    fn validate_snapshot(levels: &[Level]) -> Result<(), SnapshotError> {
        for (i, level) in levels.iter().enumerate() {
            if level.qty.is_zero() {
                return Err(SnapshotError::ZeroQty(Self::SIDE));
            }
            if i > 0 && !Self::better(levels[i - 1].px.raw(), level.px.raw()) {
                return Err(SnapshotError::Unsorted(Self::SIDE));
            }
        }
        Ok(())
    }

    fn clear(&mut self) {
        // Quantities are only read where a bit is set, so the bits are all that need
        // resetting.
        self.bits = [0; WORDS];
        self.len = 0;
    }
}

/// Levels of one [`TickSide`] from best to worst, from [`TickSide::iter`].
///
/// Keeps the current bitmap word and takes its set bits one by one (the highest first
/// for bids, the lowest for asks), moving to the next word only when this one is spent.
/// A level's tick follows from its slot's distance to the best, which is exact because
/// every level lies less than [`WINDOW`] ticks from the best.
#[derive(Clone, Debug)]
pub struct TickLevels<'a, const CAP: usize, const BID: bool> {
    side: &'a TickSide<CAP, BID>,
    /// The best level's slot.
    start: usize,
    word: usize,
    /// The current word's bits not yet returned.
    bits: u64,
    /// Words moved past the first one.
    steps: usize,
    left: usize,
}

impl<const CAP: usize, const BID: bool> TickLevels<'_, CAP, BID> {
    /// The bits of the best level's word at or worse than bit `bit`, before wrapping.
    #[inline(always)]
    const fn first_mask(bit: usize) -> u64 {
        if BID {
            u64::MAX >> (63 - bit)
        } else {
            u64::MAX << bit
        }
    }
}

impl<const CAP: usize, const BID: bool> Iterator for TickLevels<'_, CAP, BID> {
    type Item = Level;

    #[inline]
    fn next(&mut self) -> Option<Level> {
        if self.left == 0 {
            return None;
        }
        while self.bits == 0 {
            // Every held level is found within one lap of the window; more steps would
            // mean the window rule was broken, so stop rather than loop.
            if self.steps == WORDS {
                self.left = 0;
                return None;
            }
            self.steps += 1;
            self.word = if BID {
                (self.word + WORDS - 1) % WORDS
            } else {
                (self.word + 1) % WORDS
            };
            // Back at the best level's word after a lap, its unwalked bits come first in
            // walking order, and `left` ends the walk before any bit repeats.
            self.bits = self.side.bits[self.word];
        }
        let bit = if BID {
            63 - self.bits.leading_zeros() as usize
        } else {
            self.bits.trailing_zeros() as usize
        };
        self.bits &= !(1_u64 << bit);
        self.left -= 1;
        let s = (self.word << 6) | bit;
        let side = self.side;
        let t = if BID {
            side.best - ticks((self.start + WINDOW - s) & (WINDOW - 1))
        } else {
            side.best + ticks((s + WINDOW - self.start) & (WINDOW - 1))
        };
        // Only positive quantities are stored (they come from `Qty`).
        let qty = Qty::from_raw(side.qty[s]).unwrap_or(Qty::ZERO);
        Some(Level::new(Px::from_raw(t * side.tick_raw), qty))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(self.left))
    }
}

/// A price-indexed order book for one instrument on one venue: up to `CAP` levels per
/// side, each side spanning fewer than [`WINDOW`] ticks. About 130 KiB.
#[derive(Clone, Debug)]
pub struct TickBook<const CAP: usize> {
    tick: Divisor,
    bids: TickSide<CAP, true>,
    asks: TickSide<CAP, false>,
}

impl<const CAP: usize> TickBook<CAP> {
    /// An empty book for prices that are multiples of `tick` (the instrument's tick, as
    /// [`crate::InstrumentSpec::tick`] gives it).
    ///
    /// # Panics
    /// If `tick` is not positive.
    pub fn new(tick: Px) -> Self {
        let raw = tick.raw();
        assert!(raw > 0, "tick must be positive");
        TickBook {
            tick: Divisor::new(raw.unsigned_abs()),
            bids: TickSide::new(raw),
            asks: TickSide::new(raw),
        }
    }

    #[inline]
    fn index(&self, px: Px) -> i64 {
        // For a price off the tick the quotient is meaningless; debug builds catch it.
        debug_assert!(self.tick.divides(px.raw()), "price off the tick");
        self.tick.exact_quotient(px.raw())
    }

    /// Applies one level (zero quantity removes it); its price must be a multiple of the
    /// tick. Returns what happened, and the price of the innermost level dropped to make
    /// room, if any were: everything at and beyond it is no longer held.
    #[inline]
    pub fn apply(&mut self, side: Side, level: Level) -> (LevelChange, Option<Px>) {
        let t = self.index(level.px);
        let tick = self.bids.tick_raw;
        let (change, dropped) = match side {
            Side::Bid => self.bids.set(t, level.qty.raw()),
            Side::Ask => self.asks.set(t, level.qty.raw()),
        };
        (change, dropped.map(|d| Px::from_raw(d * tick)))
    }

    /// Replaces both sides with best-first snapshots, all-or-nothing. Levels beyond the
    /// capacity rules (more than `CAP`, or too far from the best) are dropped from the
    /// worst end; the side's `len()` says how many were kept.
    pub fn replace(&mut self, bids: &[Level], asks: &[Level]) -> Result<(), SnapshotError> {
        TickSide::<CAP, true>::validate_snapshot(bids)?;
        TickSide::<CAP, false>::validate_snapshot(asks)?;
        self.clear();
        for l in bids {
            if self.apply(Side::Bid, *l).0 == LevelChange::OutOfDepth {
                break;
            }
        }
        for l in asks {
            if self.apply(Side::Ask, *l).0 == LevelChange::OutOfDepth {
                break;
            }
        }
        Ok(())
    }

    /// Removes every level.
    pub fn clear(&mut self) {
        self.bids.clear();
        self.asks.clear();
    }

    /// Highest bid.
    #[inline]
    pub fn best_bid(&self) -> Option<Level> {
        self.bids.best()
    }

    /// Lowest ask.
    #[inline]
    pub fn best_ask(&self) -> Option<Level> {
        self.asks.best()
    }

    /// The bid side.
    #[inline]
    pub fn bids(&self) -> &TickSide<CAP, true> {
        &self.bids
    }

    /// The ask side.
    #[inline]
    pub fn asks(&self) -> &TickSide<CAP, false> {
        &self.asks
    }

    /// `true` if the best bid is at or above the best ask: impossible on a correct
    /// single-venue book.
    #[inline]
    pub fn is_crossed(&self) -> bool {
        match (self.best_bid(), self.best_ask()) {
            (Some(b), Some(a)) => b.px >= a.px,
            _ => false,
        }
    }
}

impl<const CAP: usize> BookLevels for TickBook<CAP> {
    #[inline]
    fn bid_levels(&self) -> impl Iterator<Item = Level> + '_ {
        self.bids.iter()
    }
    #[inline]
    fn ask_levels(&self) -> impl Iterator<Item = Level> + '_ {
        self.asks.iter()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_wrap)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::OrderBook;

    fn lv(px: i64, qty: i64) -> Level {
        Level::new(Px::from_raw(px), Qty::from_raw(qty).unwrap())
    }

    #[test]
    fn basic_operations_and_neighbours() {
        let mut b = TickBook::<8>::new(Px::from_raw(5));
        assert_eq!(b.apply(Side::Bid, lv(100, 1)).0, LevelChange::Inserted);
        assert_eq!(b.apply(Side::Bid, lv(120, 2)).0, LevelChange::Inserted);
        assert_eq!(b.apply(Side::Bid, lv(105, 3)).0, LevelChange::Inserted);
        assert_eq!(b.best_bid(), Some(lv(120, 2)));
        assert_eq!(b.bids().worst(), Some(lv(100, 1)));
        let got: Vec<i64> = b.bids().iter().map(|l| l.px.raw()).collect();
        assert_eq!(got, [120, 105, 100]);
        assert_eq!(b.apply(Side::Bid, lv(120, 0)).0, LevelChange::Removed);
        assert_eq!(b.best_bid(), Some(lv(105, 3)));
        assert_eq!(b.apply(Side::Bid, lv(110, 0)).0, LevelChange::RemovedAbsent);
        assert_eq!(b.apply(Side::Bid, lv(105, 9)).0, LevelChange::Updated);
        assert_eq!(b.apply(Side::Ask, lv(130, 1)).0, LevelChange::Inserted);
        assert!(!b.is_crossed());
        assert_eq!(b.apply(Side::Ask, lv(100, 1)).0, LevelChange::Inserted);
        assert!(b.is_crossed());
    }

    /// Levels around the window's wrap-around and far apart in absolute price.
    #[test]
    fn neighbours_across_the_circular_wrap() {
        let mut b = TickBook::<1024>::new(Px::from_raw(1));
        let base = 3 * WINDOW_I - 3; // slots WINDOW-3 .. and then wrap to 0, 1, ...
        for t in [base, base + 2, base + 5, base + 70, base + 200] {
            b.apply(Side::Ask, lv(t, 1));
        }
        let got: Vec<i64> = b.asks().iter().map(|l| l.px.raw()).collect();
        assert_eq!(got, [base, base + 2, base + 5, base + 70, base + 200]);
        b.apply(Side::Ask, lv(base, 0));
        b.apply(Side::Ask, lv(base + 200, 0));
        assert_eq!(b.best_ask().unwrap().px.raw(), base + 2);
        assert_eq!(b.asks().worst().unwrap().px.raw(), base + 70);
    }

    /// The neighbour scans look at most `WINDOW - 1` ticks away, so they never wrap round
    /// to the level they start from (the slot index is the tick modulo the window).
    #[test]
    fn scans_stop_before_wrapping_onto_themselves() {
        let mut b = TickBook::<4>::new(Px::from_raw(1));
        for t in [64_i64, 100, 8_191, 8_192, 8_193] {
            b.clear();
            b.apply(Side::Bid, lv(t, 1));
            assert_eq!(b.bids.below(t), None, "below {t}");
            assert_eq!(b.bids.above(t), None, "above {t}");
        }
        // One tick less than a window away is still found, in both directions.
        b.clear();
        b.apply(Side::Bid, lv(1000, 1));
        assert_eq!(b.bids.below(1000 + WINDOW_I - 1), Some(1000));
        assert_eq!(b.bids.above(1001 - WINDOW_I), Some(1000));
    }

    /// The window: a level too far from the best is refused if it would be the worst;
    /// a far *better* level drops worst levels until it fits, and says which.
    #[test]
    fn the_window_refuses_or_drops_and_reports() {
        let mut b = TickBook::<1024>::new(Px::from_raw(1));
        for t in 1000..1010 {
            b.apply(Side::Bid, lv(t, 1));
        }
        assert_eq!(
            b.apply(Side::Bid, lv(1009 - WINDOW_I, 1)).0,
            LevelChange::OutOfDepth
        );
        let (c, dropped) = b.apply(Side::Bid, lv(1004 + WINDOW_I, 1));
        assert_eq!(c, LevelChange::Inserted);
        // Ticks 1000..=1004 are now ≥ WINDOW below the new best: dropped; 1004 innermost.
        assert_eq!(dropped, Some(Px::from_raw(1004)));
        assert_eq!(b.bids().len(), 6);
        assert_eq!(b.bids().worst().unwrap().px.raw(), 1005);
    }

    fn levels<const CAP: usize, const BID: bool>(s: &TickSide<CAP, BID>) -> Vec<Level> {
        s.iter().collect()
    }

    #[test]
    fn an_empty_side_and_depth_queries() {
        let mut b = TickBook::<8>::new(Px::from_raw(1));
        assert!(b.bids().is_empty() && b.asks().is_empty());
        assert_eq!(
            (b.best_bid(), b.bids().worst(), b.bids().level(0)),
            (None, None, None)
        );
        assert!(!b.is_crossed());
        b.replace(&[lv(10, 1), lv(8, 2), lv(5, 3)], &[lv(12, 4)])
            .unwrap();
        assert!(!b.bids().is_empty());
        assert_eq!(b.bids().level(1), Some(lv(8, 2)));
        assert_eq!(b.bids().level(3), None);
        assert_eq!(b.bid_levels().collect::<Vec<_>>(), levels(b.bids()));
        assert_eq!(b.ask_levels().collect::<Vec<_>>(), [lv(12, 4)]);
    }

    #[test]
    fn a_bad_snapshot_is_refused_and_changes_nothing() {
        let mut b = TickBook::<8>::new(Px::from_raw(1));
        let (good_bids, good_asks) = ([lv(100, 1), lv(99, 1)], [lv(101, 1)]);
        b.replace(&good_bids, &good_asks).unwrap();
        let cases: [(&[Level], &[Level], SnapshotError); 5] = [
            (
                &[lv(99, 1), lv(100, 1)],
                &good_asks,
                SnapshotError::Unsorted(Side::Bid),
            ),
            (
                &[lv(100, 1), lv(100, 2)],
                &good_asks,
                SnapshotError::Unsorted(Side::Bid),
            ),
            (&[lv(100, 0)], &good_asks, SnapshotError::ZeroQty(Side::Bid)),
            // Valid bids with invalid asks: the bids must not be written either.
            (
                &[lv(50, 5)],
                &[lv(102, 1), lv(101, 1)],
                SnapshotError::Unsorted(Side::Ask),
            ),
            (
                &[lv(50, 5)],
                &[lv(102, 0)],
                SnapshotError::ZeroQty(Side::Ask),
            ),
        ];
        for (bids, asks, err) in cases {
            assert_eq!(b.replace(bids, asks), Err(err));
            assert_eq!(levels(b.bids()), good_bids);
            assert_eq!(levels(b.asks()), good_asks);
        }
    }

    #[test]
    fn a_snapshot_keeps_the_levels_that_fit() {
        // Wider than the window: the first level a window or more from the best, and
        // everything after it, is dropped.
        let mut b = TickBook::<1024>::new(Px::from_raw(1));
        let far = 20_000 - WINDOW_I;
        let bids = [
            lv(20_000, 1),
            lv(19_000, 1),
            lv(far + 1, 1),
            lv(far, 1),
            lv(10, 1),
        ];
        let asks = [
            lv(20_001, 1),
            lv(20_001 + WINDOW_I - 1, 1),
            lv(20_001 + WINDOW_I, 1),
            lv(30_000, 1),
        ];
        b.replace(&bids, &asks).unwrap();
        assert_eq!(levels(b.bids()), bids[..3]);
        assert_eq!(levels(b.asks()), asks[..2]);
        // Deeper than the capacity: the best `CAP` are kept.
        let mut b = TickBook::<2>::new(Px::from_raw(1));
        b.replace(&[lv(10, 1), lv(9, 1), lv(8, 1)], &[]).unwrap();
        assert_eq!(levels(b.bids()), [lv(10, 1), lv(9, 1)]);
        // An empty snapshot empties the book, and it is usable afterwards.
        b.replace(&[], &[]).unwrap();
        assert!(b.bids().is_empty());
        assert_eq!(b.apply(Side::Bid, lv(7, 1)).0, LevelChange::Inserted);
        assert_eq!(levels(b.bids()), [lv(7, 1)]);
    }

    #[test]
    #[should_panic(expected = "tick must be positive")]
    fn a_non_positive_tick_is_refused() {
        let _ = TickBook::<8>::new(Px::ZERO);
    }

    #[derive(Clone, Debug)]
    enum Op {
        Apply(bool, i64, i64),
        Snapshot(Vec<i64>, Vec<i64>),
        Clear,
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            20 => (any::<bool>(), 900_i64..1100, prop_oneof![1 => Just(0_i64), 3 => 1_i64..50])
                .prop_map(|(b, px, q)| Op::Apply(b, px, q)),
            1 => (proptest::collection::btree_set(900_i64..1000, 0..30),
                  proptest::collection::btree_set(1000_i64..1100, 0..30))
                .prop_map(|(b, a)| Op::Snapshot(b.into_iter().rev().collect(), a.into_iter().collect())),
            1 => Just(Op::Clear),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2_000))]
        /// While every price fits in the window, the tick book behaves **exactly** like
        /// the sorted-array book: the same result for every operation, the same levels,
        /// at a capacity small enough that dropping and refusing happen often.
        #[cfg_attr(miri, ignore = "safe code, thousands of sequences: native runs cover it")]
        #[test]
        fn matches_the_sorted_book(ops in proptest::collection::vec(op(), 1..200)) {
            let mut sorted: OrderBook<16> = OrderBook::new();
            let mut tick: TickBook<16> = TickBook::new(Px::from_raw(1));
            for op in ops {
                match op {
                    Op::Apply(bid, px, q) => {
                        let side = if bid { Side::Bid } else { Side::Ask };
                        let worst_before = match side {
                            Side::Bid => sorted.bids().level(15),
                            Side::Ask => sorted.asks().level(15),
                        };
                        let want = sorted.apply(side, lv(px, q));
                        let (got, dropped) = tick.apply(side, lv(px, q));
                        prop_assert_eq!(got, want);
                        // A drop happens exactly when a full side takes a better level.
                        let expect_drop = (want == LevelChange::Inserted)
                            .then_some(worst_before).flatten().map(|l| l.px);
                        prop_assert_eq!(dropped, expect_drop);
                    }
                    Op::Snapshot(b, a) => {
                        let b: Vec<Level> = b.into_iter().map(|p| lv(p, 1)).collect();
                        let a: Vec<Level> = a.into_iter().map(|p| lv(p, 2)).collect();
                        prop_assert_eq!(tick.replace(&b, &a), sorted.replace(&b, &a));
                    }
                    Op::Clear => {
                        sorted.clear();
                        tick.clear();
                    }
                }
                let s: Vec<Level> = sorted.bids().iter().collect();
                let t: Vec<Level> = tick.bids().iter().collect();
                prop_assert_eq!(s, t);
                let s: Vec<Level> = sorted.asks().iter().collect();
                let t: Vec<Level> = tick.asks().iter().collect();
                prop_assert_eq!(s, t);
                prop_assert_eq!(tick.bids().len(), sorted.bids().len());
                prop_assert_eq!(tick.is_crossed(), sorted.is_crossed());
            }
        }

        /// With prices spread over more than the window, each side always holds the best
        /// levels that fit: sorted best-first, within the window, at most CAP, and
        /// whatever was dropped or refused was worse than everything kept.
        #[cfg_attr(miri, ignore = "safe code, thousands of sequences: native runs cover it")]
        #[test]
        fn wide_prices_keep_the_best_that_fit(
            ops in proptest::collection::vec((any::<bool>(), 0_i64..4 * WINDOW_I, 0_i64..5), 1..400)
        ) {
            let mut tick: TickBook<64> = TickBook::new(Px::from_raw(1));
            for (bid, px, q) in ops {
                let side = if bid { Side::Bid } else { Side::Ask };
                let (c, dropped) = tick.apply(side, lv(px + 1, q));
                // Signed so that "better" is always "smaller" here.
                let key = |p: i64| if bid { -p } else { p };
                let held: Vec<i64> = match side {
                    Side::Bid => tick.bids().iter().map(|l| key(l.px.raw())).collect(),
                    Side::Ask => tick.asks().iter().map(|l| key(l.px.raw())).collect(),
                };
                prop_assert!(held.windows(2).all(|w| w[0] < w[1]), "sorted best-first");
                prop_assert!(held.len() <= 64);
                if let (Some(&b), Some(&w)) = (held.first(), held.last()) {
                    prop_assert!(w - b < WINDOW_I, "within the window");
                }
                if let (Some(d), Some(&w)) = (dropped, held.last()) {
                    prop_assert!(key(d.raw()) > w, "dropped levels were worse than all kept");
                }
                if c == LevelChange::OutOfDepth {
                    prop_assert!(!held.contains(&key(px + 1)));
                }
            }
        }
        /// The word-at-a-time walk returns exactly what stepping from neighbour to
        /// neighbour does (the scans `remove` relies on), on both sides, with prices
        /// spread over several windows so the circular index wraps, and a tick above 1.
        #[cfg_attr(miri, ignore = "safe code, thousands of sequences: native runs cover it")]
        #[test]
        fn iteration_equals_the_neighbour_walk(
            ops in proptest::collection::vec((any::<bool>(), 0_i64..3 * WINDOW_I, 0_i64..4), 1..400)
        ) {
            const TICK: i64 = 5;
            fn walk<const CAP: usize, const BID: bool>(s: &TickSide<CAP, BID>) -> Vec<Level> {
                let mut out = Vec::new();
                let mut next = (s.len > 0).then_some(s.best);
                while let Some(t) = next {
                    out.push(s.level_at(t));
                    next = if out.len() == s.len { None } else { s.toward_worse(t) };
                }
                out
            }
            let mut tick: TickBook<64> = TickBook::new(Px::from_raw(TICK));
            for (bid, px, q) in ops {
                let side = if bid { Side::Bid } else { Side::Ask };
                tick.apply(side, lv((px + 1) * TICK, q));
                let bids: Vec<Level> = tick.bids().iter().collect();
                let asks: Vec<Level> = tick.asks().iter().collect();
                prop_assert_eq!(bids.len(), tick.bids().len());
                prop_assert_eq!(asks.len(), tick.asks().len());
                prop_assert_eq!(bids, walk(tick.bids()));
                prop_assert_eq!(asks, walk(tick.asks()));
            }
        }
    }
}
