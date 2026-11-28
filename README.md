# Crypto order book aggregator

A low-latency, real-time order book aggregator for Binance and Bybit BTCUSDT perpetual
futures, written in Rust. It implements the brief in
[`docs/ASSIGNMENT.md`](docs/ASSIGNMENT.md) as a Rust workspace in [`rust/`](rust/),
designed for a Linux host with an isolated core per venue.

## Key numbers

Measured on an Intel Core i7-8569U under macOS. Full tables and method are in
[`docs/LATENCY.md`](docs/LATENCY.md).

| | |
|---|---|
| Parse, apply and publish one Binance `depth20` message | **1.5 µs** |
| Read the best bid and ask from another thread | **3.9 ns** |
| Fee-aware optimal execution, 1 BTC across both venues | **67 ns** |
| TLS decryption per record | **0.18 µs** (p99.9 under 0.6 µs) |
| Largest Binance full-depth message (25 KB, 1,177 levels) | **37 µs** |
| Heap allocations per message | **0**, on hot and error paths (tested) |
| Tests | **328** (+7 ignored live and measurement tests), plus loom, Miri and fuzzing |

## Quick start

```bash
cd rust
cargo test --workspace --release                 # all tests (~1 min)
cargo run --release -p ob-app -- live            # both venues, merged, printed every second
```

The toolchain is pinned in `rust/rust-toolchain.toml` and installed by the first `cargo`
command. Sample output of `ob live --binance-full-depth`:

```text
── t=  30s ──────────────────────────────────────────────────────────────
binance  Live           bid   60356.8 × 5.106    ask   60356.9 × 4.116    age    93 ms   51 upd/s
bybit    Live           bid   60357.5 × 1.831    ask   60357.6 × 1.021    age    11 ms   56 upd/s
best bid 60357.5 × 1.831 (bybit)   best ask 60356.9 × 4.116 (binance)   ← the venues cross (fees exceed the gap)
buy   1 BTC: avg 60356.9, incl. fees 60387.1  via binance 1
sell  1 BTC: avg 60356.8, incl. fees 60326.6  via binance 1
buy  25 BTC: avg 60362.4, incl. fees 60393.2  via binance 19.91 + bybit 5.09
sell 25 BTC: avg 60354.4, incl. fees 60323.2  via binance 16.294 + bybit 8.706
```

Other modes:

```bash
cargo run --release -p ob-app -- live --latency --record session.obrec   # per-stage latency histograms, recorded
cargo run --release -p ob-app -- replay session.obrec                    # deterministic replay
cargo run --release -p ob-app -- live --binance-full-depth               # 1,024-level Binance book
cargo run --release -p ob-app -- live --pin 2,3 --rt --busy-poll 50      # OS tuning (docs/LINUX.md)
scripts/run-benchmarks.sh                                                 # every benchmark (docs/BENCHMARKING.md)
```

## The brief, requirement by requirement

| Requirement | Implementation | Tests | Benchmark |
|---|---|---|---|
| **OrderBook**: add and remove levels from WebSocket messages | [`OrderBook::apply` / `replace`](rust/crates/ob-core/src/book.rs); per-venue snapshot and delta rules in [`ob-parse`](rust/crates/ob-parse/src) | `ob-core` unit tests; property tests against a `BTreeMap` model | `ob-core/benches/book.rs`; `ob-feed/benches/pipeline.rs` |
| Sorted levels, best bid and ask | `bids()` / `asks()` best first; `best_bid()` / `best_ask()` | `bids_sort_high_to_low_and_asks_low_to_high` | `ob-sync/benches/sync.rs` (`read_top`) |
| Market impact | [`OrderBook::market_impact`](rust/crates/ob-core/src/book.rs): filled quantity, VWAP, slippage, worst price | `market_impact_walks_levels_best_first`, `market_impact_rounds_against_the_taker` | – |
| `isCrossed` | `OrderBook::is_crossed` (crossed or locked) | `crossed_and_locked_books_are_detected` | – |
| **Aggregator**: combine venues | [`ob-agg`](rust/crates/ob-agg/src) over seqlock-published books | `ob-agg/tests/aggregator.rs`, `model.rs` | `ob-agg/benches/agg.rs` (`aggregator`) |
| Best N levels across venues | [`Aggregator::best_levels`](rust/crates/ob-agg/src/aggregator.rs): merged, tagged by venue | `best_levels_merge_venues_best_first`; `model.rs` | `tails` reader section |
| Optimal execution path | [`optimal_execution`](rust/crates/ob-agg/src/execution.rs): fee-aware, optimal over visible depth | `optimality.rs` (brute force), `execution.rs`, `real_execution.rs` | `ob-agg/benches/agg.rs` (`execution`) |
| Handle disconnections | [`ob-feed`](rust/crates/ob-feed/src/feed.rs): heartbeats, staleness, resync, backoff with jitter; the venue is excluded at once | `ob-feed/tests/feed.rs` (fake clock), `mock_exchange.rs` (real sockets) | – |
| Test: zero quantity removes a level | | `zero_quantity_removes_the_level` | |
| Test: repeated updates at one price | | `repeated_updates_at_one_price_keep_the_last_quantity` | |
| Test: crossed books | | `crossed_and_locked_books_are_detected`; crossed venues excluded by the aggregator | |
| Test: race conditions | seqlock, SPSC queue | `ob-sync/tests/loom.rs` (model checker), `stress.rs`, `spsc_stress.rs`; `ob-agg/tests/concurrent.rs`; Miri | `ob-sync/benches/sync.rs` (`contended`) |
| `CONSIDERATIONS.md` | [CONSIDERATIONS.md](CONSIDERATIONS.md) | | |

