//! Is the fee-aware greedy plan really the cheapest? Checked two ways:
//!
//! 1. **Brute force** on small random books: enumerate *every* way of splitting the order
//!    across every level of every venue, and check none is cheaper (after fees) than the
//!    plan. This tests the optimality argument itself, not just the code.
//! 2. **Reference implementation** on larger random books: flatten all levels, sort by
//!    effective price, take greedily; the planner must produce exactly the same plan
//!    (every child order, the totals, the rounded averages and the flags).
#![allow(clippy::unwrap_used)]

use ob_agg::{Action, Aggregator, ExecutionPlan, PPM, VenueConfig};
use ob_core::{Level, OrderBook, Px, Qty};
use ob_sync::{BookMeta, VenueStatus, book_channel};
use proptest::prelude::*;
use std::time::Duration;

#[derive(Clone, Debug)]
struct VenueCase {
    fee_ppm: u32,
    /// Levels per side the venue's stream carries.
    depth: usize,
    levels: Vec<(i64, i64)>, // asks, best first (for sells we mirror them into bids)
}

fn build(venues: &[VenueCase], action: Action) -> Aggregator {
    let mut agg = Aggregator::new(Duration::MAX);
    for v in venues {
        let (mut p, r) = book_channel(); // dropping `p` later is fine: the reader keeps the book alive
        let levels: Vec<Level> = v
            .levels
            .iter()
            .map(|&(px, q)| Level::new(Px::from_raw(px), Qty::from_raw(q).unwrap()))
            .collect();
        let mut b: OrderBook = OrderBook::new();
        match action {
            Action::Buy => b.replace(&[], &levels).unwrap(),
            Action::Sell => {
                let mut bids = levels;
                bids.reverse(); // ascending prices reversed = best (highest) first
                b.replace(&bids, &[]).unwrap();
            }
        }
        p.publish(
            &b,
            BookMeta {
                update_id: 1,
                exchange_ts: 0,
                recv_ns: 0,
                status: VenueStatus::Live,
            },
        );
        agg.add_venue(
            VenueConfig {
                name: "v",
                depth: v.depth,
                taker_fee_ppm: v.fee_ppm,
            },
            r,
        )
        .unwrap();
    }
    agg.refresh();
    agg
}

/// Total cost of a plan × 10^6, exactly: Σ gross × (10^6 ± fee). For a sell this is the
/// negated proceeds, so "smaller is better" in both cases.
fn plan_cost(plan: &ExecutionPlan, venues: &[VenueCase], action: Action) -> i128 {
    plan.children()
        .iter()
        .map(|c| {
            let fee = i128::from(venues[c.venue.index()].fee_ppm);
            match action {
                Action::Buy => c.gross.raw() * (PPM + fee),
                Action::Sell => -(c.gross.raw() * (PPM - fee)),
            }
        })
        .sum()
}

/// Cost of one allocation (x_l units from each level), same convention.
fn allocation_cost(alloc: &[(i64, i64, i128)], action: Action) -> i128 {
    alloc
        .iter()
        .map(|&(px, x, fee)| {
            let g = i128::from(px) * i128::from(x);
            match action {
                Action::Buy => g * (PPM + fee),
                Action::Sell => -(g * (PPM - fee)),
            }
        })
        .sum()
}

/// The cheapest cost over every allocation summing to `target` (None if impossible).
fn brute_force(levels: &[(i64, i64, i128)], target: i64, action: Action) -> Option<i128> {
    fn go(
        levels: &[(i64, i64, i128)],
        i: usize,
        left: i64,
        chosen: &mut Vec<(i64, i64, i128)>,
        best: &mut Option<i128>,
        action: Action,
    ) {
        if i == levels.len() {
            if left == 0 {
                let c = allocation_cost(chosen, action);
                if best.is_none_or(|b| c < b) {
                    *best = Some(c);
                }
            }
            return;
        }
        let (px, q, fee) = levels[i];
        for x in 0..=q.min(left) {
            chosen.push((px, x, fee));
            go(levels, i + 1, left - x, chosen, best, action);
            chosen.pop();
        }
    }
    let mut best = None;
    go(levels, 0, target, &mut Vec::new(), &mut best, action);
    best
}

fn small_venue() -> impl Strategy<Value = VenueCase> {
    // Prices close together (so fees matter), a few levels with small quantities.
    (
        prop::sample::select(vec![0_u32, 200, 500, 550, 1000, 5000]),
        prop::collection::btree_map(1_000_i64..1_012, 1_i64..4, 1..3),
    )
        .prop_map(|(fee_ppm, m)| VenueCase {
            fee_ppm,
            depth: 64,
            levels: m.into_iter().collect(),
        })
}

