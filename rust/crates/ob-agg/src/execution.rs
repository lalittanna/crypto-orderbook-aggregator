//! Execution planning: how to buy or sell a quantity across venues at the best total cost.
//!
//! ## The rule
//! Every visible level on every healthy venue is a block of quantity at a fixed marginal
//! cost per unit: its price, plus (when fees are counted) that venue's taker fee. Buying
//! `Q` means choosing amounts `x_l` from each level, `0 ≤ x_l ≤ qty_l`, `Σ x_l = Q`,
//! minimising `Σ cost_l · x_l`.
//!
//! **Taking the cheapest units first is optimal.** That's the fractional knapsack /
//! single-constraint linear programme: if an optimal plan bought a unit at cost `c` while
//! a cheaper unit `c' < c` was left untaken, swapping them would lower the total. So the
//! plan is a greedy merge of all venues' levels in order of effective price. Levels on one
//! venue are already sorted and its fee is constant, so the merge only compares the
//! current level of each venue (at most 8): O(levels taken × venues), no sorting, no
//! allocation.
//!
//! ## What the rule assumes (and the real world may not give)
//! * Fees are proportional to notional (true for taker fees; fixed per-order costs or
//!   minimum order sizes would break pure greedy).
//! * Venue minimums (minimum order quantity, minimum notional) are not checked: a small
//!   child order in a plan may be below a venue's minimum and be rejected there.
//! * The visible book is what you'll get: no hidden liquidity, and nothing changes while
//!   orders travel to the venues (a few ms at best; others are racing for the same levels).
//! * Quantities requested are multiples of the instrument's lot; levels already are.
//!
//! ## Output
//! One **child order per venue**: how much to send there and the limit price (the worst
//! level used on that venue). That's what a router actually sends: an IOC limit order per
//! venue, not one order per level.

use ob_core::{Level, Notional, Px, Qty};

use crate::aggregator::Aggregator;
use crate::quotes::{MAX_VENUES, VenueId};

/// Buy (take liquidity from asks) or sell (take from bids). An action rather than a book
/// side: "bid" could mean "I want to buy" or "take the bids".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Buy: consume asks, cheapest first.
    Buy,
    /// Sell: consume bids, highest first.
    Sell,
}

/// Fees are expressed in parts per million of notional.
pub const PPM: i128 = 1_000_000;

/// `⌈n / d⌉` for `d > 0`, without the overflow of `(n + d - 1) / d`.
fn ceil_div(n: i128, d: i128) -> i128 {
    n.div_euclid(d) + i128::from(n.rem_euclid(d) != 0)
}

/// The fee on `gross` at `fee_ppm` parts per million, rounded up: never under-estimate a
/// cost. Split as `gross = a·PPM + r` so no intermediate overflows: with `fee_ppm < PPM`,
/// `|a · fee_ppm| < |gross|` and `r · fee_ppm < PPM²`.
fn fee_of(gross: i128, fee_ppm: i128) -> i128 {
    let (a, r) = (gross.div_euclid(PPM), gross.rem_euclid(PPM));
    a * fee_ppm + ceil_div(r * fee_ppm, PPM)
}

/// One venue's share of a plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildOrder {
    /// Where to send it.
    pub venue: VenueId,
    /// How much.
    pub qty: Qty,
    /// Limit price: the worst level used on this venue (an IOC at this price takes
    /// exactly the planned levels, if they're still there).
    pub limit_px: Px,
    /// Σ price × quantity over the levels used (before fees).
    pub gross: Notional,
    /// Taker fee on `gross`, rounded **up** (estimates of cost err on the safe side).
    pub fee: Notional,
    /// Number of levels used.
    pub levels: usize,
}

const NO_CHILD: ChildOrder = ChildOrder {
    venue: VenueId(0),
    qty: Qty::ZERO,
    limit_px: Px::ZERO,
    gross: Notional::from_raw(0),
    fee: Notional::from_raw(0),
    levels: 0,
};

