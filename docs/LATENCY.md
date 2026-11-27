# Latency: what was measured, how, and what it means

Every number below was measured on this project's code; none is estimated (the Linux
estimates are in `docs/LINUX.md`, labelled as such).

**Machine:** MacBook Pro, Intel Core i7-8569U (4 cores / 8 threads, 2.8 GHz base),
macOS 15, Rust 1.100.0. Release profile: fat LTO, one codegen unit, `panic = "abort"`,
portable (no `target-cpu=native`, which measured within noise). The machine was shared
and un-isolated; how that was handled is in §7.

To reproduce everything in one command: [`docs/BENCHMARKING.md`](BENCHMARKING.md).

## 1. The whole picture, per market-data message

```text
exchange ── network ──▶ kernel ──▶ read: recv + TLS + WebSocket ──▶ parse + apply ──▶ publish ──▶ readers
         234 ms round trip         ~3.5 µs busy loopback (p50),        0.36–1.5 µs     ~0.1 µs      3.9 ns
         to Binance               ~85% of it the recv system call      (warm, p50)                  (top of book)
```

| Stage | Measured | Where |
|---|---|---|
| Network round trip (TCP connect) | **Binance 234–244 ms; Bybit's edge 7–10 ms** | `ob live` connection times |
| Kernel → our read | Not measurable on macOS (no TCP receive timestamps); `--kernel-timestamps` on Linux | `ob-os` |
| Read (recv + TLS + WebSocket), local TLS server, 20,000 msg/s | p50 3.5–3.9 µs; `recv` itself 3.0–3.2 µs | `tails` §3, §5 |
| Parse + apply + publish, warm | Binance `depth20` 1.50 µs; Bybit 50 0.62 µs; Binance `depth20` + `bookTicker` mix 0.35 µs; full depth 5.6 µs | `ob-feed/benches/pipeline.rs` |
| The same, cold (caches flushed between messages) | 3–5× warm at p50 | `tails` §2 |
| Publish (seqlock) | ~0.1 µs p50 | `tails` §3 |
| Read top of book from another thread | **3.9 ns**; 4.2 ns while the writer publishes | `ob-sync/benches/sync.rs` |
| Fee-aware execution, 2 venues | **67 ns** (1 BTC), 276 ns (10 BTC), 761 ns (60 BTC) | `ob-agg/benches/agg.rs` |

**The ranking:** network (hundreds of ms) ≫ the operating system's receive path and
scheduling (µs, and the whole tail) ≫ our code (sub-µs to ~1.5 µs per message). Hence
colocation first and host isolation second (`docs/LINUX.md`).

## 2. Tail latencies per stage (`tails`)

`rust/scripts/bench-tails.sh` runs the harness and records the machine and its load. The
reference runs are in `rust/bench-results/`. Scenarios:

| Section | Path | Isolates |
|---|---|---|
| 1. Pipeline, warm | `Feed::on_text` back to back, in process | our code, hot caches |
| 2. Pipeline, cold | the same, reading 32 MiB (4× the L3) between messages | our code as sparse live traffic finds it |
| 3. Wire, busy / sparse | local TLS server → kernel → the production driver, open loop at 20,000 and 1,000 msg/s | the whole receive path |
| 4. Reader | aggregator queries on another thread, writer idle or publishing every 10 µs | the read side |
| 5. Read stage, taken apart | `recv`, rustls, our record layer, WebSocket decode, AES-GCM alone | where the read stage's time goes |
| 6. Message anatomy | the slowest recorded messages: parse vs apply + publish | what large messages cost |
| 7. Jitter | a thread spinning on the clock | how often the OS takes the CPU |

The tables in this section come from the cleanest reference run, made **before** three
later changes. Each change's effect was then measured with interleaved A/B runs:

| Change | Before → after (A/B, same run) |
|---|---|
| Own TLS record layer, decrypting in place | per record 459–503 → **173–180 ns** at p50; p99.9 15–18 µs → **under 0.6 µs**; 1 allocation → **0** |
| SIMD level parser | full-depth levels 30–31 → **19–20 ns** each (−37%); `depth20` −14%; Bybit −11% |
| Price-indexed full-depth book | applying the recorded diff stream 172 → **69–73 µs** (−58%); the largest message 60 → **37 µs** |

### Our code: read start → published, p50 / p99 / p99.9

| Stream | Warm (10⁶ samples) | Cold (10⁴ samples) |
|---|---|---|
| Binance `depth20` + `bookTicker` | 355 ns / 408 ns / 5.98 µs | 1.62 / 4.39 / 25.0 µs |
| Bybit `orderbook.50` + `orderbook.1` | 560 ns / 5.46 µs / 19.5 µs | 2.42 / 14.7 / 23.3 µs |
| Binance full depth | 2.98 / 64.0 / 102 µs (before the SIMD parser and price-indexed book) | 7.68 / 90.5 / 117 µs |

### The whole receive path, open loop, p50 / p99 / p99.9