/// Sometimes the stream's depth is at most the levels shown: the venue is truncated.
fn venue() -> impl Strategy<Value = VenueCase> {
    (
        0_u32..2_000,
        1_usize..50,
        prop::collection::btree_map(9_000_i64..11_000, 1_i64..1_000, 0..40),
    )
        .prop_map(|(fee_ppm, depth, m)| VenueCase {
            fee_ppm,
            depth,
            levels: m.into_iter().collect(),
        })
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![Just(Action::Buy), Just(Action::Sell)]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 3_000, ..ProptestConfig::default() })]

    #[test]
    fn no_split_of_the_order_is_cheaper_than_the_plan(
        venues in prop::collection::vec(small_venue(), 1..4),
        action in action(),
        pick in any::<prop::sample::Index>(),
    ) {
        let flat: Vec<(i64, i64, i128)> = venues.iter()
            .flat_map(|v| v.levels.iter().map(move |&(p, q)| (p, q, i128::from(v.fee_ppm))))
            .collect();
        let total: i64 = flat.iter().map(|l| l.1).sum();
        let target = i64::try_from(pick.index(usize::try_from(total).unwrap() + 1)).unwrap(); // 0..=total
        let agg = build(&venues, action);
        let plan = agg.optimal_execution(action, Qty::from_raw(target).unwrap(), 0);
        prop_assert_eq!(plan.filled.raw(), target);
        let best = brute_force(&flat, target, action).unwrap();
        prop_assert_eq!(plan_cost(&plan, &venues, action), best, "greedy is not optimal");
    }

    #[test]
    fn planner_matches_a_sort_based_reference(
        venues in prop::collection::vec(venue(), 0..5),
        action in action(),
        target in 0_i64..60_000,
        with_fees in any::<bool>(),
    ) {
        let agg = build(&venues, action);
        let q = Qty::from_raw(target).unwrap();
        let plan = match (with_fees, action) {
            (true, _) => agg.optimal_execution(action, q, 0),
            (false, Action::Buy) => agg.ask_price_for_volume(q, 0),
            (false, Action::Sell) => agg.bid_price_for_volume(q, 0),
        };
        // Reference: every level of every venue, sorted by (effective price, venue, level).
        let mut all: Vec<(i128, usize, usize, i64, i64)> = Vec::new();
        for (vi, v) in venues.iter().enumerate() {
            let fee = if with_fees { i128::from(v.fee_ppm) } else { 0 };
            // Levels in the order the venue's book holds them (best first).
            let ordered: Vec<(i64, i64)> = match action {
                Action::Buy => v.levels.clone(),
                Action::Sell => v.levels.iter().rev().copied().collect(),
            };
            for (li, &(px, qty)) in ordered.iter().enumerate() {
                let key = match action {
                    Action::Buy => i128::from(px) * (PPM + fee),
                    Action::Sell => -(i128::from(px) * (PPM - fee)),
                };
                all.push((key, vi, li, px, qty));
            }
        }
        all.sort();
        // Per venue: (qty, limit, levels, gross, levels used up).
        let mut per = vec![(0_i64, 0_i64, 0_usize, 0_i128, 0_usize); venues.len()];
        let mut left = target;
        for &(_, vi, _, px, qty) in &all {
            if left == 0 { break; }
            let take = left.min(qty);
            left -= take;
            let p = &mut per[vi];
            *p = (p.0 + take, px, p.2 + 1, p.3 + i128::from(px) * i128::from(take), p.4 + usize::from(take == qty));
        }
        let fee_of = |vi: usize, gross: i128| {
            let ppm = if with_fees { i128::from(venues[vi].fee_ppm) } else { 0 };
            (gross * ppm + PPM - 1).div_euclid(PPM) // rounded up
        };
        let want: Vec<(usize, i64, i64, usize, i128, i128)> = per.iter().enumerate()
            .filter(|(_, p)| p.0 > 0)
            .map(|(i, p)| (i, p.0, p.1, p.2, p.3, fee_of(i, p.3)))
            .collect();
        let got: Vec<(usize, i64, i64, usize, i128, i128)> = plan.children().iter()
            .map(|c| (c.venue.index(), c.qty.raw(), c.limit_px.raw(), c.levels, c.gross.raw(), c.fee.raw()))
            .collect();
        prop_assert_eq!(&got, &want);

        let filled: i64 = want.iter().map(|w| w.1).sum();
        let gross: i128 = want.iter().map(|w| w.4).sum();
        let fees: i128 = want.iter().map(|w| w.5).sum();
        prop_assert_eq!((plan.filled.raw(), plan.gross.raw(), plan.fees.raw()), (filled, gross, fees));
        prop_assert_eq!(plan.partial, left > 0);
        // Averages rounded against the trader: up for a buy, down for a sell.
        let average = |total: i128| (filled > 0).then(|| {
            let (q, floor) = (i128::from(filled), total.div_euclid(i128::from(filled)));
            let up = action == Action::Buy && total.rem_euclid(q) != 0;
            i64::try_from(floor + i128::from(up)).unwrap()
        });
        let all_in = if action == Action::Buy { gross + fees } else { gross - fees };
        prop_assert_eq!(plan.vwap().map(Px::raw), average(gross));
        prop_assert_eq!(plan.vwap_including_fees().map(Px::raw), average(all_in));
        // Every shown level used up on a venue whose stream shows only part of its book.
        let more = venues.iter().zip(&per).any(|(v, p)| v.levels.len() >= v.depth && p.4 == v.levels.len());
        prop_assert_eq!(plan.may_have_more_depth, more);
    }
}
