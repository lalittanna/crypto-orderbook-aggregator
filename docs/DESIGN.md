# Design

How the aggregator is built, and why. For each component: the decision, the alternatives
that were rejected, and the measurement behind the choice. Figures are from the
development machine (Intel Core i7-8569U, macOS) unless stated; `docs/LATENCY.md` has the
full tables and the method.

## 1. Overview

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

| Crate | One job | `unsafe` |
|---|---|---|
| `ob-core` | Fixed-point prices and quantities, instrument specs, the two book types. `no_std` | forbidden |
| `ob-parse` | Binance and Bybit message parsers (no allocation, no serde) | forbidden |
| `ob-simd` | The SSSE3/SSE4.1 kernel that parses one `["price","qty"]` level | allowed, every block justified |
| `ob-sync` | Seqlock book publication; the SPSC log queue | forbidden |
| `ob-agg` | Cross-venue queries: best prices, best N levels, volume, fee-aware execution | forbidden |
| `ob-net` | WebSocket codec, TLS (handshake by rustls, records by us), the connection, REST GET | forbidden |
| `ob-os` | The OS calls for latency tuning, each reporting what the OS actually did | allowed, every block justified |
| `ob-feed` | Venue adapters, the feed state machine, its driver, logging, probes, recording | forbidden |
| `ob-app` | The `ob` command-line program | forbidden |
| `ob-bench` | The tail-latency harness | forbidden |

The dependency graph enforces the layering: `ob-core` cannot reach the network because it
doesn't depend on it, and each crate is tested and benchmarked on its own. Every `unsafe`
block carries a `// SAFETY:` comment (`clippy::undocumented_unsafe_blocks` is denied);
outside `ob-simd` and `ob-os`, the only `unsafe` is a counting allocator in one test.

### Threads

| Thread | Does | Never does |
|---|---|---|
| One feed thread per venue | socket → TLS → WebSocket → parse → book → publish; pushes binary log records | format text, print, lock, block, allocate per message |
| Logger | pops log records, formats them, writes them to stderr | touch a socket or a book |
| Readers (the `ob` main thread, or a strategy) | `refresh()` the aggregator, query it | block or slow a feed |

A slow venue cannot delay the other: a reconnect, TLS handshake or REST fetch happens on
that venue's thread only.

## 2. Principles

1. **One writer per book; build privately, publish atomically.** A whole message is
   applied to a private book, then published in one seqlock write. Readers see the book
   before or after a message, never half of one, and never block the writer.
2. **No allocation per message,** on the hot path and on the error, resync and reconnect
   paths. A test with a counting allocator proves it (§5).
3. **Exact numbers.** Prices and quantities are integers scaled per instrument. A value
   that doesn't fit the instrument (off tick, off lot, too precise) is **rejected, never
   rounded**: a venue changing its tick size must be noticed, not absorbed.
4. **Sans-I/O logic.** The WebSocket codec and the feed state machine take bytes and the
   time as inputs and return decisions. All the rules are testable with a fake clock;
   only a thin driver touches sockets.
5. **Measure, then decide.** Every performance choice below was made with an A/B
   measurement, and several plausible ideas lost (§6).
6. **Linux is the target.** Where a Linux facility has no macOS equivalent, the code asks
   for it and reports what it got; there are no macOS imitations (`docs/LINUX.md`).

## 3. Components

### 3.1 Fixed-point numbers (`ob-core`: `Px`, `Qty`, `InstrumentSpec`)

- **Newtypes over `i64`** (`#[repr(transparent)]`, `Copy`, `Ord`): a comparison is one
  instruction, and the compiler keeps prices and quantities apart. Notionals are `i128`.
- **The scale belongs to the instrument.** `InstrumentSpec::from_steps("0.1", "0.001")`
  picks the coarsest scale that represents every valid value. A single global scale
  (10⁻⁸) overflows `i64` for large-supply tokens and rejects 18-decimal ones.
- **`Qty` is signed, but never negative by construction:** an unsigned underflow in a
  release build produces a believable wrong number; a signed type with checked
  constructors produces an error.
