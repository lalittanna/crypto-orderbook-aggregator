# Design

How the aggregator is built, and why. The architecture diagram and the crate map are in
the [README](../README.md); risks and known limitations are in
[CONSIDERATIONS.md](../CONSIDERATIONS.md); measured costs are in
[LATENCY.md](LATENCY.md).

## 1. Threads

| Thread | Does | Never does |
|---|---|---|
| One feed thread per venue | socket → TLS → WebSocket → parse → book → publish; pushes binary log records | format text, lock, block, allocate per message |
| Logger | pops log records, formats them, writes them to stderr | touch a socket or a book |
| Readers (the `ob` main thread, or a strategy) | `refresh()` the aggregator and query it | block or slow a feed |

Reconnects, TLS handshakes and REST fetches run on the affected venue's thread, so one
venue cannot delay the other.

## 2. Principles

1. **One writer per book; build privately, publish atomically.** A whole message is
   applied to a private book, then published in one write.
2. **No allocation per message,** including on error, resync and reconnect paths.
3. **Exact numbers.** Prices and quantities are integers scaled per instrument; a value
   that doesn't fit the instrument is rejected, never rounded.
4. **Sans-I/O logic.** The WebSocket codec and the feed state machine take bytes and the
   time as inputs and return decisions; only a thin driver touches sockets.
5. **Measured choices.** Performance decisions are made with interleaved A/B benchmark
   runs.
6. **Linux is the target.** Where a Linux facility has no macOS equivalent, the code
   requests it and reports what the OS did ([LINUX.md](LINUX.md)).

The dependency graph enforces the layering (`ob-core` cannot reach the network), and
`unsafe` is confined to `ob-os` and `ob-simd`, each block with a `// SAFETY:` comment
(`clippy::undocumented_unsafe_blocks` is denied).

## 3. Components

### 3.1 Fixed-point numbers (`ob-core`: `Px`, `Qty`, `InstrumentSpec`)

**Decision.** `i64` newtypes for prices and quantities, `i128` for notionals, with the
scale chosen per instrument: `InstrumentSpec::from_steps("0.1", "0.001")` picks the
coarsest scale that represents every valid value. Arithmetic is checked in every build.

**Why.** Integer comparison is one instruction, the types keep prices and quantities
apart, and a per-instrument scale fits every tick and lot size without overflow. Errors
are one byte and classified (`Malformed`, `SpecMismatch`, `Invalid`); the stream decides
the response (a snapshot stream drops the message, a delta stream resyncs), and a message
is never partly applied. The tick check uses a precomputed multiplicative inverse
(`divisor.rs`) instead of a hardware divide.

**Alternatives.** `f64` is inexact. A decimal library stores a scale per value and
compares more slowly. A const-generic scale needs instruments known at compile time.

### 3.2 Order books (`ob-core`)

**Decision.** Two books behind one trait (`BookLevels`), so publishing and the aggregator
work with either:
- **`OrderBook<CAP>`** for the 20–50-level streams: prices and quantities in separate
  fixed arrays, best level last, binary search. The side is a const generic. `replace`
  validates a whole snapshot before writing it; a full side drops its worst level.
- **`TickBook<CAP>`** for Binance full depth (~1,000 levels): a circular window of 8,192
  ticks per side, a quantity per tick plus an occupancy bitmap. Updates are O(1); the
  next best price is found 64 ticks per bitmap word.

**Why.** At 20–50 levels, most updates hit the top of the book, so sorted arrays with the
best level last shift little and stay in cache. At ~1,000 levels, shifting arrays
dominates large messages; a price index removes it. The window never re-centres, so a
market move causes no copy spike; a level outside the window bounds the feed's region of
exact knowledge (section 3.7) instead of being lost. Capacity is at least twice the
stream's depth, because one delta can carry more levels than the stream's depth.

**Alternatives.** A B-tree or skip list allocates and chases pointers. A re-centred ladder
has a latency spike on large moves.

### 3.3 Parsing (`ob-parse`, `ob-simd`)

