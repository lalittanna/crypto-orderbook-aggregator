# Considerations: live order book data from multiple venues

The risks of building one view of liquidity from Binance and Bybit BTCUSDT perpetual
futures, and how this implementation handles each. Component design and verification are
in [`docs/DESIGN.md`](docs/DESIGN.md); measured costs are in
[`docs/LATENCY.md`](docs/LATENCY.md).

## 1. Concurrency

**Torn reads.** A reader on another thread can see a book half-updated: some levels from
the new message, some from the old.
- *Handling:* each venue's feed thread applies a whole message to a private book, then
  publishes it through a seqlock. Readers see the book before or after a message, never in
  between, and never block the writer.

**Health out of step with data.** If a venue's status is stored apart from its book, a
reader can combine "Live" with a book from before a resync.
- *Handling:* the status (Down / Syncing / Live) and receive time are published in the
  same seqlock write as the levels.

**Blocking on the hot thread.** Formatting and writing log lines on a feed thread adds
latency and can block.
- *Handling:* feed threads push fixed-size binary records onto a lock-free single-producer
  queue; a separate logger thread formats them. When the queue is full, records are
  dropped and counted, never waited for.

## 2. Data consistency within a venue

**Snapshots versus deltas.**
- Binance `depth20@100ms` sends a complete top-20 snapshot each time. Applied as changes,
  it leaves stale levels behind: a level that leaves the top 20 is simply absent from the
  next message. *Handling:* each message replaces the book.
- Bybit `orderbook.50` sends a snapshot, then deltas; a delta with `u = 1` is a reset.
  *Handling:* messages are applied by `type`, in `u` order.

**Sequence gaps.** A lost delta leaves the book wrong until the next snapshot.
- Binance `depth20`: a gap in `pu` → `u` is counted only, because the next snapshot
  replaces the book.
- Bybit: `u` must increase by exactly 1. On a gap the feed **resyncs** (resubscribes and
  rebuilds from a fresh snapshot); the venue is marked Syncing and excluded meanwhile.
- Binance full depth (optional): the documented diff-stream rules apply (discard
  `u < lastUpdateId`, the first event must straddle it, then `pu` continuity).

**Drift.** Invariants are checked after every update. A book crossed within one venue, or
(on Bybit) a delete for an unknown level, means the local copy disagrees with the venue's:
resync. On Binance's diff stream the same delete is documented as normal, so the symptom
is interpreted per venue.

**Partial depth.** Binance's diff stream reports changes anywhere in the book, while its
REST snapshot covers 1,000 levels; inserting levels beyond that range would create a book
with holes.
- *Handling:* each side tracks a boundary of exact knowledge and ignores updates beyond
  it; a side short of known levels requests a new snapshot.

**Conflation.** Binance's depth stream is conflated to 100 ms, so its best bid and ask are
stale about two-thirds of the time.
- *Handling:* the real-time top-of-book streams (`bookTicker`, `orderbook.1`) are laid
  over the depth and reconciled by sequence number. The newer source wins; a late
  message is ignored.

**Capacity.** One Bybit 50-level delta can carry more than 50 levels on a side (removals
plus their replacements). A book sized to the stream's depth would silently lose levels.
- *Handling:* book capacity is at least twice the stream's depth.

**Exact numbers.** Floating-point prices make level matching unreliable; `BigDecimal`
allocates on every operation.
- *Handling:* prices and quantities are fixed-point integers scaled per instrument (tick
  0.1, lot 0.001). Off-tick or off-lot values are rejected, not rounded, so a changed
  instrument specification is detected.

## 3. Consistency across venues

**Timing skew.** The two books never describe the same instant: Binance's depth is
conflated to 100 ms, and network paths differ. A cross between venues can come from a
fresh book compared with a stale one.
- *Handling:* the aggregator excludes any venue whose last message is older than 2 s at
  query time.
- *Not handled:* books within that window are not aligned by exchange timestamp. Any
  logic that acts on a cross-venue cross must check that the books' timestamps are close.

**Crosses between venues are normal.** The venues' prices differ by more than a tick for
long periods, so the merged market is often crossed. A cross earns nothing unless it
exceeds both taker fees (~0.105%). A cross within one venue's book, by contrast, means the
local copy is wrong (section 2).

**Clock skew.** A venue's timestamps are not comparable with the local clock without
synchronisation (PTP). Freshness is judged from local receive times; latency from round
trips or from a venue's timestamps compared with each other.

## 4. Failure handling

