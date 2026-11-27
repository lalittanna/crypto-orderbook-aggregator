# Linux: the target platform

The design targets Linux on x86-64, with one isolated core per venue feed. This document
covers where to run it, what is already in the code for Linux, what to add, and the
impact to expect from each change. Expected figures are **estimates** until measured on a
Linux host; measured figures come from macOS ([`LATENCY.md`](LATENCY.md)).

Where a Linux facility has no macOS equivalent, the code asks for it anyway and **reports
what the OS did** (applied, a weaker hint, or unsupported) instead of imitating it
(section 6).

## 1. Location: colocation

Network latency to the venues is far larger than the ~1.5 µs of processing per message.

| Venue | Matching engine |
|---|---|
| Binance USDⓈ-M futures | AWS Tokyo (ap-northeast-1) |
| Bybit linear | AWS Singapore (ap-southeast-1) |

Running each feed in its venue's AWS region brings the network to ~1 ms or less. A
strategy acting on both venues at once then has to choose where it runs: the
Tokyo–Singapore link (≈ 70 ms round trip) becomes the latency that matters.

## 2. What sets latency on macOS, and what Linux changes

Per message, from the tail harness (p50 / p99):

| Stage | macOS, measured | Set by | On a tuned Linux host |
|---|---|---|---|
| `recv` returning data | 3.0–3.2 µs / 17–20 µs (loopback) | the kernel path | busy polling or `io_uring` (section 4.2) |
| Each idle spin (`recv` with nothing waiting) | 0.58 µs / 0.9–1.3 µs | a system call per poll | `io_uring` or bypass: a memory read |
| TLS decryption (record layer) | 0.17–0.18 µs / 0.28–0.50 µs | AES-GCM itself (floor 0.13 µs) | the same, or kTLS / NIC offload (section 4.3) |
| WebSocket decode | 0.05 µs | – | the same |
| Parse + apply + publish, warm | 0.36 µs (Binance) / 0.56 µs (Bybit) | our code | the same |
| Largest full-depth message (25 KB, 1,177 levels) | ~37 µs | our code, ~75% parsing | the same: CPU work |
| The same with sparse messages | 1.5–2.5× warm at p50; 3–4× at p99 | cold caches, interrupts, kernel work | an isolated core keeps the working set warm (section 4.1) |
| **p99.9** of a warm loop | 6–14 µs, varying between runs | interrupts hit ~1 message in 1,000 | `nohz_full` and interrupt affinity remove them (section 4.1) |
| A spinning thread's lost CPU (`tails --only jitter`) | ~4,000 gaps over 1 µs per second; 5.5–7.8% of CPU time | interrupts, timer ticks, other threads | near zero on an isolated core (section 7) |

On macOS, p99 and p99.9 are set by the operating system (system calls, scheduling,
interrupts), which is what Linux lets a latency-critical process control.

## 3. Already in the code for Linux

**Status:** `ob-core`, `ob-parse`, `ob-simd`, `ob-sync`, `ob-agg` and `ob-os` are linted
for `x86_64-unknown-linux-gnu`; CI's Ubuntu jobs build and test every crate with
`target-cpu=x86-64-v2`. None of it has been measured on a Linux host under load.

| Feature | Switch | Linux mechanism | Expected impact |
|---|---|---|---|
| Pin each feed thread to a core | `ob live --pin 2,3` | `sched_setaffinity` | no migrations: caches and TLB stay with the thread |
| Real-time priority | `--rt` | `SCHED_FIFO` (needs `CAP_SYS_NICE`) | never queued behind normal threads. **Only on an isolated core**: a spinning FIFO thread never yields |
| No page faults | `--lock-memory` | `mlockall(MCL_CURRENT \| MCL_FUTURE)` | no page fault on the hot path |
| Kernel busy polling | `--busy-poll 50` | `SO_BUSY_POLL` | `recv` polls the NIC queue instead of waiting for an interrupt (section 4.2) |
| Quick ACKs | `--quickack` | `TCP_QUICKACK`, re-armed after each read | the venue's sender never waits on delayed ACKs |
| Kernel receive timestamps | `--kernel-timestamps` | `SO_TIMESTAMPNS` via `recvmsg` | a "kernel wait" row: NIC → our read |
| SIMD level parser | always (build setting) | `target-cpu=x86-64-v2` in `rust/.cargo/config.toml` (section 4.5) | parsing 11–37% faster |
| Host settings | `sudo scripts/tune-linux.sh [--dry-run] 2,3` | prints or applies section 4.1's settings | – |
| Pinned tail harness | `BENCH_CPU=2 scripts/bench-tails.sh` | `taskset -c 2`; records isolated CPUs, kernel command line and governor | comparable runs |
| Jitter test | `tails --only jitter` | a thread spinning on the clock | shows whether a core is really isolated |