- **Arithmetic is checked in every build.** The rule throughout: bad data from outside
  → an error value; a broken internal invariant → panic (with `panic = "abort"`).
- **Errors are one byte and classified** (`ErrorClass`): `Malformed` (not a number),
  `SpecMismatch` (a number the instrument can't hold: off tick, off lot, too precise),
  `Invalid` (for example a negative quantity). The class is logged with every rejected
  message; what happens depends on the stream, not the class: a snapshot stream
  (Binance `depth20`) drops the message, because the next one replaces the book, and a
  delta stream (Bybit) resyncs. A message is never partly applied.
- **The instrument's settings are fixed at start-up** (`ob-app`'s `btcusdt()`: tick 0.1,
  lot 0.001 on both venues, with a headroom check). If a venue changed its tick or lot,
  every affected message would be rejected as `SpecMismatch` (Binance) or resync the
  venue (Bybit), visible in the log but not repaired; reloading the settings from the
  venue's instrument information is not implemented (§4).
- **No hardware divide in the tick check.** `raw % tick` made parsing ~2× slower
  (~10 → ~19.5 ns per price); a precomputed multiplicative inverse (`divisor.rs`, tested
  against `%` for every divisor 1–300 and edge values) brings it to ~13 ns.

**Rejected:** `f64` (inexact: `0.1 + 0.2 != 0.3`); a decimal library (16 bytes, scale per
value, slower compares); scale as a const generic (instruments are known only at run
time); rounding excess precision (hides a changed spec).

### 3.2 Order books (`ob-core`)

**`OrderBook<CAP>`: sorted arrays, for the 20–50-level streams.**
- Prices and quantities in separate fixed arrays (structure of arrays), **best level
  last**, so most updates (which hit the top) shift little. The side is a const generic
  (`BID`): one implementation, no run-time branch on side. 2,176 bytes at capacity 64.
- `apply` overwrites, inserts, removes, or reports `OutOfDepth`; a full side drops its
  worst level. `replace` validates a whole snapshot first and only then writes it, so a
  bad snapshot leaves the book unchanged. `clear` is O(1).
- Search is the standard binary search. Alternatives were built and measured on whole
  updates with a realistic top-heavy distribution: linear scan from the best,
  branchless binary search (`cmov`), and a hybrid. Binary search was fastest for whole
  updates (18.6–19.8 ns against 20–26 ns), and its cost doesn't grow with depth. The
  alternatives were then removed from the code.
- Against a `BTreeMap` book: ~1.7–1.9× faster on update streams, and ~20× faster to
  replace a 20×20 snapshot (one linear copy against rebuilding the tree). A Java
  `TreeMap<BigDecimal, BigDecimal>` measured 86–258 ns per update in a plain timing loop,
  against 26 ns here.
- Capacity is **at least twice the stream's depth**: a Bybit 50-level delta carried up to
  67 levels on one side in live data (deletions *and* their replacements). At capacity
  50 or 64, applying it in order silently loses levels; a regression test pins this.

**`TickBook<CAP>`: price-indexed, for Binance full depth (~1,000 levels).**
- At 1,000 levels sorted arrays stop winning: the slowest recorded full-depth message
  (25 KB; 651 updates, 133 inserts landing a median 216 levels deep) spent ~30 µs
  shifting arrays.
- A circular window of 8,192 ticks per side (quantity per tick plus an occupancy
  bitmap): update, insert and remove are O(1); finding the next best scans the bitmap
  64 ticks per word. ~130 KB, boxed once.
- Publishing reads up to 256 levels per side best-first, so the iterator keeps the
  current bitmap word and takes its set bits one by one, working out each tick from its
  slot's distance to the best. A first version re-ran a bounded neighbour scan for every
  level: on the M2 Pro that made publishing a full-depth book cost ~2 µs per message,
  more than parsing and applying it (the sorted arrays it replaced copied in ~0.4 µs).