| | Read (recv + TLS + WS) | Read start → published | Sent → published |
|---|---|---|---|
| Binance, busy (20,000 msg/s) | 3.62 / 22.7 / 57.2 µs | 4.12 / 24.2 / 63.3 µs | 8.97 / 79.1 / 783 µs |
| Bybit, busy | 3.85 / 22.7 / 60.2 µs | 4.66 / 25.8 / 69.2 µs | 9.83 / 111 / 1,850 µs |
| Binance, sparse (1,000 msg/s) | 6.78 / 58.4 / 585 µs | 7.46 / 64.3 / 753 µs | 49.7 / 210 / 13,450 µs |
| Bybit, sparse | 9.94 / 143 / 2,170 µs | 12.8 / 171 / 2,570 µs | 51.5 / 3,390 / 14,460 µs |

The wire rows move 3–10× with machine load; the in-process rows don't. That is why both
exist.

### The read stage, taken apart, p50 / p99

| Part | Binance (192-byte records) | Bybit (360 bytes) |
|---|---|---|
| `recv` returning data | 3.21 / 19.6 µs | 3.27 / 19.7 µs |
| `recv` with nothing waiting (each idle spin) | 586 / 897 ns | 596 ns / 1.30 µs |
| rustls: decrypt, allocate and copy | ~0.46 µs at p50 | ~0.50 µs |
| Our record layer: decrypt in place | **173 / 276 ns** | **180 / 483 ns** |
| AES-128-GCM alone (the floor) | 128–134 ns p50 | 131–144 ns |
| WebSocket decode | 53 / 191 ns | 68 / 231 ns |

About 85% of the read stage is the operating system's `recv`. No user-space change
reaches it; `io_uring`, busy polling or kernel bypass do (`docs/LINUX.md` §4.2).

### The reading side, p50 / p99 / p99.9 (10⁶ rounds)

| Query | Writer idle | Writer publishing every 10 µs |
|---|---|---|
| refresh (copy changed books) | 9 / 11 / 40 ns | 9 / 223 / 400 ns |
| best bid + best ask | 43 / 68 / 127 ns | 43 / 76 / 112 ns |
| best 10 bid levels | 55 / 78 / 132 ns | 55 / 84 / 121 ns |
| optimal execution, buy 1 BTC | 344 / 504 ns / 3.62 µs | 152 / 450 / 686 ns |

The reading side meets a 10 µs p99.9 target with room to spare, including while the
writer is busy.

### Large messages: where the time goes (after all three changes)

| Message | Bytes | Levels | Whole | Apply + publish |
|---|---|---|---|---|
| Full depth, the largest recorded | 24,875 | 1,177 | **36.8 µs** | 9.7 µs |
| Full depth | 15,622 | 736 | 23.8 µs | 6.8 µs |

Parsing is ~75% of a large message (~1.1 ns per byte).

### What sets the tail on macOS

- **Interrupts.** A thread spinning on the clock lost the CPU ~4,000 times a second for
  over 1 µs, ~2,600–2,800 times for over 10 µs, up to 48 ms once; 5.5–7.8% of CPU time
  lost (harness section 7). Roughly one message in a thousand is hit, so a warm loop's
  p99.9 sits on a cliff edge (6–14 µs from run to run). An isolated Linux core removes
  this (`docs/LINUX.md` §4.1).
- **Cold caches** when messages are sparse: 3–5× warm at p50.
- **Message size** for the rest: the slowest messages are the largest.

## 3. Component benchmarks (criterion)

Medians of criterion's batched measurements, run one suite at a time at a load average
of ~2–3.

### Parsing (recorded messages)

| | `ob-parse` | serde_json, typed (`&str` fields) | serde_json `Value` |
|---|---|---|---|
| Binance `depth20`, per message | **1.36 µs** | 4.46 µs (3.3×) | 22.0 µs (16×) |
| Bybit 50×50 snapshot | **3.45 µs** | 9.50 µs (2.8×) | – |
| Bybit delta (59 recorded), per message | **0.39 µs** | 1.16 µs (2.9×) | – |

These figures predate the SIMD level parser (−11% to −37% since). Every parser makes
**0 allocations** per message and agrees with an independent serde_json implementation of
the same rules on recorded, mutated and generated messages.

Decimal parsing alone (one recorded batch): `ob-parse` 678 µs, the reference parser
743 µs, `f64` parsing 1,374 µs.

### The order book (`ob-core`)

| | Sorted arrays (binary search) | `BTreeMap` |
|---|---|---|
| One update, top-heavy (search + shift + read best) | **18.6–19.8 ns** | 36.0 ns |
| Replace a 20×20 snapshot | **58.7 ns** | 1.45 µs (rebuild) |

At full depth (~1,000 levels) the price-indexed `TickBook` replaces the arrays: the
recorded diff stream applies in 69–73 µs against 172 µs (`ob-feed/benches/book_apply.rs`).

### Sharing between threads (`ob-sync`)

| | Seqlock | `Mutex` | `RwLock` |
|---|---|---|---|
| Read top of book | **3.9 ns** | 16.1 ns | 15.8 ns |
| … while the writer publishes | **4.2 ns** | 57.4 ns | – |
| Read full 20×20 book | **26.6 ns** | 47.2 ns | – |
| Read full 20×20, contended | **29.9 ns** | 158.5 ns | – |
| Publish 20×20 | **32.4 ns** | 59.8 ns | – |

