# Considerations: live order book data from multiple venues

The pitfalls of building one view of liquidity from Binance and Bybit BTCUSDT perpetual
futures. For each one: what goes wrong, and how this implementation handles it. The design
is in [`docs/DESIGN.md`](docs/DESIGN.md); the measurements are in
[`docs/LATENCY.md`](docs/LATENCY.md).

## 1. Race conditions

**Torn reads.** A reader on another thread can see a book half-updated: some levels from
the new message, some from the old. Applying a message one level at a time under a lock
makes this the normal case.
- *Handling:* each venue's feed thread applies a **whole message** to its private book,
  then publishes it through a **seqlock**. Readers see the book before or after a
  message, never in between. The seqlock uses atomics and fences, so it is correct under
  the Rust/C++ memory model on every architecture.
- *Verified by* the loom model checker (every interleaving and weak-memory outcome), a
  multi-threaded stress test that checks every snapshot, and Miri.

**Health and data must change together.** If "is this venue usable?" is stored apart from
the book, a reader can combine "Live" with a book from before a resync.
- *Handling:* the venue's status (Down / Syncing / Live) and receive time are published
  **in the same seqlock write** as the levels.

**Cross-venue timing skew.** The two books are never from the same instant: Binance's
depth is conflated to 100 ms, and the venues' clocks differ. A cross between venues can
come from comparing a fresh book with a stale one.
- Anything that acts on a cross-venue cross must first check that the books' exchange
  timestamps are close. In recorded data, Bybit's bid was $8.70 above Binance's ask while
  the two books were 15 s apart: the cross never existed.

**Logging from the hot thread.** Formatting a log line costs ~200 ns, and writing it can
block for milliseconds.
- *Handling:* feed threads push 32-byte binary records onto a lock-free single-producer
  queue (13.9 ns), and a logger thread formats them. If the logger falls behind, records
  are dropped and counted, never waited for.

## 2. Data consistency

**Snapshots versus deltas.**
- **Binance `depth20@100ms` sends a complete top-20 snapshot every time.** Applied as
  changes, it leaves stale levels behind: a level that leaves the top 20 is absent from
  the next message, not deleted. *Handling:* each message replaces the book.
- **Bybit `orderbook.50` sends a snapshot, then deltas;** a delta with `u = 1` is a reset.
  *Handling:* applied by `type`, with `u` sequencing.

**Sequence gaps.** A lost delta silently corrupts the book until the next snapshot.
- Binance: `pu` must equal the previous `u`. On a snapshot stream a gap is harmless
  (counted, not acted on).
- Bybit: `u` must increase by exactly 1. A gap means the book is wrong, so the feed
  **resyncs**: unsubscribe, resubscribe, rebuild from a fresh snapshot (~100 ms), with
  the venue marked Syncing and excluded meanwhile.
- Binance full depth (optional): the documented diff-stream rules (drop
  `u < lastUpdateId`, the first event must straddle it, then `pu` continuity).

**Detecting a book that has drifted.** Invariants are checked after every update. A
crossed book on one venue, or (on Bybit) a delete for a level we don't have, means our
copy disagrees with the venue's: resync. On Binance's diff stream the same delete is
documented as normal, so the same symptom is handled per venue.

**Depth beyond what a stream shows.** Binance's diff stream reports changes anywhere in
the book, while the REST snapshot covers 1,000 levels. Inserting levels outside the
snapshot's range would create a book with holes. *Handling:* each side tracks a boundary
of exact knowledge and ignores updates beyond it. Cross-checked live against Binance's own
`depth20`: 9,291 levels compared, 0 persistent mismatches.

**Conflation: a stream can be correct and still stale.** With only the 100 ms depth
stream, Binance's best bid/ask was **wrong 65.8% of the time**, typically **52 ms old**.
- *Handling:* the real-time top-of-book streams (`bookTicker`, `orderbook.1`) are laid
  over the depth and reconciled by sequence number. The newest wins; an older one that
  arrives late is ignored.
- Real data is self-consistent, so a stale overlay can look right; the rule is tested
  with synthetic out-of-order sequences.

**Capacity.** A 50-level Bybit stream sent deltas with **67 levels on one side**: in a
fast market one message deletes levels leaving the top 50 and inserts their replacements.
A book sized to exactly 50 silently loses levels. *Handling:* capacity is at least twice
the stream's depth, with a regression test.

**Exact numbers.** Floating-point prices make level matching fragile
(`0.1 + 0.2 != 0.3`); `BigDecimal` is exact but allocates on every operation.
- *Handling:* fixed-point integers per instrument (tick 0.1, lot 0.001). Off-tick or
  off-lot values are **rejected, not rounded**, so a venue changing its tick size is
  noticed.

## 3. Performance bottlenecks

In order of size:

1. **Network latency:** hundreds of milliseconds over the public internet, against
   ~1.5 µs of processing per message. Colocation in each venue's region outweighs any
   code change.
2. **Thread wake-up and the kernel receive path:** ~45 µs per read when messages are
   sparse (cold caches, power states), 4.5 µs when busy. Mitigations: spin rather than
   block, pin to isolated cores, real-time priority, kernel busy polling
   ([`docs/LINUX.md`](docs/LINUX.md)).
