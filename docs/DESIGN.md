# Design

How the aggregator is built, and why. Measured figures are in
[`LATENCY.md`](LATENCY.md).

## 1. Overview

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

| Crate | Job | `unsafe` |
|---|---|---|
| `ob-core` | Fixed-point prices and quantities, instrument specs, the two book types. `no_std` | forbidden |
| `ob-parse` | Binance and Bybit message parsers (no allocation, no serde) | forbidden |
| `ob-simd` | The SSSE3/SSE4.1 kernel that parses one `["price","qty"]` level | allowed, every block justified |
| `ob-sync` | Seqlock book publication; the SPSC log queue | forbidden |
| `ob-agg` | Cross-venue queries: best prices, best N levels, volume, fee-aware execution | forbidden |
| `ob-net` | WebSocket codec, TLS (rustls handshake, own record layer), the connection, REST GET | forbidden |
| `ob-os` | OS calls for latency tuning, each reporting what the OS did | allowed, every block justified |
| `ob-feed` | Venue adapters, the feed state machine, its driver, logging, probes, recording | forbidden |
| `ob-app` | The `ob` command-line program | forbidden |
| `ob-bench` | The tail-latency harness | forbidden |

The dependency graph enforces the layering: `ob-core` cannot reach the network because it
doesn't depend on it, and each crate is tested and benchmarked on its own. Every `unsafe`
block carries a `// SAFETY:` comment (`clippy::undocumented_unsafe_blocks` is denied).

### Threads

| Thread | Does | Never does |
|---|---|---|
| One feed thread per venue | socket → TLS → WebSocket → parse → book → publish; pushes binary log records | format text, print, lock, block, allocate per message |
| Logger | pops log records, formats them, writes them to stderr | touch a socket or a book |
| Readers (the `ob` main thread, or a strategy) | `refresh()` the aggregator, query it | block or slow a feed |

A reconnect, TLS handshake or REST fetch happens on that venue's thread only, so a slow
venue cannot delay the other.

## 2. Principles

1. **One writer per book; build privately, publish atomically.** A whole message is
   applied to a private book, then published in one seqlock write. Readers see the book
   before or after a message, never half of one.
2. **No allocation per message,** on the hot path and on the error, resync and reconnect
   paths, checked by a test with a counting allocator.
3. **Exact numbers.** Prices and quantities are integers scaled per instrument. A value
   that doesn't fit the instrument (off tick, off lot, too precise) is **rejected, never
   rounded**.
4. **Sans-I/O logic.** The WebSocket codec and the feed state machine take bytes and the
   time as inputs and return decisions, so every rule is testable with a fake clock; only
   a thin driver touches sockets.
5. **Every performance choice is measured** with interleaved A/B runs.
6. **Linux is the target.** Where a Linux facility has no macOS equivalent, the code asks
   for it and reports what it got ([`LINUX.md`](LINUX.md)).

## 3. Components

### 3.1 Fixed-point numbers (`ob-core`: `Px`, `Qty`, `InstrumentSpec`)

- **Newtypes over `i64`** (`#[repr(transparent)]`, `Copy`, `Ord`): a comparison is one
  instruction, and the type system keeps prices and quantities apart. Notionals are
  `i128`.
- **The scale belongs to the instrument.** `InstrumentSpec::from_steps("0.1", "0.001")`
  picks the coarsest scale that represents every valid value, so large-supply and
  18-decimal tokens fit as well as BTC.
- **`Qty` is signed, but never negative by construction:** checked constructors turn a
  would-be underflow into an error rather than a large wrong number.
- **Arithmetic is checked in every build.** Bad data from outside → an error value; a
  broken internal invariant → panic (with `panic = "abort"`).
- **Errors are one byte and classified** (`ErrorClass`): `Malformed` (not a number),
  `SpecMismatch` (a number the instrument can't hold), `Invalid` (for example a negative
  quantity). What happens next depends on the stream: a snapshot stream (Binance
  `depth20`) drops the message, a delta stream (Bybit) resyncs. A message is never partly
  applied.
- **Instrument settings are fixed at start-up** (`ob-app`'s `btcusdt()`: tick 0.1, lot
  0.001 on both venues). A changed tick or lot shows up as `SpecMismatch` rejections
  (Binance) or resyncs (Bybit).