## 4. To add or change for Linux

Ordered by expected impact on p99 and p99.9.

### 4.1 The host: cores of their own for the feed threads

| Change | Removes | How | Expected impact |
|---|---|---|---|
| **CPU isolation** | other tasks, the scheduler tick, RCU callbacks on the feed cores | boot: `isolcpus=managed_irq,domain,2,3 nohz_full=2,3 rcu_nocbs=2,3` | p99.9 no longer set by interrupts; should fall towards the warm p99 (~0.4–5.5 µs) |
| **Interrupts elsewhere** | device interrupts on the feed cores | `/proc/irq/*/smp_affinity`: NIC queues to a housekeeping core on the NIC's NUMA node | part of the above |
| **Idle hyperthread sibling** | a second logical CPU sharing the core | isolate both siblings, or disable SMT for those cores | less variance in every stage |
| **Fixed frequency, shallow C-states** | clock ramp-up and deep-sleep exit after idle | `performance` governor; `tuned-adm profile latency-performance`, or `/dev/cpu_dma_latency` = 0 | most of the sparse-message slowdown |
| **Cache allocation (Intel CAT)** | other cores evicting our data from L3 | `resctrl`: reserve L3 ways for the feed cores | smaller, steadier cold-start cost |
| **Huge pages, THP `madvise`** | TLB misses; compaction stalls | explicit huge pages for receive buffers and books | small; fewer outliers |
| **Memory on the NIC's NUMA node** | remote-memory accesses | `numactl --cpunodebind --membind` | matters on 2-socket servers |
| **`SO_INCOMING_CPU`** | packets processed on one CPU and read on another | match the socket's receive CPU to the NIC queue's IRQ core | keeps the kernel's receive work on the right core |

**Verify:** `taskset -c 2 target/release/tails --only jitter` on each feed core. A
well-isolated core shows a handful of gaps over 1 µs per second and a maximum of a few
µs.

With isolation, `io_uring` and shallow C-states, the working set (code plus 16–64 KB of
book) stays in the core's private L1/L2, so no cache-warming between messages is needed.

### 4.2 Receiving without a system call per read

The feed thread spins on a non-blocking `read`. Three steps, each a larger change:

| Option | Code change | Expected impact |
|---|---|---|
| **Kernel busy polling** (`SO_BUSY_POLL`) | none (section 3) | `recv` spins on the NIC queue: no interrupt or wake-up; ~1–2 µs per receive on modern NICs (estimate) |
| **`io_uring`** (multishot receive, registered buffers, `SQPOLL` or busy-polled completions) | `ob-net`: a receive loop that reads completions from shared memory | no system call per read or idle spin (estimate: receive ~0.5–1 µs) |
| **Kernel bypass** (Onload / ef_vi, or DPDK / AF_XDP with a user-space TCP stack) | `ob-net`'s transport replaced; unchanged with Onload | wire to user space in ~1–2 µs on a supported NIC (estimate) |

The record layer and WebSocket decoder work on a caller-owned buffer, so none of these
changes touch TLS, parsing or the book. Recommended order: busy polling, then `io_uring`;
kernel bypass only if the kernel path still dominates.

### 4.3 TLS in the kernel (kTLS) and on the NIC

| Change | Code change | Expected impact |
|---|---|---|
| **kTLS receive** (`setsockopt(SOL_TLS, TLS_RX)`) | give the traffic secrets to the kernel instead of the record layer; key updates via rustls's `KernelConnection::update_rx_secret` (already used) | roughly neutral on the CPU (the same AES-GCM); enables the next row |
| **NIC TLS offload** (for example ConnectX `mlx5`) | none beyond kTLS | decryption leaves the CPU entirely |

