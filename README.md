# Crypto order book aggregator: a low-latency Rust implementation

A real-time order book aggregator for Binance and Bybit BTCUSDT perpetual futures. It
implements the take-home described in [`docs/ASSIGNMENT.md`](docs/ASSIGNMENT.md) (the
brief, verbatim, with the Java skeleton's interfaces) as a Rust workspace in
[`rust/`](rust/), designed for a Linux host with an isolated core per venue.

**Headline numbers** (development machine, Intel i7-8569U; details in
[`docs/LATENCY.md`](docs/LATENCY.md)):

| | |
|---|---|
| Parse + apply + publish one Binance `depth20` message | **1.5 µs** |
| Parsing alone, against serde_json | **1.36 µs**: 3.3× faster than typed serde, 16× faster than a `Value` tree |
| Read the best bid/ask from another thread | **3.9 ns**, without ever blocking the writer (`Mutex`: 16–57 ns) |
| Fee-aware optimal execution, 1 BTC across both venues | **67 ns** |
| TLS decryption per record (own record layer after rustls's handshake) | **0.18 µs** in place; p99.9 under 0.6 µs (rustls alone: 15–18 µs) |
| Largest Binance full-depth message (25 KB, 1,177 levels) | **37 µs** (SIMD level parser, price-indexed book) |
| Heap allocations per message, hot and error paths | **0**, proven by a test |
| Staleness removed by the real-time top-of-book overlay | Binance's depth-only best bid/ask was wrong **66%** of the time |
| Tests | **317** (+7 ignored live/measurement tests), plus loom, Miri and fuzzing |

## Quick start

```bash
cd rust
cargo test --workspace --release                 # all tests (~1 min)
cargo run --release -p ob-app -- live            # both venues, merged, printed every second; Ctrl-C to stop
```

The toolchain is pinned (`rust/rust-toolchain.toml`); the first `cargo` command installs
it. Excerpt of real output (`ob live --binance-full-depth`, one second of a 60 s run):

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

More:

```bash
cargo run --release -p ob-app -- live --latency --record session.obrec   # per-stage latency histograms; record
cargo run --release -p ob-app -- replay session.obrec                    # deterministic replay, ~1M msgs/s
cargo run --release -p ob-app -- live --binance-full-depth               # 1,024-level Binance book
cargo run --release -p ob-app -- live --pin 2,3 --rt --busy-poll 50      # OS tuning (docs/LINUX.md)
scripts/run-benchmarks.sh                                                 # every benchmark (docs/BENCHMARKING.md)
```

## The assignment, requirement by requirement

| Requirement | Where | Tests |
|---|---|---|
| **OrderBook**: add/remove levels from WebSocket messages | `ob-core` [`OrderBook::apply` / `replace`](rust/crates/ob-core/src/book.rs); venue semantics (snapshot vs delta) in [`ob-parse`](rust/crates/ob-parse/src) | `ob-core` unit tests; property tests against a `BTreeMap` model |
| Sorted levels, best bid/ask | `bids()` / `asks()` best first, `best_bid()` / `best_ask()` | `bids_sort_high_to_low_and_asks_low_to_high` |
| Market impact | [`OrderBook::market_impact`](rust/crates/ob-core/src/book.rs): fill, VWAP, slippage, worst price | `market_impact_walks_levels_best_first` |
| `isCrossed` | `OrderBook::is_crossed` (crossed or locked) | `crossed_and_locked_books_are_detected` |
| **Aggregator**: combine venues | [`ob-agg`](rust/crates/ob-agg/src) over seqlock-published books | `ob-agg/tests/aggregator.rs` |
| Best N levels across all venues | [`Aggregator::best_levels`](rust/crates/ob-agg/src/aggregator.rs): merged, venue-tagged | `best_levels_merge_venues_best_first` |
| Optimal execution path | [`optimal_execution`](rust/crates/ob-agg/src/execution.rs): fee-aware, provably optimal | `optimality.rs` (brute force), `real_execution.rs` |
| Handle disconnections gracefully | [`ob-feed`](rust/crates/ob-feed/src/feed.rs): heartbeats, staleness, resync, backoff with jitter; the venue is excluded at once | `ob-feed/tests/feed.rs` (fake clock), `mock_exchange.rs` (real sockets) |
| Tests: zero-quantity removal | | `zero_quantity_removes_the_level` |
| Tests: repeated updates at one price | | `repeated_updates_at_one_price_keep_the_last_quantity` |
| Tests: crossing | | `crossed_and_locked_books_are_detected`; crossed venues excluded by the aggregator |
| Tests: race conditions | seqlock, SPSC queue | `ob-sync/tests/loom.rs` (model checker), `stress.rs`, `spsc_stress.rs`; `ob-agg/tests/concurrent.rs`; Miri |
| `CONSIDERATIONS.md` | [CONSIDERATIONS.md](CONSIDERATIONS.md) | |

What the skeleton's approach gets wrong, and this fixes:
- Binance `depth20` messages are **snapshots**, not changes: applying them as changes
  leaves stale levels and, within seconds, a crossed book.
- Bybit's `type` (snapshot or delta) and `u` sequencing must drive what is applied.
- Disconnections need a heartbeat, staleness detection and reconnection with backoff.
- Applying levels one at a time lets readers see half-applied messages.

### Java skeleton → Rust

| Java skeleton | Rust |
|---|---|
| `OrderBook.handleOrder(PriceLevel)` | `OrderBook::apply(Side, Level)`; whole messages via `replace` / `apply_to` |
| `getBestBidPrice/Size`, `getBestAskPrice/Size` | `best_bid()` / `best_ask() -> Option<Level>` |
| `isCrossed()` | `is_crossed()` |
| `OrderBookAggregator.getBestBid` / `getBestAsk` | `Aggregator::best_bids` / `best_asks` (one quote per healthy venue) |
| (best N levels) | `Aggregator::best_levels(side, now, &mut out)` |
| `getBidVolumeForPrice` / `getAskVolumeForPrice` | `bid_volume_at_or_above` / `ask_volume_at_or_below` (per venue, with a completeness flag) |
| `getAskPriceForVolume` / `getBidPriceForVolume` | `ask_price_for_volume` / `bid_price_for_volume` |
| `calculateOptimalExecution(Side, qty)` | `optimal_execution(Action::Buy / Sell, qty, now)` (buy takes asks: the action is explicit) |
| `BigDecimal` | `Px` / `Qty`: fixed-point integers scaled per instrument; `Notional` (`i128`) |

## Why Rust

- **The machine code and memory layout of C++,** with no garbage collector, JIT warm-up
  or safepoints. Java can be made fast by avoiding allocation everywhere, but only by
  working against the language, and its tail latency stays worse.
- **Data races are ruled out by the compiler** in safe code. `unsafe` is confined to
  `ob-os` (system calls), `ob-simd` (SIMD loads) and a counting allocator in one test,
  each block with a `SAFETY:` comment (lint-enforced). Every other crate is
  `#![forbid(unsafe_code)]`.
- **The design ports directly to C++:** structure-of-arrays books, a seqlock, fixed-point
  integers, sans-I/O state machines.

## Architecture

```text
 per venue: one thread, spinning on its socket                        any reader thread
┌──────────────────────────────────────────────────────────────────┐
│ ob-net    TCP → rustls handshake → own TLS record layer           │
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

### The crates

One job each, in [`rust/crates/`](rust/crates/). The dependency graph is layered, so the
compiler enforces it (`ob-core` cannot reach the network because it doesn't depend on
it), and `unsafe` is confined to two small crates; every other crate is
`#![forbid(unsafe_code)]`.

| Crate | Job | Start with | `unsafe` |
|---|---|---|---|
| [`ob-core`](rust/crates/ob-core/src) | Fixed-point prices and quantities, instrument specs, the two book types (`no_std`) | `Px`, `Qty`, `InstrumentSpec`, `OrderBook`, `TickBook` | forbidden |
| [`ob-parse`](rust/crates/ob-parse/src) | Binance and Bybit message parsers: no allocation, no serde | `BinanceDepthParser`, `BybitBookParser` | forbidden |
| [`ob-simd`](rust/crates/ob-simd/src) | The SIMD kernel that parses one `["price","qty"]` level | `level` | allowed, each block justified |
| [`ob-sync`](rust/crates/ob-sync/src) | Publishing a book to other threads (seqlock); the SPSC log queue | `book_channel`, `BookReader`, `spsc` | forbidden |
| [`ob-agg`](rust/crates/ob-agg/src) | Cross-venue queries: best prices, best N levels, volume, fee-aware execution | `Aggregator`, `ExecutionPlan` | forbidden |
| [`ob-os`](rust/crates/ob-os/src) | OS tuning: pinning, priority, socket options, each reporting what the OS did | `pin_current_thread`, `Support` | allowed, each block justified |
| [`ob-net`](rust/crates/ob-net/src) | WebSocket codec, TLS (rustls handshake, own record layer), the connection, REST | `WsConnection`, `ConnConfig` | forbidden |
| [`ob-feed`](rust/crates/ob-feed/src) | One feed per venue: the state machine, venue adapters, driver, logging, recording | `Feed`, `Venue`, `driver::run` | forbidden |
| [`ob-app`](rust/crates/ob-app/src) | The `ob` program: live, record, replay | `main.rs` | forbidden |
| [`ob-bench`](rust/crates/ob-bench/src) | The tail-latency harness | `tails` | forbidden |

```text
ob-core ──┬── ob-parse ── ob-simd
          └── ob-sync ── ob-agg
ob-os ── ob-net
ob-feed ── ob-core, ob-parse, ob-sync, ob-net
ob-app, ob-bench ── the crates above
```

[`docs/DESIGN.md`](docs/DESIGN.md) explains each component, the alternatives rejected and
the measurements behind each choice.

## How it's verified

- **Unit and property tests** against simple models (a `BTreeMap` book, brute-force
  execution).
- **Differential testing** of every parser against an independent serde_json
  implementation of the same rules, on recorded, mutated and generated messages; plus
  `cargo-fuzz` targets for the parsers and the WebSocket codec.
- **Concurrency:** loom (every interleaving and weak-memory outcome of the seqlock and the
  queue), stress tests, Miri.
- **The feed state machine** with a fake clock, and a **mock exchange** over real TLS
  sockets: drops, silence, garbage, refused connections, HTTP 429.
- **The TLS record layer** against a real rustls server: every cipher suite on TLS 1.2
  and 1.3, every split point, key updates, session tickets, tampering at every byte.
- **Zero allocations per message,** proven with a counting allocator, over real TLS too.
- **Live cross-checks:** the full-depth book against Binance's own `depth20` (9,291
  levels, 0 persistent mismatches); the overlay on recorded live streams.
- **Mutation testing:** deliberately breaking each rule must fail a test.
- **CI** ([`ci.yml`](.github/workflows/ci.yml)): fmt, clippy, tests in debug and release on
  Linux and macOS, benchmark builds, Miri, loom, fuzz smoke runs, docs.

## Repository layout

```text
README.md, CONSIDERATIONS.md     this page; live-data pitfalls (required by the brief)
docs/                            ASSIGNMENT, DESIGN, LATENCY, LINUX, BENCHMARKING
rust/Cargo.toml                  workspace: lints, release profile
rust/crates/ob-*/                src/, tests/, benches/ (and fuzz/ for ob-parse, ob-net)
rust/scripts/                    run-benchmarks.sh, bench-tails.sh, pgo.sh, tune-linux.sh, …
rust/bench-results/              recorded benchmark runs
```

## Documentation

| Document | What |
|---|---|
| [CONSIDERATIONS.md](CONSIDERATIONS.md) | Pitfalls of live multi-venue order book data (required by the brief), with the evidence for each |
| [docs/DESIGN.md](docs/DESIGN.md) | The architecture; each component's design, the alternatives rejected and the evidence; verification; measurement method |
| [docs/LATENCY.md](docs/LATENCY.md) | Every measured number: per-stage tail latencies, component benchmarks, live runs, how to reproduce |
| [docs/LINUX.md](docs/LINUX.md) | The target platform: colocation, what's in the code for Linux, what to add, the expected impact of each, a day-one checklist |
| [docs/BENCHMARKING.md](docs/BENCHMARKING.md) | Running every benchmark in one command, checking the run, writing up the results |

## Limitations

- **Measured on a laptop over the public internet.** The network (a 234 ms round trip to
  Binance from the development machine) dwarfs everything; real deployment means
  colocation in each venue's region (`docs/LINUX.md` §1).
- **Linux is the target, but no Linux host has run it under load.** The Linux code is
  lint-checked and CI's Ubuntu jobs build and test it; `docs/LINUX.md` lists what is left,
  with labelled estimates.
- **p99.9 on macOS is set by the OS** (thousands of interruptions per second, measured by
  `tails --only jitter`), not by the code. An isolated Linux core is the fix.
- **ARM runs the scalar parser:** the SIMD level kernel is x86-only (same results,
  parsing 11–37% slower).
- **Visible depth is not executable depth:** execution plans are optimistic bounds
  (`CONSIDERATIONS.md` §5).