- **No hardware divide in the tick check:** a precomputed multiplicative inverse
  (`divisor.rs`) tests divisibility with a multiply and a compare.

**Alternatives:** `f64` is inexact; a decimal library carries a scale per value and
compares more slowly; a const-generic scale needs instruments known at compile time.

### 3.2 Order books (`ob-core`)

**`OrderBook<CAP>`: sorted arrays, for the 20–50-level streams.**
- Prices and quantities in separate fixed arrays (structure of arrays), **best level
  last**, so most updates (which hit the top) shift little. The side is a const generic:
  one implementation, no run-time branch on side.
- `apply` overwrites, inserts, removes, or reports `OutOfDepth`; a full side drops its
  worst level. `replace` validates a whole snapshot before writing it, so a bad snapshot
  leaves the book unchanged. `clear` is O(1).
- Search is a standard binary search, which was fastest on whole updates with a realistic
  top-heavy distribution.
- Capacity is **at least twice the stream's depth**: a Bybit 50-level delta can carry up
  to 67 levels on one side (deletions and their replacements). A regression test pins
  this.

**`TickBook<CAP>`: price-indexed, for Binance full depth (~1,000 levels).**
- At 1,000 levels, shifting sorted arrays dominates the cost of large messages.
- A circular window of 8,192 ticks per side (quantity per tick plus an occupancy bitmap):
  update, insert and remove are O(1); the next best price is found by scanning the bitmap
  64 ticks per word. ~130 KB, allocated once.
- Publishing reads up to 256 levels per side best-first: the iterator keeps the current
  bitmap word and takes its set bits one at a time.
- The window never re-centres, so a market move causes no copy spike. Exactness is kept
  by the full-depth feed's **known-region boundary** (section 3.7): a level the window
  can't hold bounds the region instead of being lost.
- Both books implement `BookLevels`, so publishing and the aggregator are shared.

**Alternatives:** a B-tree or skip list allocates and chases pointers; a re-centred
ladder has a latency spike on a large move.

### 3.3 Parsing (`ob-parse`, `ob-simd`)

**A fixed-schema, pull-style JSON scanner.**
- The parser asks for exactly what the message must contain ("a key", "a u64", "a quoted
  decimal"). Unknown fields are skipped, and skipping validates the full RFC 8259
  grammar. Known fields may appear at most once, in any order, and are type-checked.
- No recursion: nesting is tracked in a 128-bit stack. Every read is bounds-checked, so
  malformed input is an error, never a panic.
- Decimals are parsed **during** the string scan, straight into fixed point with the tick
  and lot checks. A trailing zero beyond the tick (`"60236.90"` for a 0.1 tick) is
  accepted exactly.
- Output goes into reused buffers: no allocation.
- Documented limits: escapes are validated but not decoded (venues never escape keys or
  numbers); UTF-8 inside strings is validated by the WebSocket layer.

**Venue rules.**
- **Binance `depth20`** messages are complete snapshots: each one *replaces* the book.
- **Bybit `orderbook.50`** is a snapshot, then deltas; a delta with `u == 1` is a reset.
  `sequence()` classifies every message before it touches the book: `Reset`, `Next`,
  `Gap`, `Stale` or `NoBaseline`.
- Subscription replies arrive on the data stream, possibly after the first data, so they
  are recognised as messages, never awaited.
- Both venues' level arrays go through one shared level parser (`levels.rs`).

**The SIMD level kernel (`ob-simd`).** A scalar number parser branches on each number's
length, which the branch predictor misses about once per number. The kernel loads a
32-byte window and parses a whole `["price","qty"]` level with shuffles and multiplies;
its branches depend only on the message's shape, never on a digit. Anything that doesn't
fit falls back to the scalar path.
- It needs SSSE3 and SSE4.1 at compile time: macOS x86 targets have them, and Linux builds
  use `target-cpu=x86-64-v2` (`rust/.cargo/config.toml`). An environment `RUSTFLAGS`
  replaces that setting, so CI and `scripts/pgo.sh` repeat it; the `tails` header reports
  whether the kernel is on. On ARM the scalar parser runs.

**Alternatives:** serde allocates and can't enforce the rules in one pass; SWAR decimal
parsing has too high a fixed cost for 6–8-digit prices.

### 3.4 Sharing between threads (`ob-sync`)

**The seqlock.** The writer makes the sequence odd, writes, makes it even; a reader
copies, then retries if the sequence was odd or changed.
- The data are atomics accessed with relaxed loads and stores, ordered by two fences,
  which is correct under the Rust/C++ memory model. On x86 this compiles to plain `mov`s,
  with no fence or locked instruction.
- Exactly one writer, enforced by the type: `BookPublisher` isn't `Clone` and writes
  through `&mut self`. No `unsafe`.
- **Health is published with the book:** the venue's status (Down / Syncing / Live) and
  receive time are in the same write as the levels, so a reader never combines "Live"
  with a book from before a resync. A never-published book reads as `Down`.
- The top of book is one cache line. Values read during a retry are clamped before use,
  so a racing read can't index out of range.
- Each version is read together with the data it labels.
- Up to 256 levels per side are published (`DEPTH`); readers copy only the levels a book
  has.
- A seqlock favours the writer: a reader retries while the writer publishes back to back.
  At market-data rates this is negligible; double buffering is the fix if it ever
  matters.

**Alternatives:** a `Mutex` or `RwLock` lets readers delay the writer; swapping an `Arc`
of immutable books allocates per publish; a single aggregator thread fed by channels
forces every reader onto that thread.

**The log queue.** A bounded single-producer, single-consumer ring of 32-byte records
stored as atomic words (no `unsafe`), with head and tail on separate cache lines and a
cached copy of the other side's counter. It never waits: when full, the record is dropped
and counted.

### 3.5 Aggregation and execution (`ob-agg`)

- **One `Aggregator` per reading thread.** `refresh()` compares each venue's version (one
  load each) and copies only books that changed. Queries read the copies, so a sequence
  of queries sees one consistent picture.
