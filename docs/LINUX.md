# Running on Linux

The target platform is Linux on x86-64, with one isolated core per venue feed. This guide
covers where to run, how to prepare the host, how to start `ob`, how to check the result,
and the planned I/O work.

**Status:** CI's Ubuntu jobs build and test every crate with `target-cpu=x86-64-v2`. The
system has not yet been measured on a tuned Linux host.

## 1. Location

Network latency to the venues outweighs any processing cost, so each feed should run in
its venue's region:

| Venue | Matching engine |
|---|---|
| Binance USDⓈ-M futures | AWS Tokyo (ap-northeast-1) |
| Bybit linear | AWS Singapore (ap-southeast-1) |

A strategy acting on both venues at once has to choose where it runs; the
Tokyo–Singapore link (≈ 70 ms round trip) is then the latency that matters.

## 2. Host tuning

Each feed thread spins on its socket, so it needs a core of its own.
`scripts/tune-linux.sh` prints the boot parameters for isolation, and prints
(`--dry-run`) or applies interrupt affinity, the governor, C-states and THP for the given
cores. The remaining settings are manual.

```bash
sudo scripts/tune-linux.sh --dry-run 2,3
```

| Setting | Purpose | How |
|---|---|---|
| **CPU isolation** | keep other tasks, the scheduler tick and RCU callbacks off the feed cores | boot: `isolcpus=managed_irq,domain,2,3 nohz_full=2,3 rcu_nocbs=2,3` |
| **Interrupt affinity** | keep device interrupts off the feed cores | `/proc/irq/*/smp_affinity`: NIC queues to a housekeeping core on the NIC's NUMA node |
| **Fixed frequency, shallow C-states** | no clock ramp-up or deep-sleep exit after idle | `performance` governor; `tuned-adm profile latency-performance`, or `/dev/cpu_dma_latency` = 0 |
| **THP `madvise`** | no compaction stalls | `/sys/kernel/mm/transparent_hugepage/enabled` |
| **Idle hyperthread sibling** | no second logical CPU sharing the core | isolate both siblings, or disable SMT for those cores |
| **NUMA locality** | memory and NIC on the feed cores' node | `numactl --cpunodebind --membind` |
| **Cache allocation (Intel CAT), optional** | other cores can't evict the feed's data from L3 | `resctrl`: reserve L3 ways for the feed cores |
| **Explicit huge pages, optional** | fewer TLB misses | huge pages for receive buffers and books |

Isolation is a boot parameter, so a reboot is needed after applying it.

## 3. Starting `ob`

```bash
ob live --pin 2,3 --rt --lock-memory --busy-poll 50 --quickack --kernel-timestamps --latency
```

| Flag | Linux mechanism | Effect | Requirement |
|---|---|---|---|
| `--pin 2,3` | `sched_setaffinity` | each feed thread stays on its core | – |
| `--rt` | `SCHED_FIFO` | feed threads are never queued behind normal threads | `CAP_SYS_NICE`; **only on isolated cores**, since a spinning FIFO thread never yields |
| `--lock-memory` | `mlockall(MCL_CURRENT \| MCL_FUTURE)` | no page faults on the hot path | `CAP_IPC_LOCK` or a sufficient `memlock` limit |
| `--busy-poll 50` | `SO_BUSY_POLL` | `recv` polls the NIC queue instead of waiting for an interrupt | `CAP_NET_ADMIN` above the system default |
| `--quickack` | `TCP_QUICKACK`, re-armed after each read | the sender never waits on delayed ACKs | – |
| `--kernel-timestamps` | `SO_TIMESTAMPNS` via `recvmsg` | adds a "kernel wait" stage (NIC → read) to `--latency` | – |
| `--latency` | – | per-stage latency histograms | – |

At start-up `ob` prints, for each option, whether the OS applied it (`Applied`), offered
something weaker (`Hint`) or refused it (`Unsupported`). A refused option is never fatal.

## 4. Checking the host

1. **Isolation:** `taskset -c 2 target/release/tails --only jitter`, and the same on each
   feed core. A well-isolated core shows a handful of gaps over 1 µs per second and a
   maximum gap of a few µs. Otherwise, find what still runs there (`/proc/interrupts`,
   `ps -eLo psr`).
2. **Tests:** `cargo test --workspace --release` runs the Linux-only paths in `ob-os` for
   real.
3. **Benchmarks:** `BENCH_CPU=2 scripts/bench-tails.sh` runs the tail harness pinned to
   core 2 and records the isolated CPUs, kernel command line and governor. Its header must
   report `SIMD level parser: on`.
4. **Start-up report:** `ob live` with the flags above must report `Applied` for every
   option, and the "kernel wait" stage must appear.

## 5. Build

`rust/.cargo/config.toml` sets `target-cpu=x86-64-v2` for Linux, which the SIMD level
parser needs. An environment `RUSTFLAGS` **replaces** that setting, so any build that sets
`RUSTFLAGS` must repeat `-C target-cpu=x86-64-v2`, or the parser silently falls back to
the scalar path. CI and `scripts/pgo.sh` do this; `scripts/bench.sh` uses
`target-cpu=native`, which includes it.

Optional:
- `target-cpu` for the production server (`x86-64-v3`, or `native` when the build and run
  hosts match).
- PGO (`scripts/pgo.sh`), trained and used on the same binary.

## 6. Planned I/O work

In recommended order, each measured before and after on the target host. Gains are
estimates.

| Change | Code change | Expected gain |
|---|---|---|
| **Kernel busy polling** | none: `--busy-poll` | no interrupt or wake-up per receive |
| **`io_uring`** (multishot receive, registered buffers, `SQPOLL`) | a new receive loop in `ob-net` | no system call per read or idle spin |
| **Kernel TLS receive** (`setsockopt(SOL_TLS, TLS_RX)`) | hand the traffic secrets to the kernel instead of the record layer (rustls's `KernelConnection` already provides them) | neutral on the CPU; enables NIC TLS offload |
| **NIC TLS offload** (for example ConnectX `mlx5`) | none beyond kernel TLS | decryption leaves the CPU |
| **Hardware timestamps** (`SO_TIMESTAMPING`, NIC + PTP) | the receive path's timestamp option | true wire → book latency |
| **Kernel bypass** (Onload / ef_vi, or DPDK / AF_XDP with a user-space TCP stack), only if the kernel path still dominates | `ob-net`'s transport; none with Onload | the kernel network stack leaves the path |

The TLS record layer and WebSocket decoder work on a caller-owned buffer, so none of
these changes touch TLS, parsing or the books.

## 7. On macOS

macOS is supported for development. The same flags request the nearest equivalents and
report them:

| Linux | macOS |
|---|---|
| `SCHED_FIFO` | QoS class user-interactive (`Hint`) |
| `sched_setaffinity` | affinity tag (`Hint`; refused on Apple Silicon) |
| `mlockall`, `SO_BUSY_POLL`, `TCP_QUICKACK`, `SO_TIMESTAMPNS` | `Unsupported` |
| SIMD level parser | on for Intel Macs; Apple Silicon runs the scalar parser |

macOS cannot isolate a core, so the p99 and p99.9 of OS-involving stages measured there
describe the OS, not the code.