/// The result of planning an order. Fixed size: nothing allocated.
#[derive(Clone, Copy, Debug)]
pub struct ExecutionPlan {
    /// Buy or sell.
    pub action: Action,
    /// What was asked for.
    pub requested: Qty,
    /// What the visible books can fill (≤ `requested`).
    pub filled: Qty,
    /// Σ gross over children.
    pub gross: Notional,
    /// Σ fees over children (0 if fees weren't counted).
    pub fees: Notional,
    /// `true` if the visible liquidity on healthy venues couldn't fill `requested`.
    pub partial: bool,
    /// `true` if every visible level was used on some venue whose stream shows only part
    /// of its book: that venue may hold more, perhaps at better prices than levels taken
    /// elsewhere. Set for full fills too, not only partial ones.
    pub may_have_more_depth: bool,
    children: [ChildOrder; MAX_VENUES],
    len: usize,
}

impl ExecutionPlan {
    fn empty(action: Action, requested: Qty) -> Self {
        ExecutionPlan {
            action,
            requested,
            filled: Qty::ZERO,
            gross: Notional::from_raw(0),
            fees: Notional::from_raw(0),
            partial: false,
            may_have_more_depth: false,
            children: [NO_CHILD; MAX_VENUES],
            len: 0,
        }
    }

    /// One child order per venue used, in venue order.
    pub fn children(&self) -> &[ChildOrder] {
        &self.children[..self.len]
    }

    /// The worst price reached across all venues: the price that has to be accepted to
    /// fill this much.
    pub fn worst_px(&self) -> Option<Px> {
        let prices = self.children().iter().map(|c| c.limit_px);
        match self.action {
            Action::Buy => prices.max(),
            Action::Sell => prices.min(),
        }
    }

    /// Volume-weighted average price before fees, rounded against us (up for a buy, down
    /// for a sell). `None` if nothing fills.
    pub fn vwap(&self) -> Option<Px> {
        self.average(self.gross.raw())
    }

    /// Average price including fees: what a buy really costs per unit, or a sell really
    /// earns. Rounded against us.
    pub fn vwap_including_fees(&self) -> Option<Px> {
        let total = match self.action {
            Action::Buy => self.gross.raw().checked_add(self.fees.raw()),
            Action::Sell => self.gross.raw().checked_sub(self.fees.raw()),
        };
        self.average(total?)
    }

    fn average(&self, notional: i128) -> Option<Px> {
        let q = i128::from(self.filled.raw());
        if q == 0 {
            return None;
        }
        // Notional units are price units × quantity units, so dividing by the quantity
        // gives price units; round against us.
        let avg = match self.action {
            Action::Buy => ceil_div(notional, q),
            Action::Sell => notional.div_euclid(q),
        };
        i64::try_from(avg).ok().map(Px::from_raw)
    }
}

/// One healthy venue during planning: its levels on the side being taken, and how far
/// they have been used.
#[derive(Clone, Copy, Default)]
struct Head<'a> {
    venue: VenueId,
    levels: &'a [Level],
    /// The fee counted in the effective price (0 when planning by price alone).
    fee_ppm: i128,
    /// Levels fully used so far.
    pos: usize,
    /// The venue's stream shows only part of its book.
    truncated: bool,
}

/// One venue's running totals.
#[derive(Clone, Copy, Default)]
struct Totals {
    qty: Qty,
    gross: Notional,
    limit_px: Px,
    levels: usize,
}

impl Aggregator {
    /// The cheapest way to buy, or the best way to sell, `qty` across healthy venues,
    /// **including each venue's taker fee** (see the module docs for why greedy is
    /// optimal).
    pub fn optimal_execution(&self, action: Action, qty: Qty, now_ns: u64) -> ExecutionPlan {
        self.plan(action, qty, now_ns, true)
    }

    /// Buying `qty` by price alone (no fees): the levels taken and the worst price
    /// reached.
    pub fn ask_price_for_volume(&self, qty: Qty, now_ns: u64) -> ExecutionPlan {
        self.plan(Action::Buy, qty, now_ns, false)
    }

    /// Selling `qty` by price alone (no fees): the levels taken and the worst price
    /// reached.
    pub fn bid_price_for_volume(&self, qty: Qty, now_ns: u64) -> ExecutionPlan {
        self.plan(Action::Sell, qty, now_ns, false)
    }

