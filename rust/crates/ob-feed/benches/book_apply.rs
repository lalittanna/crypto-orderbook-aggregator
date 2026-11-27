//! The full-depth book's data structure, A/B on recorded data: the sorted-array
//! `OrderBook<1024>` against the price-indexed `TickBook<1024>`.
//!
//! * `full_depth_apply`: a recorded REST snapshot (1,000 levels a side), then the 100 diff
//!   events after it, ignoring levels beyond the snapshot's range as full-depth mode
//!   does. Parsing is done beforehand.
//! * `full_depth_read`: the resulting book's best [`DEPTH`] levels on each side, read
//!   best-first as publishing reads them.
//!
//! Run: `cargo bench -p ob-feed --bench book_apply`
#![allow(clippy::unwrap_used, missing_docs)]

use std::hint::black_box;
use std::time::Duration;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use ob_core::{BookLevels, InstrumentSpec, Level, OrderBook, Px, Side, TickBook};
use ob_feed::full_depth::FULL_CAP;
use ob_parse::binance::{BinanceDepthParser, DepthUpdate};
use ob_sync::DEPTH;

const SNAPSHOT: &str = include_str!("../../ob-parse/tests/fixtures/binance_full_snapshot.json");
const DIFFS: &str = include_str!("../../ob-parse/tests/fixtures/binance_full_diffs.jsonl");

struct Data {
    bids: Vec<Level>,
    asks: Vec<Level>,
    /// Per diff event: (side, level), in message order.
    events: Vec<Vec<(Side, Level)>>,
    floor: Px,
    ceiling: Px,
}

fn data() -> Data {
    let spec = InstrumentSpec::from_steps("0.1", "0.001").unwrap();
    let p = BinanceDepthParser::new(spec, b"BTCUSDT");
    let (mut bids, mut asks) = (Vec::new(), Vec::new());
    p.parse_rest_snapshot(SNAPSHOT.as_bytes(), |side, l| {
        match side {
            Side::Bid => bids.push(l),
            Side::Ask => asks.push(l),
        }
        true
    })
    .unwrap();
    let mut m = DepthUpdate::default();
    let events = DIFFS
        .lines()
        .map(|l| {
            p.parse(l.as_bytes(), &mut m).unwrap();
            let b = m.bids.as_slice().iter().map(|&l| (Side::Bid, l));
            let a = m.asks.as_slice().iter().map(|&l| (Side::Ask, l));
            b.chain(a).collect()
        })
        .collect();
    let floor = bids.last().unwrap().px;
    let ceiling = asks.last().unwrap().px;
    Data {
        bids,
        asks,
        events,
        floor,
        ceiling,
    }
}

fn known(d: &Data, side: Side, l: Level) -> bool {
    match side {
        Side::Bid => l.px >= d.floor,
        Side::Ask => l.px <= d.ceiling,
    }
}

fn bench(c: &mut Criterion) {
    let d = data();
    let n: usize = d.events.iter().map(Vec::len).sum();
    let mut g = c.benchmark_group("full_depth_apply");
    g.throughput(Throughput::Elements(n as u64));
    g.bench_function("sorted arrays (OrderBook<1024>)", |b| {
        b.iter_batched_ref(
            || {
                let mut book: Box<OrderBook<FULL_CAP>> = Box::new(OrderBook::new());
                book.replace(&d.bids, &d.asks).unwrap();
                book
            },
            |book| {
                for ev in &d.events {
                    for &(side, l) in ev {
                        if known(&d, side, l) {
                            black_box(book.apply(side, l));
                        }
                    }
                }
            },
            BatchSize::LargeInput,
        );
    });
    let tick = InstrumentSpec::from_steps("0.1", "0.001").unwrap().tick();
    g.bench_function("price-indexed (TickBook<1024>)", |b| {
        b.iter_batched_ref(
            || {
                let mut book: Box<TickBook<FULL_CAP>> = Box::new(TickBook::new(tick));
                book.replace(&d.bids, &d.asks).unwrap();
                book
            },
            |book| {
                for ev in &d.events {
                    for &(side, l) in ev {
                        if known(&d, side, l) {
                            black_box(book.apply(side, l));
                        }
                    }
                }
            },
            BatchSize::LargeInput,
        );
    });
    g.finish();
}

/// Applies the snapshot and every event, as `full_depth_apply` does.
fn build<B>(d: &Data, mut book: B, apply: impl Fn(&mut B, Side, Level)) -> B {
    for ev in &d.events {
        for &(side, l) in ev {
            if known(d, side, l) {
                apply(&mut book, side, l);
            }
        }
    }
    book
}

/// The best `DEPTH` levels of each side, best first, as publishing reads them.
fn read(book: &impl BookLevels) -> i64 {
    let bids = book.bid_levels().take(DEPTH);
    let asks = book.ask_levels().take(DEPTH);
    bids.chain(asks).map(|l| l.qty.raw()).sum()
}

fn bench_read(c: &mut Criterion) {
    let d = data();
    let mut sorted: Box<OrderBook<FULL_CAP>> = Box::new(OrderBook::new());
    sorted.replace(&d.bids, &d.asks).unwrap();
    let sorted = build(&d, sorted, |b, side, l| {
        b.apply(side, l);
    });
    let tick = InstrumentSpec::from_steps("0.1", "0.001").unwrap().tick();
    let mut indexed: Box<TickBook<FULL_CAP>> = Box::new(TickBook::new(tick));
    indexed.replace(&d.bids, &d.asks).unwrap();
    let indexed = build(&d, indexed, |b, side, l| {
        b.apply(side, l);
    });
    // Both books hold the same levels, so both reads add up the same quantities.
    assert_eq!(read(&*sorted), read(&*indexed));

    let mut g = c.benchmark_group("full_depth_read");
    g.throughput(Throughput::Elements(2 * DEPTH as u64));
    g.bench_function("sorted arrays (OrderBook<1024>)", |b| {
        b.iter(|| read(black_box(&*sorted)));
    });
    g.bench_function("price-indexed (TickBook<1024>)", |b| {
        b.iter(|| read(black_box(&*indexed)));
    });
    g.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(3))
        .sample_size(50);
    targets = bench, bench_read
}
criterion_main!(benches);
