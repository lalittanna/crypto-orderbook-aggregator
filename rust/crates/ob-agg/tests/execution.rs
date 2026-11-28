//! Execution planning: routing across venues, fees, partial fills, rounding.
#![allow(clippy::unwrap_used)]

use ob_agg::{Action, Aggregator, VenueConfig, VenueId};
use ob_core::{Level, Notional, OrderBook, Px, Qty};
use ob_sync::{BookMeta, BookPublisher, VenueStatus, book_channel};
use std::time::Duration;

fn lvl(px: i64, qty: i64) -> Level {
    Level::new(Px::from_raw(px), Qty::from_raw(qty).unwrap())
}
fn qty(q: i64) -> Qty {
    Qty::from_raw(q).unwrap()
}

struct Venue {
    bids: Vec<Level>,
    asks: Vec<Level>,
    fee_ppm: u32,
    depth: usize,
    status: VenueStatus,
}

impl Venue {
    fn new(bids: Vec<Level>, asks: Vec<Level>, fee_ppm: u32) -> Self {
        Venue {
            bids,
            asks,
            fee_ppm,
            depth: 50,
            status: VenueStatus::Live,
        }
    }
}

fn build(venues: &[Venue]) -> (Aggregator, Vec<VenueId>, Vec<BookPublisher>) {
    let mut agg = Aggregator::new(Duration::MAX);
    let (mut ids, mut pubs) = (Vec::new(), Vec::new());
    for v in venues {
        let (mut p, r) = book_channel();
        let mut b: OrderBook = OrderBook::new();
        b.replace(&v.bids, &v.asks).unwrap();
        p.publish(
            &b,
            BookMeta {
                update_id: 1,
                exchange_ts: 1_000,
                recv_ns: 0,
                status: v.status,
            },
        );
        ids.push(
            agg.add_venue(
                VenueConfig {
                    name: "v",
                    depth: v.depth,
                    taker_fee_ppm: v.fee_ppm,
                },
                r,
            )
            .unwrap(),
        );
        pubs.push(p);
    }
    agg.refresh();
    (agg, ids, pubs)
}

/// (venue index, qty, limit px, levels) for each child order.
fn children(plan: &ob_agg::ExecutionPlan) -> Vec<(usize, i64, i64, usize)> {
    plan.children()
        .iter()
        .map(|c| (c.venue.index(), c.qty.raw(), c.limit_px.raw(), c.levels))
        .collect()
}

// ---------------------------------------------------------------------------
// Price for volume (no fees)
// ---------------------------------------------------------------------------

#[test]
fn buying_takes_the_cheapest_levels_across_venues() {
    let (agg, _, _) = build(&[
        Venue::new(vec![], vec![lvl(100, 2), lvl(103, 10)], 0),
        Venue::new(vec![], vec![lvl(101, 3), lvl(102, 4)], 0),
    ]);
    // 2 @100 (v0) + 3 @101 (v1) + 4 @102 (v1) + 1 @103 (v0) = 10
    let plan = agg.ask_price_for_volume(qty(10), 0);
    assert_eq!(children(&plan), [(0, 3, 103, 2), (1, 7, 102, 2)]);
    assert_eq!((plan.filled, plan.partial), (qty(10), false));
    assert_eq!(plan.worst_px(), Some(Px::from_raw(103)));
    // gross = 200 + 303 + 408 + 103 = 1014 → VWAP 101.4, rounded up for a buy → 102.
    assert_eq!(plan.gross, Notional::from_raw(1014));
    assert_eq!(plan.vwap(), Some(Px::from_raw(102)));
}

#[test]
fn selling_takes_the_highest_bids_and_rounds_down() {
    let (agg, _, _) = build(&[
        Venue::new(vec![lvl(100, 1), lvl(97, 5)], vec![], 0),
        Venue::new(vec![lvl(99, 2), lvl(98, 2)], vec![], 0),
    ]);
    let plan = agg.bid_price_for_volume(qty(4), 0);
    // 1 @100 (v0) + 2 @99 (v1) + 1 @98 (v1): gross 396 → VWAP 99.0
    assert_eq!(children(&plan), [(0, 1, 100, 1), (1, 3, 98, 2)]);
    assert_eq!(plan.worst_px(), Some(Px::from_raw(98)));
    assert_eq!(plan.vwap(), Some(Px::from_raw(99)));
    // 5 units: gross 495 → 99.0; 6 units adds 97 → 592/6 = 98.67 → rounded down to 98.
    assert_eq!(
        agg.bid_price_for_volume(qty(6), 0).vwap(),
        Some(Px::from_raw(98))
    );
}