| Log queue | SPSC | `std::sync::mpsc` |
|---|---|---|
| Push, consumer on another core | **6.7 ns** | 19.9 ns |

### Aggregation (2 venues)

| refresh (unchanged / both changed) | best bid + ask | volume at or better | execution 1 / 10 / 60 BTC |
|---|---|---|---|
| 3.4 ns / 201 ns | 36.8 ns | 33.9 ns | 67 / 276 / 761 ns |

### WebSocket decoding (60 recorded frames)

| | `ob-net`, no UTF-8 check | `ob-net`, UTF-8 checked (default) | tungstenite |
|---|---|---|---|
| Binance | 485 ns (8 ns/frame) | 2.78 µs (46 ns/frame) | 9.29 µs (155 ns/frame) |
| Bybit | 479 ns | 1.59 µs | 6.75 µs |

### Observability

| | Cost |
|---|---|
| Binary log record (encode + push) | **13.9 ns** (formatting the same line: 197 ns; format + write: 815 ns) |
| Latency probe on, per message | +4% (replay clock) to +6% (system clock); 0 when compiled out |
| `rdtsc` timestamp | 6.2 ns (`Instant::now`: 39 ns) |

### Build options

| | Effect per message |
|---|---|
| PGO, trained and used on the same binary (`scripts/pgo.sh`) | −10% to −16% on unseen recorded data |
| PGO trained on a different binary | +11% (slower) |
| `-C target-cpu=native` | within noise (−4% to +4%) |

## 4. Live, end to end (60 s, `ob live --latency`)

Binance `depth20` + `bookTicker`, Bybit 50 + 1, over the internet from the development
machine (before the TLS record layer):

| Stage | Binance p50 / p99 / p99.9 | Bybit p50 / p99 / p99.9 |
|---|---|---|
| read (socket + TLS + WS) | 84 ns / 84.9 µs / 1.28 ms | 35.3 µs / 987 µs / 12.3 ms |
| handle (parse + apply) | 372 ns / 4.7 µs / 24.5 µs | 2.57 µs / 21.5 µs / 328 µs |
| publish | 105 ns / 658 ns / 9.0 µs | 403 ns / 3.3 µs / 14.6 µs |

Binance's read median is 84 ns because at ~1,265 messages a second several messages
arrive per TLS record. The p99.9 and maxima are the OS descheduling the thread on a
laptop with no core isolation; the macOS QoS class (`--rt`) cut the wake-up p99 by
20–40%.

## 5. Market-data freshness

Measured with exchange timestamps only (immune to clock skew), 59 s live:

| | Binance | Bybit |
|---|---|---|
| Depth-only best bid/ask wrong | **65.8%** of the time | 4.2% |
| Depth-only top older by (p50 / max) | **52 / 108 ms** | 0 / 112 ms |

The real-time top-of-book overlay removes this for ~0.4 µs per ticker message.

## 6. How to reproduce

```bash
cd rust
scripts/run-benchmarks.sh                         # everything, into bench-results/ (docs/BENCHMARKING.md)
scripts/bench-tails.sh                            # the tail harness alone
cargo bench -p ob-feed --bench pipeline           # per-message pipeline on recorded data
cargo bench -p ob-parse --bench binance           # vs serde_json
cargo bench -p ob-sync  --bench sync              # seqlock vs Mutex/RwLock; SPSC vs mpsc
cargo bench -p ob-agg   --bench agg               # aggregator queries and execution
cargo run --release -p ob-app -- live --secs 60 --latency      # live stage histograms
```

## 7. Method, and the pitfalls it guards against

- **Distributions, not means, for latency.** The harness times each message individually
  into HDR histograms (≥ 10⁶ samples where it matters) and pools percentiles across
  passes; a batch average would hide the one slow message.
- **Open loop.** The local server plans its send times in advance (exponential gaps), so
  a slow message doesn't push back the next one's start: no coordinated omission.
- **The production code, not a copy:** the harness drives the real feed, driver and
  connection.
- **Warm is not live.** Micro-benchmarks run with hot caches; sparse live traffic finds
  them cold and costs 3–5× more for the same code. Hence the cold scenario.
- **Interleaved A/B runs, with a control.** Machine load moved results by up to 50%; one
  apparent "+48% regression" was load, exposed by a benchmark that shouldn't have moved.
  Every comparison above was made by alternating the two builds in one session.
- **Benchmark code as production calls it.** Calling through a function pointer blocked
  inlining and made a 0.9 ns search measure 6.5 ns; small repeated inputs let the branch
  predictor memorise them and flattered branchy code 5×.
- **Clocks.** One-way "exchange → us" latency against an unsynchronised laptop clock
  measured mostly skew (the clock was 113 ms off). Round trips, or a venue's own
  timestamps compared with each other, are skew-free; true one-way latency needs PTP and
  hardware timestamps.
- **Timer resolution.** `rdtsc` resolves ~0.3 ns on Intel; Apple Silicon's counter ticks
  every 41.7 ns, so short stages there are read from criterion instead.