- The window never re-centres (no copy spike when the market moves). Exactness is kept
  by the full-depth feed's **known-region boundary** (§3.7): a level the window can't
  hold bounds the region instead of silently vanishing.
- Result: applying the recorded diff stream −58% (172 → 69–73 µs); the slowest
  message's apply + publish 30 → 9.7 µs.
- Both books implement `BookLevels`, so publishing and the aggregator are shared.
- **Rejected:** branchless binary search on the arrays (keeps the shifting); a B-tree or
  skip list (allocation and pointer chasing); a re-centred ladder (latency spike on a
  big move).

### 3.3 Parsing (`ob-parse`, `ob-simd`)

**A fixed-schema, pull-style JSON scanner, not a general JSON library.**
- The parser asks for exactly what the message must contain ("a key", "a u64", "a quoted
  decimal"). Unknown fields are skipped, but skipping validates the full RFC 8259
  grammar. Known fields may appear at most once and in any order, and are type-checked.
- No recursion: nesting is tracked in a 128-bit stack. Every read is bounds-checked
  (`get`), so malformed input is an error, never a panic or out-of-bounds read.
- Decimals are parsed **during** the string scan (one pass), straight into fixed point
  with the tick and lot checks. Binance's extra trailing zero (`"60236.90"` for a 0.1
  tick) is accepted exactly.
- Output goes into reused buffers: no allocation.
- Deliberate limits, all documented: escapes are validated but not decoded (venues never
  escape keys or numbers); UTF-8 inside strings is not re-validated (the WebSocket layer
  validates text messages).

**Venue rules.**
- **Binance `depth20`** messages are complete snapshots: each one *replaces* the book.
  Applying them as changes (one level at a time) left 109 bid levels, stale best prices
  and a crossed book after 6 s of real data.
- **Bybit `orderbook.50`** is a snapshot, then deltas; a delta with `u == 1` is a reset.
  `sequence()` classifies every message before it touches the book: `Reset`, `Next`,
  `Gap`, `Stale` or `NoBaseline`.