3. **Parsing:** the largest share of in-process time. A fixed-schema, allocation-free
   parser takes 1.36 µs per Binance `depth20` message, and a SIMD kernel parses each
   `["price","qty"]` level without data-dependent branches (11–37% faster).
4. **Allocation:** zero per message on every path, including error, resync and TLS. rustls
   performs the handshake; an in-place record layer decrypts the data (0.18 µs per
   record, p99.9 under 0.6 µs).
5. **Data structures:** at 20–50 levels a sorted array is fastest. At ~1,000 levels
   shifting dominates, so the full-depth book is price-indexed (an array per tick plus a
   bitmap, O(1) per change): the largest message's apply and publish takes 9.7 µs.
6. **Measurement itself:** `Instant::now` costs 39 ns on macOS, `rdtsc` 6 ns. Latency
   probes compile to nothing unless enabled.

**Measurement pitfalls:**
- micro-benchmarks run warm, production runs cold (2–5× difference);
- machine load moves results by up to 50%, so A/B runs are interleaved with a control;
- one-way latency against an unsynchronised clock measures clock skew, not the network.

## 4. Error handling

**Disconnections are routine:** venue restarts, Binance's 24-hour forced disconnect, NAT
timeouts, rate limits.
- **Reconnect with exponential backoff and jitter** (250 ms up to 30 s), so clients don't
  retry in lock-step. The backoff resets only after 30 s of health, so a connection that
  drops right after connecting keeps backing off.
- **The venue is excluded at once:** its status becomes Down in the same write, and the
  aggregator quotes the other venue alone. A mock exchange that drops TCP mid-stream
  tests this end to end.

**Silent failure is worse than loud failure.** A half-open TCP connection can look
healthy for minutes.
- *Handling:* a feed with no message for 5 s is declared dead (both streams tick every
  20–100 ms), and Bybit's application heartbeat must be answered.
- Independently, the aggregator excludes any venue whose last message is older than 2 s
  at query time, even if the feed thread itself is stuck.

**Bad data is classified:**
- unparseable JSON on a snapshot stream: dropped (the next message repairs the book);
- on a delta stream: resync;
- a broken WebSocket frame: the stream can't be trusted, so reconnect;
- off-tick or off-lot values: rejected, counted and logged as `SpecMismatch`. Instrument
  settings are fixed at start-up, so recovering needs a restart with the new tick or lot.

The parsers are differentially fuzzed against an independent serde_json implementation of
the same rules.

**Escalation.** More than 5 resyncs a minute means resubscribing isn't working, so the
feed reconnects. A failed REST snapshot (for example HTTP 429) reconnects with backoff,
which also respects the rate limit.

**No blocking or allocation under failure.** Gap, resync, reconnect and backoff paths make
zero allocations (tested): recovery happens when markets are busiest.

## 5. Market structure

- **Different depths and update models:** Binance sends 20-level snapshots every 100 ms;
  Bybit sends 50 levels as a snapshot plus deltas every 20 ms. A merged book must know
  each venue's visible depth, or a large order looks fillable when it isn't. *Handling:*
  execution plans are marked **partial** when visible depth runs out; full-depth mode
  extends Binance's depth.
- **Fees change the best venue.** Taker fees (0.05% Binance, 0.055% Bybit, base tier) are
  ~30 USDT on 1 BTC, larger than typical price differences between the venues.
  *Handling:* routing ranks levels by fee-adjusted price. Costs are linear, so this is a
  fractional knapsack and the greedy plan is optimal.
- **A cross between venues is not an error.** Binance often trades a few USDT above Bybit,
  so the merged market is frequently crossed. A cross must exceed both taker fees
  (~0.105%, ~60 USDT on 1 BTC) before buying on one venue and selling on the other earns
  anything. A cross *within* one venue's book, by contrast, means our copy is wrong.
- **Perpetual futures are not spot:** funding payments make the two venues' contracts
  slightly different instruments; the basis between venues persists; margin, leverage and
  liquidation rules differ. A cheaper price on one venue can reflect its funding rate.
- **Tick and lot sizes differ per instrument and can change:** they are kept per
  instrument, and values that don't fit are rejected.
- **Clock skew:** a venue's timestamp is never compared with the local clock without
  synchronisation (PTP). Round trips, or a venue's timestamps compared with each other,
  are reliable.
- **Rate limits:** the REST snapshot costs request weight 20; a resync storm can hit the
  limit, hence backoff on failure.
- **Hidden liquidity:** visible depth is not executable depth. Icebergs, quotes that
  vanish when approached, and other takers racing for the same levels make the price for
  a volume an **optimistic bound**.

## 6. What a production system would add

- **Colocation in each venue's region,** with a strategy-aware choice of where the
  cross-venue logic runs (Tokyo–Singapore ≈ 70 ms round trip).
- **Redundant connections per venue** (two sessions, first message wins), so a single
  reconnect never leaves a gap, including Binance's 24-hour disconnect.
- **Order entry** built to the same standard.
- **Kernel TLS, io_uring or kernel bypass, and PTP-synchronised hardware timestamps**
  ([`docs/LINUX.md`](docs/LINUX.md), section 4).
- **Monitoring** of the counters already kept (gaps, resyncs, reconnects, log drops,
  latency histograms) with alerts on staleness.