Points the skeleton leaves open, and how they are handled:
- Binance `depth20` messages are **snapshots**: each one replaces the book.
- Bybit's `type` (snapshot or delta) and `u` sequence number decide what is applied.
- A whole message is applied privately and then published, so readers never see half of
  one.
- Disconnections are detected by heartbeat and staleness, and repaired by resync or
  reconnection with backoff.

### Skeleton interface → Rust

| Skeleton | Rust |
|---|---|
| `OrderBook.handleOrder(PriceLevel)` | `OrderBook::apply(Side, Level)`; whole messages via `replace` / `apply_to` |
| `getBestBidPrice/Size`, `getBestAskPrice/Size` | `best_bid()` / `best_ask() -> Option<Level>` |
| `isCrossed()` | `is_crossed()` |
| `OrderBookAggregator.getBestBid` / `getBestAsk` | `Aggregator::best_bids` / `best_asks` (one quote per healthy venue) |
| (best N levels) | `Aggregator::best_levels(side, now, &mut out)` |
| `getBidVolumeForPrice` / `getAskVolumeForPrice` | `bid_volume_at_or_above` / `ask_volume_at_or_below` (per venue, with a completeness flag) |
| `getAskPriceForVolume` / `getBidPriceForVolume` | `ask_price_for_volume` / `bid_price_for_volume` |
| `calculateOptimalExecution(Side, qty)` | `optimal_execution(Action::Buy / Sell, qty, now)` |
| `BigDecimal` | `Px` / `Qty`: fixed-point integers scaled per instrument; `Notional` (`i128`) |

## Why Rust

- **Native code and explicit memory layout,** with no garbage collector, JIT warm-up or
  safepoints.
- **Data races are compile errors** in safe code. `unsafe` is confined to `ob-os` (system
  calls) and `ob-simd` (SIMD loads), each block with a `SAFETY:` comment (lint-enforced).
  Every other crate is `#![forbid(unsafe_code)]`.

## Architecture

```text
 per venue: one thread, spinning on its socket                        any reader thread
┌──────────────────────────────────────────────────────────────────┐
│ ob-net    TCP → rustls handshake → TLS record layer               │
│           (AES-GCM in place) → zero-copy WebSocket decoder        │
│ ob-parse  fixed-schema JSON scanner, decimals parsed in the scan; │
│           one whole price level per SIMD call (ob-simd)           │
│ ob-core   OrderBook (sorted arrays, 20–50 levels)                 │
│           TickBook (price-indexed, ~1,000 levels: full depth)     │
│ ob-feed   sans-I/O state machine: subscribe, sequence, resync,    │
│           heartbeat, backoff; top-of-book overlay; full depth     │
│ ob-sync   seqlock publish: levels + health in one write ──────────┼──▶ ob-agg Aggregator
│           SPSC queue of 32-byte binary log records ───────────────┼──▶ logger thread
└──────────────────────────────────────────────────────────────────┘
 ob-app: the `ob` binary (live / record / replay)    ob-os: pinning, priority, socket options
 ob-bench: the tail-latency harness (`tails`)
```

### Crates