The record layer stays as the fallback.

### 4.4 Measurement

| Change | Why |
|---|---|
| **`SO_TIMESTAMPING` with hardware timestamps** (NIC + PTP) | true wire → book latency |
| **Harness pinned to an isolated core** (`BENCH_CPU=2 scripts/bench-tails.sh`) | load no longer moves results |
| **Wire scenario from a second machine** | realistic NIC → book numbers instead of loopback |

### 4.5 The build

An environment `RUSTFLAGS` *replaces* `rust/.cargo/config.toml`'s `rustflags`. Any build
that sets it must repeat `-C target-cpu=x86-64-v2`, or the SIMD level parser is compiled
out (results stay correct; parsing is slower). CI's Linux jobs and `scripts/pgo.sh` do
this; `scripts/bench.sh` passes `target-cpu=native`, which includes it.

| Change | Expected impact |
|---|---|
| `target-cpu` for the actual server (`x86-64-v3`, or `native`) | small |
| **PGO trained on the Linux binary** (`scripts/pgo.sh`) | −10% to −16% per message; the profile must come from the same binary |

## 5. Expected result

Received bytes → published book, per message (Binance `depth20` + `bookTicker`, Bybit
50 + 1). The macOS column is measured; the Linux columns are **estimates**:

| | macOS, busy p50 / p99 / p99.9 | Linux, section 4.1 + busy polling | Linux, + `io_uring` |
|---|---|---|---|
| Read (socket + TLS + WS) | 3.5–3.9 / 23–31 / 57–118 µs | ~1.5–2.5 / ~3–5 / ~5–8 µs | ~0.7–1.2 / ~1.5–3 / ~3–5 µs |
| Parse + apply + publish | 0.36–0.56 µs p50; p99 0.4–5.5 µs | similar p50; p99.9 without interrupt spikes | the same |
| **Total** | 3.9–4.7 / 24–35 / 63–268 µs | **~2–3 / ~4–8 / < 10 µs** | **~1–2 / ~2–6 / ~4–8 µs** |

Large full-depth messages are CPU work and behave the same on both platforms: the
largest (25 KB, 1,177 levels) takes ~37 µs, three-quarters of it parsing.

## 6. macOS equivalents

| Linux | On macOS | Code |
|---|---|---|
| `SCHED_FIFO` | QoS class user-interactive, reported as `Hint` | `ob-os::set_realtime_priority` |
| `sched_setaffinity` | affinity tag, reported as `Hint` (refused on Apple Silicon); set after the QoS class | `ob-os::pin_current_thread`, `ob-app` |
| `mlockall`, `SO_BUSY_POLL`, `TCP_QUICKACK` | reported as `Unsupported` | `ob-os` |
| `SO_TIMESTAMPNS` on TCP | accepted but never delivered: reported as `Unsupported` | `ob-os::enable_rx_timestamps` |
| SSSE3/SSE4.1 kernel (x86-64-v2) | on for Intel Macs; on Apple Silicon the scalar parser runs. An ARM NEON kernel would also serve ARM Linux servers | `ob-simd` |

Of the macOS measurements, the p99 and p99.9 of OS-involving stages describe an
un-isolated machine; the costs of our own code (parse, apply, publish, TLS, queries)
carry over to Linux.

## 7. First run on a Linux host

1. `sudo scripts/tune-linux.sh --dry-run 2,3`, apply, reboot (isolation is a boot
   parameter).
2. `taskset -c 2 target/release/tails --only jitter`, and the same on core 3: a maximum
   gap of a few µs, or find what still runs there (`/proc/interrupts`, `ps -eLo psr`).
3. `cargo test --workspace --release`: the Linux-only paths in `ob-os` run for real.
4. `BENCH_CPU=2 scripts/bench-tails.sh`: the header must report `SIMD level parser: on`;
   compare with `rust/bench-results/` row by row.
5. `ob live --pin 2,3 --rt --lock-memory --busy-poll 50 --quickack --kernel-timestamps --latency`:
   every option must report `Applied`, and the "kernel wait" row appears.
6. Then, measuring each before and after: `io_uring` (section 4.2), kTLS (section 4.3),
   PGO (section 4.5).
