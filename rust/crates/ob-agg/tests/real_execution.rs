//! Execution planning on the real recordings, with each venue's real taker fee (Binance
//! USDⓈ-M 0.05%, Bybit 0.055%).
#![allow(clippy::unwrap_used)]

use ob_agg::{Action, Aggregator, PPM, VenueConfig, VenueId};
use ob_core::{InstrumentSpec, OrderBook};
use ob_parse::binance::{BinanceDepthParser, DepthUpdate};
use ob_parse::bybit::{BookMsg, BybitBookParser, Message};
use ob_sync::{BookMeta, BookPublisher, VenueStatus, book_channel};
use std::time::Duration;

const BINANCE: &str = include_str!("../../ob-parse/tests/fixtures/binance_depth20.jsonl");
const BYBIT: &str = include_str!("../../ob-parse/tests/fixtures/bybit_orderbook50.jsonl");

fn spec() -> InstrumentSpec {
    InstrumentSpec::from_steps("0.1", "0.001").unwrap()
}

/// Replays both recordings and returns an aggregator over the final books, with
/// staleness off (the recordings are old).
fn aggregator() -> (Aggregator, VenueId, VenueId, Vec<BookPublisher>) {
    let (mut bn_pub, bn_r) = book_channel();
    let (mut bb_pub, bb_r) = book_channel();
    let mut agg = Aggregator::new(Duration::MAX);
    let bn = agg
        .add_venue(
            VenueConfig {
                name: "binance",
                depth: 20,
                taker_fee_ppm: 500,
            },
            bn_r,
        )
        .unwrap();
    let bb = agg
        .add_venue(
            VenueConfig {
                name: "bybit",
                depth: 50,
                taker_fee_ppm: 550,
            },
            bb_r,
        )
        .unwrap();

    let p = BinanceDepthParser::new(spec(), b"BTCUSDT");
    let (mut book, mut m) = (OrderBook::<64>::new(), DepthUpdate::default());
    for f in BINANCE.lines().skip(1) {
        p.parse(f.as_bytes(), &mut m).unwrap();
        m.apply_to(&mut book).unwrap();
        bn_pub.publish(
            &book,
            BookMeta {
                update_id: m.final_update_id,
                exchange_ts: m.event_time,
                recv_ns: 0,
                status: VenueStatus::Live,
            },
        );
    }
    let p = BybitBookParser::new(spec(), b"orderbook.50.BTCUSDT", b"BTCUSDT");
    let (mut book, mut m) = (OrderBook::<64>::new(), BookMsg::default());
    for f in BYBIT.lines() {
        if p.parse(f.as_bytes(), &mut m).unwrap() == Message::Book {
            m.apply_to(&mut book).unwrap();
            bb_pub.publish(
                &book,
                BookMeta {
                    update_id: m.update_id,
                    exchange_ts: m.ts,
                    recv_ns: 0,
                    status: VenueStatus::Live,
                },
            );
        }
    }
    agg.refresh();
    (agg, bn, bb, vec![bn_pub, bb_pub])
}

fn show(agg: &Aggregator, label: &str, plan: &ob_agg::ExecutionPlan) {
    let s = spec();
    let children: Vec<String> = plan
        .children()
        .iter()
        .map(|c| {
            format!(
                "{} {} up to {} ({} levels)",
                agg.venue(c.venue).unwrap().name,
                s.fmt_qty(c.qty),
                s.fmt_px(c.limit_px),
                c.levels
            )
        })
        .collect();
    eprintln!(
        "{label}: filled {} of {}; vwap {}, with fees {}; fees {} USDT; [{}]{}",
        s.fmt_qty(plan.filled),
        s.fmt_qty(plan.requested),
        plan.vwap().map_or("-".into(), |p| s.fmt_px(p).to_string()),
        plan.vwap_including_fees()
            .map_or("-".into(), |p| s.fmt_px(p).to_string()),
        s.fmt_notional(plan.fees),
        children.join("; "),
        if plan.partial {
            format!(" PARTIAL (more may exist: {})", plan.may_have_more_depth)
        } else {
            String::new()
        },
    );
}

#[test]
fn routing_a_buy_across_the_real_books() {
    let (agg, _bn, _bb, _p) = aggregator();
    let s = spec();
    let best_ask = agg.best_asks(0)[0].px;
    for btc in ["1", "10"] {
        let q = s.parse_qty(btc).unwrap();
        let plan = agg.optimal_execution(Action::Buy, q, 0);
        show(&agg, &format!("buy {btc} BTC"), &plan);
        if !plan.partial {
            assert_eq!(plan.filled, q);
        }
        assert!(plan.vwap().unwrap() >= best_ask);
        assert!(plan.vwap_including_fees().unwrap() > plan.vwap().unwrap());
        assert!(plan.fees.raw() > 0);
        // The fee-aware plan's all-in cost is never worse than routing by price alone.
        let by_price = agg.ask_price_for_volume(q, 0);
        let all_in = |p: &ob_agg::ExecutionPlan| {
            p.gross.raw() * PPM
                + p.children()
                    .iter()
                    .map(|c| c.gross.raw() * i128::from(agg.venue(c.venue).unwrap().taker_fee_ppm))
                    .sum::<i128>()
        };
        assert!(all_in(&plan) <= all_in(&by_price));
    }
}