- Subscription replies arrive on the same stream (Bybit's came *after* the first data),
  so they're recognised as messages, never awaited.
- Both venues' level arrays go through one shared level parser (`levels.rs`).

**The SIMD level kernel (`ob-simd`).** The scalar parser's loops end at a place that
depends on each number's length, so the branch predictor misses about once per number.
The kernel loads a 32-byte window and parses a whole `["price","qty"]` level with
shuffles and multiplies: its branches depend only on the message's shape, never on a
digit. Anything that doesn't fit exactly falls back to the scalar path.
- Parse time −37% per level on full-depth messages (30–31 → 19–20 ns), −14% on
  `depth20`, −11% on Bybit.
- It needs SSSE3 and SSE4.1 at compile time: macOS x86 targets have them, and Linux
  builds use `target-cpu=x86-64-v2` (`rust/.cargo/config.toml`). An environment
  `RUSTFLAGS` *replaces* that setting, so CI and `scripts/pgo.sh` repeat it; the
  `tails` header reports whether the kernel is on. On ARM the scalar parser runs.

**Result:** 1.36 µs to parse a Binance `depth20` message, against 4.46 µs for typed
serde_json (3.3×) and 22.0 µs for a serde_json `Value` tree (16×); 0.4 µs per Bybit
delta (3× serde). Parsing is still most of the in-process time on large messages (~1.1
ns per byte).

**Rejected:** serde (allocates, and can't enforce the rules in one pass); SWAR ("SIMD
within a register") decimal parsing, built twice and measured slower (16–18 ns against
11–14 ns per number: a fixed cost per number too high for 6–8-digit prices); an
eight-digits-at-a-time integer path (no gain); `str::parse::<f64>` (inexact, slower).

### 3.4 Sharing between threads (`ob-sync`)

**The seqlock.** The writer makes the sequence odd, writes, makes it even; a reader
copies, then retries if the sequence was odd or changed.
- Written correctly for the Rust/C++ memory model: the data are atomics accessed with
  relaxed loads and stores, ordered by two fences. A textbook seqlock with plain reads
  is a data race (undefined behaviour). On x86 the correct version compiles to plain
  `mov`s: no fence or locked instruction (checked in the generated code).
- Exactly one writer, enforced by the type: `BookPublisher` isn't `Clone` and writes
  through `&mut self`. No `unsafe`.
- **Health is published with the book:** the venue's status (Down / Syncing / Live) and
  receive time are in the same write as the levels, so a reader can never combine
  "Live" with a book from before a resync. A never-published book reads as `Down`.
- The top of book is one cache line. Torn values read during a retry are clamped before
  use, so a racing read can't index out of range.
- Versions label the data they came with: an early draft read the version separately
  and could mislabel a snapshot; loom found the window.
- Up to 256 levels per side are published (`DEPTH`), so full depth is usable for
  execution; readers copy only the levels a book has.

| | Seqlock | `Mutex` |
|---|---|---|
| Read top of book | 3.9 ns | 16.1 ns |
| … while the writer publishes | 4.2 ns | 57.4 ns |
| Read a 20×20 book, contended | 29.9 ns | 158.5 ns |

A seqlock favours the writer: a reader can retry while the writer publishes back to back
(one read needed ~10⁵ retries under a synthetic flood). At market-data rates this is
negligible; double buffering is the known fix if it ever matters.

**Rejected:** `Mutex`/`RwLock` (the writer can block behind readers; a read lock still
writes the shared lock word); `Arc` swap of immutable books (an allocation per publish);
one aggregator thread fed by channels (every reader must live on it, plus queue hops).

**The log queue.** A bounded single-producer, single-consumer ring of 32-byte records
stored as atomic words (no `unsafe`), with head and tail on separate cache lines and
cached counters on each side. It never waits: when full, the record is dropped and
counted, and the count is reported later. A push costs 6.6 ns with the consumer on
another core (`std::sync::mpsc`: 20.3 ns; without the cached counters: 15.7 ns).

### 3.5 Aggregation and execution (`ob-agg`)

- **One `Aggregator` per reading thread.** `refresh()` compares each venue's version
  (one load each) and copies only books that changed: 3.4 ns when nothing did. Queries
  then read the copies, so a sequence of queries sees one stable picture.
- **Time is an input** (`now`), so every rule is deterministic in tests.
- **Venue health.** A venue is excluded, with a reason, when it is Down, Syncing, stale
  (no message for 2 s at query time, independent of the feed's own 5 s check), or
  crossed on its own book (best bid ≥ best ask means our copy is wrong). Exclusion is
  immediate: the moment a feed publishes Down, queries use the other venue alone.
- **Queries** (mapped to the skeleton's interface in the README): best bid and ask per
  venue; best N levels merged across venues; volume at or better than a price, with a
  flag when visible depth ran out (the number is then a lower bound); price for volume.
- **Optimal execution** is fee-aware. Each visible level is a block of quantity at a
  fixed per-unit cost (price adjusted by the venue's taker fee), so the problem is a
  fractional knapsack and greedy by adjusted price is optimal. A k-way merge over the
  venues' books, no sorting, no allocation; the output is one child order per venue.
  Fees can change the venue (tested), and rounding always goes against us. Proven
  against brute force over every split (3,000 cases) and a flatten-sort reference.
  1 BTC across two venues: 67 ns.
- **Quantity sums** use a checked fold that stops at the first overflow. Accumulating
  in `i128` and checking once was predicted to be faster and measured slower.

### 3.6 Network (`ob-net`)

**WebSocket: a sans-I/O, zero-copy, strict codec.** Server frames are decoded in place
from the receive buffer; fragmented messages are reassembled into a buffer allocated
once. Everything RFC 6455 forbids is rejected (masked server frames, reserved bits,
non-minimal lengths, oversized control frames), and the size limit is checked from the
header alone. Text messages are UTF-8 validated by default (8 → ~50 ns per Binance
message; tungstenite: ~130–155 ns and an allocation). Checked against RFC vectors,
differentially against tungstenite (which found a misclassified empty close frame), and
fuzzed.

**TLS: rustls for the handshake, our own record layer for the data.** rustls decrypts
each record and then copies the plaintext into a newly allocated `Vec`, for both its
buffered and "unbuffered" APIs. Measured: ~0.3 µs per record above the AES-GCM cost,
one allocation, and a p99.9 of 15–18 µs.
- rustls's `kernel` API (built for kernel TLS) hands over the traffic secrets after the
  handshake. rustls keeps everything hard (certificates, key exchange, key schedule,
  session tickets, key updates); our record layer only frames records, builds nonces,
  counts sequence numbers and calls `ring`'s AEAD, decrypting **in place** in the
  receive buffer. The plaintext lands contiguously, ready for the WebSocket decoder.
- Per record: 459–503 → **173–180 ns** at p50 (AES alone: 128–131 ns); p99.9 15–18 µs →
  **under 0.6 µs**; zero allocations.
- Tested against a real rustls server for all six cipher suites (TLS 1.2 and 1.3, AES-GCM
  and ChaCha20-Poly1305): every split point, 0 B to 40 KB messages, key updates in both
  directions, session resumption, `close_notify`, and one flipped bit at every byte
  position (always an error, never wrong plaintext or a panic). Mutation-tested.
- AES-128-GCM is offered first (both venues negotiate TLS 1.3 with it); Mozilla roots are
  compiled in.
- This hand-over is also what kernel TLS on Linux needs (`docs/LINUX.md` §4.3).

**The connection.** `connect()` is blocking with one deadline (DNS, TCP, TLS, upgrade);
`TCP_NODELAY` and a 4 MB receive buffer. `poll()` decodes a buffered frame without
touching the socket, otherwise does exactly one non-blocking read. Pings are answered and
closes echoed inside `poll`. Spinning beats blocking at the median and avoids the
blocking mode's wake-up outliers (up to 1.1 ms on loopback), at the cost of a core per
venue.

**REST.** A minimal, bounded HTTPS GET over the same TLS setup, for full-depth snapshots:
`Content-Length` or chunked bodies, a size cap, a deadline.

### 3.7 Feeds (`ob-feed`)

**Three layers.** A `Venue` adapter interprets messages (parse, sequence, apply) and
reports an outcome; the `Feed<V>` state machine decides what to do; the driver is the
only code with a socket. The feed takes `now` as an input and emits commands into a
fixed ring (no `Vec`); it is generic over the venue, so each venue's code is compiled
and inlined into its own loop.

| State | Published | Leaves when |
|---|---|---|
| `Disconnected` | Down | the backoff delay has passed and the driver connects |
| `Subscribing` | Syncing | the first book → Live; refused, or 10 s without a book → reconnect |
| `Live` | Live | a resync, 5 s of silence, an unanswered heartbeat, or the connection drops |
| `Syncing` | Syncing | a fresh snapshot → Live; 10 s without one → reconnect |

- **Resync** (cheap: resubscribe on the same connection) when the book is wrong but the
  connection is fine: a Bybit gap, an unparseable delta, a delete of a level we don't
  have, a crossed book. On Binance `depth20` a gap or bad message is counted and dropped:
  the next snapshot repairs the book.
- **Reconnect** when something below the book is wrong: silence, an unanswered Bybit
  ping (sent every 20 s), a broken WebSocket frame, a refused subscription, or more than
  5 resyncs a minute.
- **Backoff:** 250 ms doubling to 30 s, with jitter so clients don't reconnect in
  lock-step; it resets only after 30 s of health. (A first version seeded the jitter
  generator so that it barely varied; SplitMix64 seeding fixed it, found by a test.)

**Top-of-book overlay.** Binance's depth stream is conflated to 100 ms: measured live,
the published best bid/ask was wrong **66% of the time**, typically 52 ms old. Each feed
also subscribes to the venue's real-time top of book (`bookTicker`, `orderbook.1`) and
reconciles it with the depth by sequence number (verified comparable on live data):
the newer one wins, a late one is ignored, a crossed one rejected, and the overlay is
dropped once the depth catches up. The overlay is applied while publishing (the
overlay's level, then only the book's strictly worse levels), so the book itself is
never modified, which Bybit's deltas require. Real data is self-consistent, so the rules
are also tested with synthetic sequences built to disagree.

**Binance full depth (optional, `--binance-full-depth`).** With 20 levels, a 25 BTC
order was routinely reported partial. Full depth applies Binance's diff stream to a REST
snapshot with the documented rules: buffer events during the fetch, drop `u <
lastUpdateId`, the first event must straddle it, then `pu` continuity. Diffs report
changes anywhere in the book, beyond the snapshot's 1,000 levels, so each side tracks a
**boundary of exact knowledge** and ignores updates beyond it; a side running short of
known levels asks for a new snapshot. Validated live against Binance's own `depth20`:
0 persistent mismatches over 9,291 levels. A failed fetch (for example HTTP 429)
reconnects with backoff, which also respects the rate limit.

### 3.8 Observability (`ob-feed`)

- **Binary logging.** The feed thread encodes each event into a 32-byte record and
  pushes it onto the SPSC queue (13.9 ns); the logger thread formats it. Formatting on
  the feed thread would cost ~200 ns, and writing it ~800 ns plus unbounded blocking.
- **Latency probes** are a type parameter: built with `NoProbe`, they compile to
  nothing. `StageProbe` stamps with `rdtsc` (via `quanta`; 6 ns against 39 ns for
  `Instant::now`) into HDR histograms allocated once.
- **Record and replay.** A compact file of raw frames (plus connects and REST
  snapshots) with wall and monotonic times. Replay drives the same feed code without a
  socket, deterministically (~1 million messages per second), and rebuilds exactly the
  books built live. Damage in a file is detected, never misread.

### 3.9 The OS layer (`ob-os`)

Pinning (`sched_setaffinity`), real-time priority (`SCHED_FIFO`), `mlockall`,
`SO_BUSY_POLL`, `TCP_QUICKACK` and kernel receive timestamps (`SO_TIMESTAMPNS`), each
returning `Applied`, `Hint` or `Unsupported`, which `ob live` prints. A refused option is
reported, never fatal. On macOS the nearest equivalents are used and reported as hints
(QoS class, affinity tag); the QoS class cut the spin wake-up p99 by 20–40% there.

### 3.10 Build

Fat LTO and one codegen unit (cross-crate inlining: a demonstration loop ran 27% faster),
`panic = "abort"`, a pinned toolchain (1.100.0). Portable by default:
`target-cpu=native` measured within noise, so only Linux's `x86-64-v2` (for the SIMD
kernel) is set. PGO (`scripts/pgo.sh`) gives −10 to −16% per message, but only when the
profile is trained and used on the **same** binary: a profile from another binary made
code 11% slower. It is opt-in, because it needs a training run against the live venues.

## 4. What is deliberately not done

- **Reloading instrument settings** (tick and lot) from the venue's instrument
  information when they change: they are fixed at start-up, and a change shows up as
  `SpecMismatch` rejections or resyncs in the log.
- **Bybit full depth** (`orderbook.1000`): the same design applies; not needed for the
  default execution sizes.
- **Publishing only what changed:** publishing is ~0.4 µs of a large message; not worth
  the complexity.
- **An ARM NEON level kernel:** ARM runs the scalar parser (correct, 11–37% slower to
  parse); it is the obvious next kernel (`docs/LINUX.md`).
- **`io_uring`, kernel TLS, kernel bypass:** Linux I/O paths that can only be built and
  measured on Linux; `docs/LINUX.md` §4 gives each one's expected impact.
- **A Java JMH baseline** of the naive design: comparisons are against serde_json,
  `BTreeMap`, `Mutex` and `std` channels in Rust.

## 5. Verification

| Method | Where | What it established |
|---|---|---|
| Unit tests for the brief's edge cases | `ob-core` | Zero quantity removes a level; repeated updates at one price; crossed and locked books; sorting; a bad snapshot changes nothing |
| Property tests against simple models | `ob-core/tests/model.rs`, `tick_book.rs`, `ob-agg/tests/model.rs` | Both books equal a `BTreeMap` model after every operation (capacities 1, 4, 16, 64; full sides constantly); aggregator queries equal a direct model |
| Brute force | `ob-agg/tests/optimality.rs` | No split of an order is cheaper than the plan, after fees |
| Differential testing | `ob-parse/tests/*_differential.rs`, `differential.rs` | Each parser equals an independent serde_json implementation of the same rules on recorded, mutated and generated messages (each generator must produce plenty of both accepted and rejected input); the decimal parser equals the reference on every string of up to 6 characters at 6 scales |
| Fuzzing | `ob-parse/fuzz`, `ob-net/fuzz` | Tens of millions of runs per target with no crash or disagreement (parsers, decimals, WebSocket) |
| Model checking (loom) | `ob-sync/tests/loom.rs` | Every interleaving and weak-memory outcome of the seqlock and the queue; removing either seqlock fence makes loom find a torn read |
| Miri | `ob-core`, `ob-sync` (16 scheduler seeds) | No undefined behaviour or data race |
| Stress | `ob-sync/tests/stress.rs`, `spsc_stress.rs`, `ob-agg/tests/concurrent.rs` | Zero torn reads in millions of contended reads; a control without the protocol tears ~75% |
| Fake-clock state-machine tests | `ob-feed/tests/feed.rs` | Every transition, timeout, backoff and escalation, exactly |
| Mock exchange over real TLS sockets | `ob-feed/tests/mock_exchange.rs` | Drops, silence, garbage, refused connections, unanswered pings, HTTP 429, one venue down while the other streams |
| TLS against a real rustls server | `ob-net/src/session.rs` | All suites, every split point, key updates, tickets, tampering at every byte |
| Zero-allocation proof | `ob-feed/tests/zero_alloc.rs` | 0 allocations per message on every path, including over real TLS, with the probe on, and on error and reconnect paths |
| Live cross-checks (ignored by default) | `ob-feed/tests/live*.rs`, `ob-net/tests/live.rs` | Full depth against Binance's own `depth20`; the overlay on live streams |
| Mutation testing | throughout | Deliberately breaking each rule must fail a test; this found several weak tests, each strengthened |

CI (`.github/workflows/ci.yml`) runs format, clippy, the tests in debug and release on
Linux and macOS, benchmark builds, Miri, loom, fuzz smoke runs and the documentation
build with warnings as errors. Linux jobs build with `x86-64-v2`, so the SIMD kernel is
tested there and the scalar fallback on the (Apple Silicon) macOS runners.

## 6. Measurement method

- **criterion** for component costs (means of many batched iterations), and the
  **`tails` harness** for distributions: per-message p50 to p99.99 and max through the
  production code (in-process warm and cold, a local TLS server sending open loop, the
  reader side, the read stage taken apart, and OS jitter). `docs/LATENCY.md` describes
  each scenario.
- **Open loop:** the server plans send times in advance, so a slow message doesn't delay
  the next one's start (no coordinated omission). Each message is timed individually,
  never as a batch average.
- **Benchmark code as production calls it:** a function pointer in the harness blocked
  inlining and made a 0.9 ns search measure 6.5 ns. Inputs are large enough that the
  branch predictor can't memorise them (a 1,024-query input flattered a branchy search
  5×).
- **Interleaved A/B runs** of two builds, with a control benchmark that shouldn't move:
  machine load moved absolute results by up to 50% (one "+48% regression" was load).
- **Warm is not live:** micro-benchmarks run with hot caches; sparse live traffic costs
  2–5× more for the same code, hence the harness's cold scenario.
- **Clocks:** one-way latency against an unsynchronised clock measured mostly skew (the
  laptop was 113 ms off). Round trips, or a venue's timestamps compared with each other,
  are the honest measures; true one-way latency needs PTP and hardware timestamps.