**Decision.** A fixed-schema, pull-style JSON scanner per venue message. The parser asks
for exactly what the message must contain; unknown fields are skipped with full RFC 8259
validation; known fields may appear once, in any order, and are type-checked. Decimals
are parsed during the string scan, straight into fixed point with the tick and lot
checks. A SIMD kernel (`ob-simd`, SSSE3/SSE4.1) parses one whole `["price","qty"]` level
at a time, falling back to the scalar path for anything unusual.

**Why.** One pass, no allocation (output goes into reused buffers), and every read
bounds-checked, so malformed input is an error, never a panic. The scalar number parser's
branches depend on each number's length and mispredict about once per number; the
kernel's branches depend only on the message's shape.

**Venue rules.**
- Binance `depth20` messages are complete snapshots: each one replaces the book.
- Bybit `orderbook.50` is a snapshot followed by deltas; a delta with `u == 1` is a reset.
  `sequence()` classifies each message before it touches the book: `Reset`, `Next`,
  `Gap`, `Stale` or `NoBaseline`.
- Subscription replies arrive on the data stream, so they are recognised as messages,
  never awaited.

**Build note.** The kernel needs SSSE3 and SSE4.1 at compile time: macOS x86 targets have
them, and Linux builds use `target-cpu=x86-64-v2` (`rust/.cargo/config.toml`). On ARM the
scalar parser runs.

**Alternatives.** serde allocates and can't enforce the rules in one pass. SWAR decimal
parsing has too high a fixed cost for 6–8-digit prices.

### 3.4 Sharing between threads (`ob-sync`)

**Decision.** Each book is published through a seqlock: the writer makes the sequence
odd, writes, makes it even; a reader copies, then retries if the sequence was odd or
changed. The data are atomics with relaxed loads and stores, ordered by two fences. The
venue's status (Down / Syncing / Live) and receive time are part of the same write. Up to
256 levels per side are published.