| Crate | Job | Start with |
|---|---|---|
| [`ob-core`](rust/crates/ob-core/src) | Fixed-point prices and quantities, instrument specs, the two book types (`no_std`) | `Px`, `Qty`, `InstrumentSpec`, `OrderBook`, `TickBook` |
| [`ob-parse`](rust/crates/ob-parse/src) | Binance and Bybit message parsers: no allocation, no serde | `BinanceDepthParser`, `BybitBookParser` |
| [`ob-simd`](rust/crates/ob-simd/src) | The SIMD kernel that parses one `["price","qty"]` level | `level` |
| [`ob-sync`](rust/crates/ob-sync/src) | Publishing a book to other threads (seqlock); the SPSC log queue | `book_channel`, `BookReader`, `spsc` |
| [`ob-agg`](rust/crates/ob-agg/src) | Cross-venue queries: best prices, best N levels, volume, fee-aware execution | `Aggregator`, `ExecutionPlan` |
| [`ob-os`](rust/crates/ob-os/src) | OS tuning: pinning, priority, socket options, each reporting what the OS did | `pin_current_thread`, `Support` |
| [`ob-net`](rust/crates/ob-net/src) | WebSocket codec, TLS (rustls handshake, own record layer), the connection, REST | `WsConnection`, `ConnConfig` |
| [`ob-feed`](rust/crates/ob-feed/src) | One feed per venue: state machine, venue adapters, driver, logging, recording | `Feed`, `Venue`, `driver::run` |
| [`ob-app`](rust/crates/ob-app/src) | The `ob` program: live, record, replay | `main.rs` |
| [`ob-bench`](rust/crates/ob-bench/src) | The tail-latency harness | `tails` |

```text
ob-core ──┬── ob-parse ── ob-simd
          └── ob-sync ── ob-agg
ob-os ── ob-net
ob-feed ── ob-core, ob-parse, ob-sync, ob-net
ob-app, ob-bench ── the crates above
```

## Verification

- **Unit and property tests** against simple models (a `BTreeMap` book, brute-force
  execution).
- **Differential testing** of every parser against an independent serde_json
  implementation, on recorded, mutated and generated messages; `cargo-fuzz` targets for
  the parsers and the WebSocket codec.
- **Concurrency:** loom (every interleaving of the seqlock and the queue), stress tests,
  Miri.
- **The feed state machine** with a fake clock, and a **mock exchange** over real TLS
  sockets: drops, silence, garbage, refused connections, HTTP 429.
- **The TLS record layer** against a real rustls server: every cipher suite on TLS 1.2
  and 1.3, every split point, key updates, session tickets, tampering at every byte.
- **Zero allocations per message,** checked with a counting allocator, over real TLS too.
- **Live cross-checks:** the full-depth book against Binance's own `depth20`; the
  top-of-book overlay on recorded live streams.
- **Mutation testing** with cargo-mutants.
- **CI** ([`ci.yml`](.github/workflows/ci.yml)): fmt, clippy, tests in debug and release on
  Linux and macOS, benchmark builds, Miri, loom, fuzz smoke runs, docs.

## Repository layout

```text
README.md, CONSIDERATIONS.md     this page; pitfalls of live multi-venue data
docs/                            ASSIGNMENT, DESIGN, LATENCY, LINUX, BENCHMARKING
rust/Cargo.toml                  workspace: lints, release profile
rust/crates/ob-*/                src/, tests/, benches/ (and fuzz/ for ob-parse, ob-net)
rust/scripts/                    run-benchmarks.sh, bench-tails.sh, pgo.sh, tune-linux.sh, …
rust/bench-results/              recorded benchmark runs
```

| Document | Contents |
|---|---|
| [CONSIDERATIONS.md](CONSIDERATIONS.md) | Pitfalls of live multi-venue order book data, and how each is handled |
| [docs/DESIGN.md](docs/DESIGN.md) | Each component's design and the reasons for it; verification; measurement method |
| [docs/LATENCY.md](docs/LATENCY.md) | Measured latencies: per stage, per component, live |
| [docs/LINUX.md](docs/LINUX.md) | Running on Linux: location, host tuning, flags, checks, planned I/O work |
| [docs/BENCHMARKING.md](docs/BENCHMARKING.md) | Running every benchmark and checking the run |

## Limitations

- **Network latency dominates** everything measured here; production deployment means
  colocation in each venue's region ([`docs/LINUX.md`](docs/LINUX.md), section 1).
- **Linux is the target, but not yet measured under load.** CI's Ubuntu jobs build and
  test the Linux code; `docs/LINUX.md` lists what remains.
- **p99.9 on macOS is set by OS interruptions**, not by the code; an isolated Linux core
  removes them.
- **ARM runs the scalar parser:** the SIMD level kernel is x86-only (same results,
  parsing 11–37% slower).
- **Visible depth is not executable depth:** execution plans are optimistic bounds
  ([CONSIDERATIONS.md](CONSIDERATIONS.md), section 5).
