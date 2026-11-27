# Running the benchmarks

How to run every benchmark on one machine and check that the run is valid. A full run
takes 30–45 minutes, mostly unattended. What each benchmark measures is described in
[LATENCY.md](LATENCY.md).

## 1. Prerequisites

| What | Check | Install |
|---|---|---|
| macOS (Apple Silicon or Intel) or Linux x86-64 | `uname -sm` | – |
| A C compiler (for the TLS library) | `cc --version` | `xcode-select --install` on macOS; `build-essential` on Linux |
| rustup | `rustup --version` | <https://rustup.rs> |
| git, python3 | `git --version`, `python3 --version` | included with the Command Line Tools on macOS; distribution packages on Linux |
| Internet access | – | for dependencies and the live runs |

`rust/rust-toolchain.toml` pins the compiler; the first `cargo` command installs it.

## 2. Prepare the machine

Machine load moves results, so before running: connect power and turn off low-power mode,
quit other applications, leave the machine idle during the run, and wait until the load
average is below ~2. The run records the load average at its start and end.

## 3. Run

```bash
cd rust
scripts/run-benchmarks.sh            # everything, including 2 × 60 s live runs
scripts/run-benchmarks.sh --no-live  # without internet access
scripts/run-benchmarks.sh --quick    # ~5-minute check of the pipeline; its numbers are not results
```

Results go into `bench-results/<machine>-<date>/` (`-QUICK` appended for a quick run):

| File | Contents |
|---|---|
| `environment.txt` | machine, OS, compiler, commit, load average, test totals |
| `tests.txt` | the full test suite in release; the run stops if a test fails |
| `tails.txt` | the tail-latency harness: p50 to p99.99 and max per stage |
| `criterion.txt`, `criterion-summary.txt` | every criterion benchmark, and one `[low median high]` line each |
| `live.txt`, `live-full-depth.txt` | 60 s live against both venues with per-stage histograms (default streams, then Binance full depth) |

## 4. Check the run

| Check | Where | Expected |
|---|---|---|
| All tests passed | `environment.txt`, line `tests:` | `0 failed` |
| Every feed scenario stayed on the normal path | `tails.txt` | no `INVALID RUN` |
| Parser | `tails.txt` header, `SIMD level parser:` | `on` on x86-64; `OFF` on Apple Silicon |
| Quiet machine | `environment.txt`, load average | below ~2 at the start |
| Healthy live runs | `live.txt`, `live-full-depth.txt`, per-venue counters | `resyncs 0`, `rejected 0`, `reconnects 0` |
| Every criterion benchmark ran | `criterion-summary.txt` | 75 lines |

When comparing machines, CPU-bound results (pipeline, message anatomy, criterion) compare
directly; OS-involving results (wire, `recv`, jitter) mostly reflect each machine's OS and
load.

## 5. Apple Silicon

- **Timer resolution:** the system counter ticks every 41.7 ns, so per-sample timings
  under ~100 ns come in 41.7 ns steps; use criterion's figures for those stages.
- **Scalar parser:** the SIMD level kernel is x86-only, so parsing level-heavy messages is
  11–37% slower.
- **Core types:** the harness requests the user-interactive QoS class, which steers the
  measured threads to performance cores.