    fn plan(&self, action: Action, qty: Qty, now_ns: u64, with_fees: bool) -> ExecutionPlan {
        let mut heads = [Head::default(); MAX_VENUES];
        let mut n = 0;
        for (venue, snap, config) in self.included_with_config(now_ns) {
            let levels = match action {
                Action::Buy => snap.asks(),
                Action::Sell => snap.bids(),
            };
            if let Some(h) = heads.get_mut(n) {
                *h = Head {
                    venue,
                    levels,
                    fee_ppm: if with_fees {
                        i128::from(config.taker_fee_ppm)
                    } else {
                        0
                    },
                    pos: 0,
                    truncated: levels.len() >= config.depth,
                };
                n += 1;
            }
        }
        let heads = &mut heads[..n];

        // Totals per head; heads are in venue order, so children come out in venue order.
        let mut totals = [Totals::default(); MAX_VENUES];
        let mut remaining = qty;
        while !remaining.is_zero() {
            // The venue whose next level has the best effective price, × 10^6: a buy pays
            // px·(10^6 + fee), a sell receives px·(10^6 − fee). Exact in i128. Ties go to
            // the lower venue ID (found first).
            let mut best: Option<(usize, i128)> = None;
            for (i, h) in heads.iter().enumerate() {
                let Some(level) = h.levels.get(h.pos) else {
                    continue;
                };
                let px = i128::from(level.px.raw());
                let key = match action {
                    Action::Buy => px * (PPM + h.fee_ppm),
                    Action::Sell => -(px * (PPM - h.fee_ppm)), // higher proceeds = smaller key
                };
                if best.is_none_or(|(_, k)| key < k) {
                    best = Some((i, key));
                }
            }
            let Some((i, _)) = best else { break }; // no liquidity left anywhere
            let h = &mut heads[i];
            let level = h.levels[h.pos];
            let take = remaining.min(level.qty);
            remaining -= take;
            let t = &mut totals[i];
            t.qty += take;
            t.gross += level.px.notional(take);
            t.limit_px = level.px;
            t.levels += 1;
            if take == level.qty {
                h.pos += 1; // level fully used: move to the venue's next level
            }
        }

        let mut plan = ExecutionPlan::empty(action, qty);
        plan.partial = !remaining.is_zero();
        plan.may_have_more_depth = heads.iter().any(|h| h.truncated && h.pos == h.levels.len());
        for (h, t) in heads.iter().zip(&totals) {
            if t.qty.is_zero() {
                continue;
            }
            let fee = Notional::from_raw(fee_of(t.gross.raw(), h.fee_ppm));
            plan.children[plan.len] = ChildOrder {
                venue: h.venue,
                qty: t.qty,
                limit_px: t.limit_px,
                gross: t.gross,
                fee,
                levels: t.levels,
            };
            plan.len += 1;
            plan.filled += t.qty;
            plan.gross += t.gross;
            plan.fees += fee;
        }
        plan
    }
}

#[cfg(test)]
mod tests {
    use super::{PPM, ceil_div, fee_of};

    #[test]
    fn fees_round_up_and_never_overflow() {
        // 0.05% of 1,000,001: 500.0005 → 501. Exact multiples stay exact.
        assert_eq!(fee_of(1_000_001, 500), 501);
        assert_eq!(fee_of(2_000_000, 500), 1_000);
        assert_eq!(fee_of(0, 500), 0);
        assert_eq!(fee_of(1, 0), 0);
        // Matches the direct formula wherever that formula doesn't overflow.
        for g in [
            1_i128,
            7,
            999_999,
            1_000_000,
            123_456_789_012,
            -5,
            -1_000_001,
        ] {
            for f in [0_i128, 1, 500, 550, 999_999] {
                assert_eq!(fee_of(g, f), ceil_div(g * f, PPM), "{g} at {f} ppm");
            }
        }
        // At the extremes: no overflow, and the fee stays below the notional.
        let top = fee_of(i128::MAX, 999_999);
        assert!(top > 0 && top < i128::MAX);
        assert!(fee_of(i128::MIN, 999_999) > i128::MIN);
    }

    #[test]
    fn ceiling_division_is_exact_at_the_extremes() {
        assert_eq!(ceil_div(7, 2), 4);
        assert_eq!(ceil_div(-7, 2), -3);
        assert_eq!(ceil_div(6, 2), 3);
        assert_eq!(ceil_div(i128::MAX, 2), i128::MAX / 2 + 1);
        assert_eq!(ceil_div(i128::MIN, 3), i128::MIN / 3);
    }
}