#[test]
fn a_level_can_be_partly_used() {
    let (agg, _, _) = build(&[Venue::new(vec![], vec![lvl(100, 10)], 0)]);
    let plan = agg.ask_price_for_volume(qty(3), 0);
    assert_eq!(children(&plan), [(0, 3, 100, 1)]);
}

#[test]
fn not_enough_liquidity_is_a_partial_plan() {
    let (agg, _, _) = build(&[
        Venue::new(vec![], vec![lvl(100, 1)], 0),
        Venue::new(vec![], vec![lvl(101, 2)], 0),
    ]);
    let plan = agg.ask_price_for_volume(qty(5), 0);
    assert_eq!(
        (plan.filled, plan.partial, plan.requested),
        (qty(3), true, qty(5))
    );
    // Both books are shorter than their published depth: what we see is all there is.
    assert!(!plan.may_have_more_depth);
}

#[test]
fn partial_plans_flag_venues_that_may_hold_more_than_they_show() {
    let mut v = Venue::new(vec![], vec![lvl(100, 1), lvl(101, 1)], 0);
    v.depth = 2; // the venue only ever shows 2 levels, and we've used both
    let (agg, _, _) = build(&[v]);
    let plan = agg.ask_price_for_volume(qty(5), 0);
    assert!(plan.partial && plan.may_have_more_depth);
}

#[test]
fn a_full_fill_that_used_up_a_truncated_venue_is_flagged() {
    // Venue 0 shows only 2 levels of its book; venue 1 shows all of its own.
    let mut shown = Venue::new(vec![], vec![lvl(100, 1), lvl(101, 1)], 0);
    shown.depth = 2;
    let (agg, _, _) = build(&[shown, Venue::new(vec![], vec![lvl(102, 5)], 0)]);
    // Buying 3 uses both of venue 0's levels, then venue 1's at 102: venue 0's next
    // level, unseen, might have been cheaper than 102.
    let plan = agg.ask_price_for_volume(qty(3), 0);
    assert!(!plan.partial && plan.may_have_more_depth);
    // Buying 1 leaves venue 0's second level unused: nothing to flag.
    assert!(!agg.ask_price_for_volume(qty(1), 0).may_have_more_depth);
}

#[test]
fn empty_cases() {
    let (agg, _, _) = build(&[Venue::new(vec![lvl(99, 1)], vec![lvl(100, 1)], 0)]);
    let plan = agg.ask_price_for_volume(Qty::ZERO, 0);
    assert!(plan.children().is_empty() && !plan.partial);
    assert_eq!((plan.vwap(), plan.worst_px()), (None, None));
    let (none, _, _) = build(&[]);
    let plan = none.optimal_execution(Action::Buy, qty(1), 0);
    assert!(plan.partial && plan.filled == Qty::ZERO);
}

#[test]
fn unhealthy_venues_are_not_routed_to() {
    let mut down = Venue::new(vec![], vec![lvl(90, 100)], 0);
    down.status = VenueStatus::Syncing;
    let (agg, _, _) = build(&[down, Venue::new(vec![], vec![lvl(100, 5)], 0)]);
    assert_eq!(
        children(&agg.ask_price_for_volume(qty(2), 0)),
        [(1, 2, 100, 1)]
    );
}

#[test]
fn equal_prices_go_to_the_lower_venue_first() {
    let (agg, _, _) = build(&[
        Venue::new(vec![], vec![lvl(100, 1)], 0),
        Venue::new(vec![], vec![lvl(100, 1)], 0),
    ]);
    assert_eq!(
        children(&agg.ask_price_for_volume(qty(1), 0)),
        [(0, 1, 100, 1)]
    );
}

// ---------------------------------------------------------------------------
// Fees
// ---------------------------------------------------------------------------

#[test]
fn fees_can_change_where_to_trade() {
    // Venue 0 is cheaper on price (100.00) but charges 0.06%; venue 1 asks 100.05 with no
    // fee. Effective: 100.06 vs 100.05, so the fee-aware plan buys from venue 1.
    let (agg, _, _) = build(&[
        Venue::new(vec![], vec![lvl(10_000, 1)], 600),
        Venue::new(vec![], vec![lvl(10_005, 1)], 0),
    ]);
    assert_eq!(
        children(&agg.ask_price_for_volume(qty(1), 0)),
        [(0, 1, 10_000, 1)]
    );
    let plan = agg.optimal_execution(Action::Buy, qty(1), 0);
    assert_eq!(children(&plan), [(1, 1, 10_005, 1)]);
    assert_eq!(plan.fees, Notional::from_raw(0));
}