**Disconnections are routine:** venue restarts, Binance's 24-hour forced disconnect, NAT
timeouts, rate limits.
- The venue's status becomes Down in the same write, and the aggregator quotes the other
  venue alone.
- Reconnection uses exponential backoff with jitter, from 250 ms to 30 s. The backoff
  resets only after 30 s of health, so a connection that fails straight after connecting
  keeps backing off.

**Silent failure.** A half-open TCP connection can look healthy for minutes.
- A feed with no message for 5 s is declared dead; both streams normally update every
  20–100 ms.
- Bybit's application heartbeat (every 20 s) must be answered.
- The aggregator's 2 s staleness limit (section 3) excludes a venue even if its feed
  thread is stuck.

**Bad data is classified:**

| Condition | Action |
|---|---|
| Unparseable message on a snapshot stream | drop it; the next snapshot repairs the book |
| Unparseable message on a delta stream | resync |
| Broken WebSocket frame | reconnect: the stream can't be trusted |
| Off-tick or off-lot value | reject, count and log as `SpecMismatch` |
| More than 5 resyncs a minute | reconnect: resubscribing isn't working |
| Failed REST snapshot (for example HTTP 429) | reconnect with backoff, which also respects the rate limit |

**Recovery paths stay fast.** Gap, resync, reconnect and backoff paths neither block other
venues nor allocate per message: recovery happens when markets are busiest.

## 5. Market structure

- **Different depths and update models.** Binance sends 20-level snapshots every 100 ms;
  Bybit sends 50 levels as a snapshot plus deltas every 20 ms. A large order can exceed
  the visible depth. *Handling:* execution plans are marked partial when visible depth
  runs out; full-depth mode extends Binance's book to 1,000 levels.
- **Fees change the best venue.** Taker fees (0.05% Binance, 0.055% Bybit at the base
  tier) are larger than typical price differences between the venues. *Handling:*
  execution ranks levels by fee-adjusted price. Costs are linear, so the greedy plan is
  optimal (a fractional knapsack).
- **Perpetual futures are not spot.** Funding payments, margin and liquidation rules
  differ per venue, so the two contracts are not perfectly interchangeable, and a price
  difference can reflect funding rather than mispricing.
- **Instrument settings differ and can change.** Tick and lot sizes are configured per
  instrument; values that don't fit are rejected.
- **Visible depth is not executable depth.** Icebergs, quotes withdrawn when approached,
  and other takers competing for the same levels make every execution price an
  optimistic bound.

## 6. Performance bottlenecks

In order of size ([`docs/LATENCY.md`](docs/LATENCY.md) has the measurements):

1. **Network latency** to each venue, far above any processing cost. Mitigation:
   colocation in each venue's region.
2. **The kernel receive path and thread wake-ups**, which also set the latency tail.
   Mitigation: spin instead of blocking; isolated cores, real-time priority, busy polling
   ([`docs/LINUX.md`](docs/LINUX.md)).
3. **JSON parsing**, the largest share of in-process time. Mitigation: a fixed-schema,
   allocation-free parser with a SIMD kernel per price level.
4. **Allocation and copying.** Mitigation: no allocation per message on any path; TLS
   records are decrypted in place.
5. **Book updates at full depth.** Mitigation: sorted arrays for 20–50 levels, a
   price-indexed book (O(1) per change) for ~1,000 levels.

## 7. Known limitations

- **Instrument settings are fixed at start-up:** a venue changing its tick or lot is
  detected (`SpecMismatch`, or resyncs) but needs a restart with the new settings.
- **Cross-venue books are not aligned by exchange timestamp** (section 3).
- **A reconnect leaves a gap** in that venue's data, including at Binance's 24-hour
  disconnect.
- **Execution prices are optimistic bounds** (section 5).
- **Venue order minimums are not checked:** a plan can contain a child order below a
  venue's minimum quantity or minimum notional, which that venue would reject.

## 8. Production additions

- **Colocation in each venue's region,** with a deliberate choice of where cross-venue
  logic runs (Tokyo–Singapore is ≈ 70 ms round trip).
- **Redundant connections per venue** (two sessions, first message wins), so a reconnect
  never leaves a gap.
- **Instrument settings reloaded** from the venues' instrument endpoints.
- **Kernel TLS, `io_uring` or kernel bypass, and PTP-synchronised hardware timestamps**
  ([`docs/LINUX.md`](docs/LINUX.md), section 6).
- **Monitoring and alerting** on the counters already kept: gaps, resyncs, reconnects,
  log drops, staleness and latency histograms.
