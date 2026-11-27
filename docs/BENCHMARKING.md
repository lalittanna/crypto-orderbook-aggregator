# Running the benchmarks

How to run every benchmark on one machine, check that the run is valid, and record the
results. A full run takes about 30–45 minutes, mostly unattended. Section 6 covers Apple
Silicon.

For results comparable with other runs: don't change the source, scripts or build
settings; if a step fails, record the command and the last 50 lines of its output; copy
numbers exactly as printed.

## 1. Prerequisites

| What | Check | Install |
|---|---|---|
| macOS (Apple Silicon or Intel) or Linux x86-64 | `uname -sm` | – |
| A C compiler (for the TLS library) | `xcode-select -p` on macOS | `xcode-select --install`; on Linux, the distribution's `build-essential` |
| rustup | `rustup --version` | <https://rustup.rs> |
| git, python3 | `git --version`, `python3 --version` | the Command Line Tools on macOS; the distribution's packages on Linux |
| Internet access | – | for dependencies and the live runs |

`rust/rust-toolchain.toml` pins the compiler (1.100.0); the first `cargo` command installs
it.

```bash
git clone <the repository URL>
cd <repository>/rust
cargo build --release --workspace      # first build: toolchain and crates (~5 min)
```

## 2. Prepare the machine

Machine load moves results by up to 50%. Before running:

1. Plug in the power and turn Low Power Mode off.
2. Quit every other application.
3. Don't use the machine during the run.
4. Wait until the load average is below ~2 (`sysctl -n vm.loadavg` on macOS, `uptime` on
   Linux). The run records it at the start and end.

## 3. Run everything

```bash
cd rust
scripts/run-benchmarks.sh            # everything, including 2 × 60 s live runs
scripts/run-benchmarks.sh --no-live  # without internet access
scripts/run-benchmarks.sh --quick    # a ~5-minute pipeline check; its numbers are not results
```

Results go into `bench-results/<machine>-<date>/` (with `-QUICK` appended for a quick
run):

| File | Contents | Takes |
|---|---|---|
| `environment.txt` | machine, OS, compiler, commit, load average, test totals | – |
| `tests.txt` | the full test suite, release build; **the run stops if a test fails** | ~3 min |
| `tails.txt` | the tail-latency harness: p50 / p90 / p99 / p99.9 / p99.99 / max per stage | ~5 min |
| `criterion.txt`, `criterion-summary.txt` | every criterion benchmark (75, from 11 targets), and one `[low median high]` line each | ~15–25 min |
| `live.txt`, `live-full-depth.txt` | 60 s live against Binance and Bybit with per-stage histograms (default streams, then Binance full depth) | 2 × 1 min |

`tails.txt` sections (described in [`LATENCY.md`](LATENCY.md), section 2): 1 pipeline
warm, 2 pipeline cold, 3 wire busy / sparse, 4 reader, 5 read stage taken apart,
6 message anatomy, 7 jitter.

## 4. Check the run

| Check | Where | Expected |
|---|---|---|
| All tests passed | `environment.txt`, line `tests:` | `0 failed` |
| Every feed scenario stayed on the normal path | `tails.txt`: search for `INVALID RUN` | no matches |
| Parser | `tails.txt` header, `SIMD level parser:` | `on` for x86-64; `OFF` on Apple Silicon (section 6) |
| Quiet machine | `environment.txt`, load average | below ~2 at the start |
| Healthy live runs | `live.txt`, `live-full-depth.txt`, per-venue counters | `resyncs 0`, `rejected 0`, `reconnects 0` |
| Every criterion benchmark ran | `criterion-summary.txt` | 75 lines |

## 5. Write `RESULTS.md`

Create `RESULTS.md` in the results folder with these sections, copying numbers as
printed:

```markdown
# Benchmark results: <machine model>

## Machine
<environment.txt, verbatim>

## Validity
<each check from section 4: passed / failed, with the value>

## A. Our code per message (tails.txt sections 1 and 2, row "read start → published")
| Stream | Warm p50 / p99 / p99.9 | Cold p50 / p99 / p99.9 |
| binance depth20+bookTicker | | |
| bybit orderbook.50+1 | | |
| binance full depth | | |

## B. The whole receive path (tails.txt section 3)
| | read p50 / p99 / p99.9 | read start → published p50 / p99 / p99.9 | sent → published p50 / p99 / p99.9 |
| Binance, busy | | | |
| Bybit, busy | | | |
| Binance, sparse | | | |
| Bybit, sparse | | | |

## C. The read stage, taken apart (tails.txt section 5), p50 / p99 / p99.9
| | Binance | Bybit |
| recv, data waiting | | |
| recv, nothing yet | | |
| rustls: all three | | |
| ours: decrypt in place | | |
| AES-128-GCM alone | | |

## D. Slowest messages (tails.txt section 6): the two tables verbatim

## E. Reader queries (tails.txt section 4), p50 / p99 / p99.9: writer idle | writer busy

## F. Jitter (tails.txt section 7): the gap row and the "interruptions per second" line

## G. Criterion (criterion-summary.txt): the lines starting with
- `pipeline/`, `full_depth_apply/`, `binance_depth20/`
- `read_top/`, `read_full_20x20/`, `contended/`
- `execution/`, `aggregator/`

## H. Live (live.txt, live-full-depth.txt): per venue, the stage table and the counter line

## Notes
<anything unusual: warnings, retries, load, thermal throttling, network trouble>
```

When comparing with another machine's run: CPU-bound rows (sections A, D, G) compare
directly; OS-involving rows (B, C's `recv` rows, F) mostly reflect each machine's OS and
load.

## 6. Apple Silicon

| | Effect |
|---|---|
| **The timer ticks every 41.7 ns** (24 MHz system counter) | per-sample timings come in 41.7 ns steps, so stages under ~100 ns show as 0, 42, 83… ns; use criterion's numbers for those (section G) |
| **No SIMD level parser** (`SIMD level parser: OFF`) | the kernel is x86-only; the scalar parser runs, correct but 11–37% slower on level-heavy messages |
| **Performance and efficiency cores** | the harness requests the user-interactive QoS class (`--rt`), which steers measured threads to performance cores |
| **No core isolation** | p99.9 of anything involving the OS is set by interruptions (section F) |