- **Time is an input** (`now`), so every rule is deterministic in tests.
- **Venue health.** A venue is excluded, with a reason, when it is Down, Syncing, stale
  (no message for 2 s at query time, independent of the feed's own 5 s check), or crossed
  on its own book. Exclusion is immediate: once a feed publishes Down, queries use the
  other venue alone.
- **Queries** (mapped to the skeleton's interface in the README): best bid and ask per
  venue; best N levels merged across venues; volume at or better than a price, flagged
  when visible depth ran out (the number is then a lower bound); price for a volume.
- **Optimal execution** is fee-aware. Each visible level is a block of quantity at a fixed
  per-unit cost (price adjusted by the venue's taker fee), so the problem is a fractional
  knapsack and greedy by adjusted price is optimal. A k-way merge over the venues' books,
  with no sorting and no allocation, produces one child order per venue. Rounding always
  goes against the taker. Checked against brute force over every split and against a
  flatten-and-sort reference.
- **Quantity sums** use a checked fold that stops at the first overflow.

### 3.6 Network (`ob-net`)

**WebSocket: a sans-I/O, zero-copy, strict codec.** Server frames are decoded in place
from the receive buffer; fragmented messages are reassembled into a buffer allocated
once. Everything RFC 6455 forbids is rejected (masked server frames, reserved bits,
non-minimal lengths, oversized control frames), and the size limit is checked from the
header alone. Text messages are UTF-8 validated by default. Tested against the RFC's
examples, differentially against tungstenite, and by fuzzing.

**TLS: rustls for the handshake, an in-place record layer for the data.** rustls copies
each decrypted record into a newly allocated buffer. Its `kernel` API (built for kernel
TLS) hands over the traffic secrets after the handshake:
- rustls keeps the hard parts (certificates, key exchange, key schedule, session tickets,
  key updates); the record layer frames records, builds nonces, counts sequence numbers
  and calls `ring`'s AEAD, decrypting **in place** in the receive buffer. The plaintext
  lands contiguously, ready for the WebSocket decoder, with zero allocations.
- Tested against a real rustls server for all six cipher suites (TLS 1.2 and 1.3, AES-GCM
  and ChaCha20-Poly1305): every split point, 0 B to 40 KB messages, key updates in both
  directions, session resumption, `close_notify`, and one flipped bit at every byte
  position (always an error, never wrong plaintext or a panic).
- AES-128-GCM is offered first; Mozilla's root certificates are compiled in.
- The same hand-over is what kernel TLS on Linux needs ([`LINUX.md`](LINUX.md),
  section 4.3).

**The connection.** `connect()` is blocking with one deadline covering DNS, TCP, TLS and
the upgrade; it sets `TCP_NODELAY` and a 4 MB receive buffer. `poll()` decodes a buffered
frame without touching the socket, otherwise does exactly one non-blocking read. Pings are
answered and closes echoed inside `poll`. The feed thread spins on `poll`, trading a core
per venue for no wake-up latency.

**REST.** A minimal, bounded HTTPS GET over the same TLS setup, for full-depth snapshots:
`Content-Length` or chunked bodies, a size cap, a deadline.

### 3.7 Feeds (`ob-feed`)

**Three layers.** A `Venue` adapter interprets messages (parse, sequence, apply) and
reports an outcome; the `Feed<V>` state machine decides what to do; the driver is the only
code with a socket. The feed takes `now` as an input and emits commands into a fixed ring.
It is generic over the venue, so each venue's code is inlined into its own loop.

| State | Published | Leaves when |
|---|---|---|
| `Disconnected` | Down | the backoff delay has passed and the driver connects |
| `Subscribing` | Syncing | the first book → Live; refused, or 10 s without a book → reconnect |
| `Live` | Live | a resync, 5 s of silence, an unanswered heartbeat, or the connection drops |
| `Syncing` | Syncing | a fresh snapshot → Live; 10 s without one → reconnect |

- **Resync** (resubscribe on the same connection) when the book is wrong but the
  connection is fine: a Bybit gap, an unparseable delta, a delete of a level we don't
  have, a crossed book. On Binance `depth20` a gap or bad message is counted and dropped:
  the next snapshot repairs the book.
- **Reconnect** when something below the book is wrong: silence, an unanswered Bybit ping
  (sent every 20 s), a broken WebSocket frame, a refused subscription, or more than 5
  resyncs a minute.
- **Backoff:** 250 ms doubling to 30 s, with jitter so clients don't reconnect in
  lock-step; it resets only after 30 s of health.

**Top-of-book overlay.** Binance's depth stream is conflated to 100 ms, so its best
bid/ask is often stale. Each feed also subscribes to the venue's real-time top of book
(`bookTicker`, `orderbook.1`) and reconciles it with the depth by sequence number: the
newer one wins, a late one is ignored, a crossed one is rejected, and the overlay is
dropped once the depth catches up. The overlay is applied while publishing (its level,
then only the book's strictly worse levels), so the book itself is never modified, which
Bybit's deltas require.

**Binance full depth (optional, `--binance-full-depth`).** Full depth applies Binance's
diff stream to a REST snapshot with the documented rules: buffer events during the fetch,
drop `u < lastUpdateId`, the first event must straddle it, then `pu` continuity. Diffs
report changes anywhere in the book, beyond the snapshot's 1,000 levels, so each side
tracks a **boundary of exact knowledge** and ignores updates beyond it; a side running
short of known levels asks for a new snapshot. A failed fetch (for example HTTP 429)
reconnects with backoff.

### 3.8 Observability (`ob-feed`)

- **Binary logging.** The feed thread encodes each event into a 32-byte record and pushes
  it onto the SPSC queue; the logger thread formats it.
- **Latency probes** are a type parameter: built with `NoProbe`, they compile to nothing.
  `StageProbe` stamps with `rdtsc` (via `quanta`) into HDR histograms allocated once.
- **Record and replay.** A compact file of raw frames (plus connects and REST snapshots)
  with wall and monotonic times. Replay drives the same feed code without a socket,
  deterministically, and rebuilds exactly the books built live. Damage in a file is
  detected, never misread.

### 3.9 The OS layer (`ob-os`)

Pinning (`sched_setaffinity`), real-time priority (`SCHED_FIFO`), `mlockall`,
`SO_BUSY_POLL`, `TCP_QUICKACK` and kernel receive timestamps (`SO_TIMESTAMPNS`), each
returning `Applied`, `Hint` or `Unsupported`, which `ob live` prints. A refused option is
reported, never fatal. On macOS the nearest equivalents (QoS class, affinity tag) are used
and reported as hints.

### 3.10 Build

Fat LTO and one codegen unit (cross-crate inlining), `panic = "abort"`, a pinned
toolchain (1.100.0). Portable by default: only Linux's `x86-64-v2` (for the SIMD kernel)
is set. PGO (`scripts/pgo.sh`) is opt-in, because it needs a training run against the
live venues, and the profile must be trained and used on the same binary.

## 4. Not implemented

- **Reloading instrument settings** (tick and lot) from the venue when they change.
- **Bybit full depth** (`orderbook.1000`): the same design applies; not needed for the
  default execution sizes.
- **Publishing only what changed:** publishing is a small part of a large message's cost.
- **An ARM NEON level kernel:** ARM runs the scalar parser.
- **`io_uring`, kernel TLS, kernel bypass:** Linux I/O paths, described with their
  expected impact in [`LINUX.md`](LINUX.md), section 4.

## 5. Verification

| Method | Where | What it establishes |
|---|---|---|
| Unit tests for the brief's edge cases | `ob-core` | Zero quantity removes a level; repeated updates at one price; crossed and locked books; sorting; a bad snapshot changes nothing |
| Property tests against simple models | `ob-core/tests/model.rs`, `tick_book.rs`, `ob-agg/tests/model.rs` | Both books equal a `BTreeMap` model after every operation (capacities 1, 4, 16, 64, with full sides); aggregator queries equal a direct model |
| Brute force | `ob-agg/tests/optimality.rs` | No split of an order is cheaper than the plan, after fees |
| Differential testing | `ob-parse/tests/*_differential.rs`, `differential.rs` | Each parser equals an independent serde_json implementation on recorded, mutated and generated messages; the decimal parser equals the reference on every string of up to 6 characters at 6 scales |
| Fuzzing | `ob-parse/fuzz`, `ob-net/fuzz` | No crash or disagreement (parsers, decimals, WebSocket) |
| Model checking (loom) | `ob-sync/tests/loom.rs` | Every interleaving and weak-memory outcome of the seqlock and the queue; removing either seqlock fence makes loom find a torn read |
| Miri | `ob-core`, `ob-simd`, `ob-sync` (16 scheduler seeds) | No undefined behaviour or data race |
| Stress | `ob-sync/tests/stress.rs`, `spsc_stress.rs`, `ob-agg/tests/concurrent.rs` | Zero torn reads in millions of contended reads; a control without the protocol tears |
| Fake-clock state-machine tests | `ob-feed/tests/feed.rs` | Every transition, timeout, backoff and escalation |
| Mock exchange over real TLS sockets | `ob-feed/tests/mock_exchange.rs` | Drops, silence, garbage, refused connections, unanswered pings, HTTP 429, one venue down while the other streams |
| TLS against a real rustls server | `ob-net/src/session.rs` | All suites, every split point, key updates, tickets, tampering at every byte |
| Zero-allocation check | `ob-feed/tests/zero_alloc.rs` | 0 allocations per message on every path, including real TLS, with the probe on, and on error and reconnect paths |
| Live cross-checks (ignored by default) | `ob-feed/tests/live*.rs`, `ob-net/tests/live.rs` | Full depth against Binance's own `depth20`; the overlay on live streams |
| Mutation testing | cargo-mutants | Breaking a rule fails a test |

CI (`.github/workflows/ci.yml`) runs format, clippy, the tests in debug and release on
Linux and macOS, benchmark builds, Miri, loom, fuzz smoke runs and the documentation build
with warnings as errors. Linux jobs build with `x86-64-v2`, so the SIMD kernel is tested
there and the scalar fallback on the Apple Silicon macOS runners.

## 6. Measurement method

- **criterion** for component costs, and the **`tails` harness** for distributions:
  per-message p50 to p99.99 and max through the production code (in-process warm and
  cold, a local TLS server sending open loop, the reader side, the read stage taken
  apart, and OS jitter). [`LATENCY.md`](LATENCY.md) describes each scenario.
- **Open loop:** the server schedules send times in advance, so a slow message doesn't
  delay the next one's start (no coordinated omission). Each message is timed
  individually.
- **Benchmarks call code as production does,** with inputs large enough that the branch
  predictor can't memorise them.
- **Interleaved A/B runs** of two builds, with a control benchmark that shouldn't move,
  because machine load moves absolute results by up to 50%.
- **Warm and cold:** micro-benchmarks run with hot caches; sparse live traffic finds them
  cold, hence the harness's cold scenario.
- **Clocks:** one-way latency against an unsynchronised clock measures skew. Round trips,
  or a venue's timestamps compared with each other, are reliable; true one-way latency
  needs PTP and hardware timestamps.