**Why.** Readers never block the writer, and the protocol is correct under the Rust/C++
memory model; on x86 it compiles to plain `mov`s. Exactly one writer is enforced by the
type (`BookPublisher` isn't `Clone` and writes through `&mut self`), with no `unsafe`.
Publishing status with the levels means a reader can't combine "Live" with a book from
before a resync. Values read during a retry are clamped before use, so a racing read
can't index out of range.

**Trade-off.** A seqlock favours the writer: a reader retries while the writer publishes
back to back. At market-data rates this is negligible; double buffering is the remedy if
it ever matters.

**Alternatives.** A `Mutex` or `RwLock` lets readers delay the writer. Swapping an `Arc`
of immutable books allocates per publish. A single aggregator thread fed by channels
forces every reader onto that thread.

**The log queue.** A bounded single-producer, single-consumer ring of 32-byte records
stored as atomic words, with head and tail on separate cache lines and a cached copy of
the other side's counter. When full, records are dropped and counted, never waited for.

### 3.5 Aggregation and execution (`ob-agg`)

**Decision.** One `Aggregator` per reading thread. `refresh()` checks each venue's
version and copies only books that changed; queries then read the copies. Time is an
input (`now`) to every query.

**Venue health.** A venue is excluded, with a reason, when it is Down, Syncing, stale (no
message for 2 s at query time), or crossed within its own book.

**Queries** (mapped to the skeleton's interface in the README): best bid and ask per
venue; best N levels merged across venues; volume at or better than a price, flagged when
visible depth ran out; price for a volume.

**Optimal execution.** Each visible level is a block of quantity at a fixed per-unit cost
(its price adjusted by the venue's taker fee), so the problem is a fractional knapsack and
greedy by adjusted price is optimal. A k-way merge over the venues' books, with no sorting
or allocation, produces one child order per venue. Rounding always goes against the
taker, and fee and average-price arithmetic cannot overflow. Venue minimum order sizes are
not checked ([CONSIDERATIONS.md](../CONSIDERATIONS.md), section 7).

**Why.** Local copies give a sequence of queries one consistent picture without holding
anything shared, and time as an input makes every rule deterministic in tests.

### 3.6 Network (`ob-net`)

**WebSocket.** A sans-I/O, zero-copy, strict codec: server frames are decoded in place
from the receive buffer, and fragmented messages are reassembled into a buffer allocated
once. Everything RFC 6455 forbids is rejected, the size limit is checked from the header
alone, and text messages are UTF-8 validated.

**TLS.** rustls performs the handshake; its `kernel` API then hands over the traffic
secrets, and an in-place record layer decrypts the data with `ring`'s AEAD. rustls keeps
certificates, key exchange, the key schedule, session tickets and key updates. The
plaintext lands contiguously in the receive buffer, ready for the WebSocket decoder.
AES-128-GCM is offered first; Mozilla's root certificates are compiled in.
- *Why:* rustls's own data path copies each decrypted record into a newly allocated
  buffer. The same secret hand-over is what kernel TLS needs ([LINUX.md](LINUX.md),
  section 6).

**The connection.** `connect()` blocks with one deadline covering DNS, TCP, TLS and the
upgrade, and sets `TCP_NODELAY` and a 4 MB receive buffer. `poll()` decodes a buffered
frame without touching the socket, or does exactly one non-blocking read; pings are
answered and closes echoed inside it. The feed thread spins on `poll`, trading a core per
venue for no wake-up latency.

**REST.** A minimal HTTPS GET over the same TLS setup, for full-depth snapshots, with a
size cap and a deadline.

### 3.7 Feeds (`ob-feed`)

**Decision.** Three layers: a `Venue` adapter interprets messages (parse, sequence, apply)
and reports an outcome; the `Feed<V>` state machine decides what to do; the driver is the
only code with a socket. The feed is generic over the venue, so each venue's code is
inlined into its own loop, and it emits commands into a fixed ring.

| State | Published | Leaves when |
|---|---|---|
| `Disconnected` | Down | the backoff delay has passed and the driver connects |
| `Subscribing` | Syncing | the first book → Live; refused, or 10 s without a book → reconnect |
| `Live` | Live | a resync, 5 s of silence, an unanswered heartbeat, or the connection drops |
| `Syncing` | Syncing | a fresh snapshot → Live; 10 s without one → reconnect |

- **Resync** (resubscribe on the same connection) when the book is wrong but the
  connection is fine: a Bybit gap, an unparseable delta, a delete of an unknown level, a
  crossed book.
- **Reconnect** when something below the book is wrong: silence, an unanswered Bybit
  ping, a broken WebSocket frame, a refused subscription, or more than 5 resyncs a minute.
- **Backoff:** 250 ms doubling to 30 s, with jitter; it resets after 30 s of health.

**Top-of-book overlay.** Each feed also subscribes to the venue's real-time top of book
(`bookTicker`, `orderbook.1`) and reconciles it with the depth by sequence number: the
newer source wins, a late one is ignored, a crossed one is rejected, and the overlay is
dropped once the depth catches up. It is applied while publishing, so the book itself is
never modified (Bybit's deltas require the unmodified book).

**Binance full depth** (optional, `--binance-full-depth`). Binance's diff stream is
applied to a REST snapshot with the documented rules: buffer events during the fetch,
discard `u < lastUpdateId`, the first event must straddle it, then `pu` continuity. Each
side tracks a boundary of exact knowledge and ignores updates beyond it; a side running
short of known levels requests a new snapshot.

**Why.** Sans-I/O makes every transition, timeout and escalation testable with a fake
clock, and keeps the socket code small.

### 3.8 Observability (`ob-feed`)

- **Binary logging:** each event is encoded into a 32-byte record on the feed thread and
  formatted by the logger thread.
- **Latency probes** are a type parameter: with `NoProbe` they compile to nothing;
  `StageProbe` stamps with `rdtsc` into HDR histograms allocated once.
- **Record and replay:** raw frames, connects and REST snapshots with wall and monotonic
  times. Replay drives the same feed code without a socket and rebuilds the live books
  exactly; a damaged file is detected, never misread.

### 3.9 OS layer (`ob-os`)

Pinning, real-time priority, `mlockall`, `SO_BUSY_POLL`, `TCP_QUICKACK` and kernel
receive timestamps, each returning `Applied`, `Hint` or `Unsupported`, which `ob live`
prints. A refused option is reported, never fatal ([LINUX.md](LINUX.md)).

### 3.10 Build

Fat LTO, one codegen unit, `panic = "abort"`, and a pinned toolchain (1.100.0). The build
is portable: only Linux's `x86-64-v2` is set, for the SIMD kernel. PGO (`scripts/pgo.sh`)
is opt-in: it needs a training run against the live venues, and the profile must be
trained and used on the same binary.

## 4. Verification

| Method | Where | What it establishes |
|---|---|---|
| Unit tests for the brief's edge cases | `ob-core` | Zero quantity removes a level; repeated updates at one price; crossed and locked books; sorting; a bad snapshot changes nothing |
| Property tests against models | `ob-core/tests/model.rs`, `tick_book.rs`, `ob-agg/tests/model.rs` | Both books equal a `BTreeMap` model after every operation, including with full sides; aggregator queries equal a direct model |
| Brute force | `ob-agg/tests/optimality.rs` | No split of an order is cheaper than the plan, after fees |
| Differential testing | `ob-parse/tests/*_differential.rs`, `differential.rs` | Each parser equals an independent serde_json implementation on recorded, mutated and generated messages |
| Fuzzing | `ob-parse/fuzz`, `ob-net/fuzz` | No crash or disagreement (parsers, decimals, WebSocket) |
| Model checking (loom) | `ob-sync/tests/loom.rs` | Every interleaving and weak-memory outcome of the seqlock and the queue |
| Miri | `ob-core`, `ob-simd`, `ob-sync` | No undefined behaviour or data race |
| Stress | `ob-sync/tests/stress.rs`, `spsc_stress.rs`, `ob-agg/tests/concurrent.rs` | No torn reads under contention |
| Fake-clock state-machine tests | `ob-feed/tests/feed.rs` | Every transition, timeout, backoff and escalation |
| Mock exchange over real TLS | `ob-feed/tests/mock_exchange.rs` | Drops, silence, garbage, refused connections, unanswered pings, HTTP 429, one venue down |
| TLS against a real rustls server | `ob-net/src/session.rs` | All six cipher suites, every split point, key updates, tickets, tampering at every byte |
| Zero-allocation check | `ob-feed/tests/zero_alloc.rs` | 0 allocations per message on every path, including real TLS and error and reconnect paths |
| Live cross-checks (ignored by default) | `ob-feed/tests/live*.rs`, `ob-net/tests/live.rs` | Full depth against Binance's own `depth20`; the overlay on live streams |
| Mutation testing | cargo-mutants | Breaking a rule fails a test |

CI (`.github/workflows/ci.yml`) runs format, clippy, the tests in debug and release on
Linux and macOS, benchmark builds, Miri, loom, fuzz smoke runs and the documentation
build. Linux jobs build with `x86-64-v2`, so the SIMD kernel is tested there and the
scalar fallback on the Apple Silicon macOS runners.

## 5. Measurement method

- **criterion** for component costs; the **`tails` harness** for per-message
  distributions (p50 to p99.99 and max) through the production code: in-process warm and
  cold, a local TLS server sending open loop, the reader side, the read stage taken apart,
  and OS jitter.
- **Open loop:** the server schedules send times in advance, so a slow message doesn't
  delay the next one's start (no coordinated omission); each message is timed
  individually.
- **Realistic benchmarks:** code is called as production calls it, with inputs too large
  for the branch predictor to memorise.
- **Interleaved A/B runs** with a control benchmark, because machine load moves absolute
  results.
- **Warm and cold:** sparse live traffic finds caches cold, hence the cold scenario.
- **Clocks:** one-way latency against an unsynchronised clock measures skew; round trips,
  or a venue's timestamps compared with each other, are used instead.