#[test]
fn fees_are_exact_and_rounded_against_us() {
    // Buy 3 @ 1000 on a 550 ppm (0.055%) venue: gross 3000, fee 1.65 → rounded up to 2.
    let (agg, _, _) = build(&[Venue::new(vec![lvl(990, 3)], vec![lvl(1000, 3)], 550)]);
    let buy = agg.optimal_execution(Action::Buy, qty(3), 0);
    assert_eq!(
        (buy.gross, buy.fees),
        (Notional::from_raw(3000), Notional::from_raw(2))
    );
    assert_eq!(buy.children()[0].fee, Notional::from_raw(2));
    // Average including fees: 3002 / 3 = 1000.67 → rounded up to 1001.
    assert_eq!(buy.vwap_including_fees(), Some(Px::from_raw(1001)));
    // Sell 3 @ 990: gross 2970, fee 1.6335 → 2; proceeds 2968 / 3 = 989.33 → rounded down.
    let sell = agg.optimal_execution(Action::Sell, qty(3), 0);
    assert_eq!(sell.fees, Notional::from_raw(2));
    assert_eq!(sell.vwap_including_fees(), Some(Px::from_raw(989)));
}

#[test]
fn equal_fee_adjusted_prices_go_to_the_lower_venue_first() {
    // 10,000 at 0.1% and 10,010 with no fee both cost 10,010 per unit.
    let fee_first = [
        Venue::new(vec![], vec![lvl(10_000, 1)], 1_000),
        Venue::new(vec![], vec![lvl(10_010, 1)], 0),
    ];
    let (agg, _, _) = build(&fee_first);
    let plan = agg.optimal_execution(Action::Buy, qty(1), 0);
    assert_eq!(children(&plan), [(0, 1, 10_000, 1)]);
    let (agg, _, _) = build(&[
        Venue::new(vec![], vec![lvl(10_010, 1)], 0),
        Venue::new(vec![], vec![lvl(10_000, 1)], 1_000),
    ]);
    let plan = agg.optimal_execution(Action::Buy, qty(1), 0);
    assert_eq!(children(&plan), [(0, 1, 10_010, 1)]);
}

#[test]
#[should_panic(expected = "not below 100%")]
fn a_fee_of_100_percent_is_refused() {
    build(&[Venue::new(vec![], vec![lvl(100, 1)], 1_000_000)]);
}

#[test]
#[should_panic(expected = "not below 100%")]
fn changing_a_fee_to_100_percent_is_refused() {
    let (mut agg, ids, _) = build(&[Venue::new(vec![], vec![lvl(100, 1)], 500)]);
    agg.set_taker_fee(ids[0], 1_000_000);
}

#[test]
fn an_unbounded_request_takes_what_exists() {
    let (agg, _, _) = build(&[
        Venue::new(vec![lvl(99, 4)], vec![lvl(100, 2)], 500),
        Venue::new(vec![lvl(98, 1)], vec![lvl(101, 3)], 550),
    ]);
    let buy = agg.optimal_execution(Action::Buy, Qty::MAX, 0);
    assert_eq!((buy.filled, buy.partial), (qty(5), true));
    let sell = agg.optimal_execution(Action::Sell, Qty::MAX, 0);
    assert_eq!((sell.filled, sell.partial), (qty(5), true));
}

#[test]
fn extreme_prices_and_quantities_never_wrap() {
    let (agg, _, _) = build(&[Venue::new(
        vec![lvl(1, i64::MAX)],
        vec![lvl(i64::MAX, i64::MAX)],
        999_999,
    )]);
    let buy = agg.optimal_execution(Action::Buy, Qty::MAX, 0);
    assert_eq!(buy.filled, Qty::MAX);
    assert_eq!(buy.vwap(), Some(Px::from_raw(i64::MAX)));
    assert!(buy.fees.raw() > 0 && buy.fees.raw() < buy.gross.raw());
    // Including fees, the average no longer fits in a price: reported, not wrapped.
    assert_eq!(buy.vwap_including_fees(), None);
    let sell = agg.optimal_execution(Action::Sell, Qty::MAX, 0);
    assert_eq!(sell.vwap(), Some(Px::from_raw(1)));
    assert_eq!(sell.vwap_including_fees(), Some(Px::from_raw(0)));
}
