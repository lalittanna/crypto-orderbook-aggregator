# Benchmark results

Each run of `scripts/run-benchmarks.sh` writes a folder here (`<machine>-<date>/`, with a
`RESULTS.md` following `docs/BENCHMARKING.md`). Each run of `scripts/bench-tails.sh`
alone writes one `tails-<machine>-<date>.txt` file.

| Run | Machine | Load average (start → end) | Notes |
|---|---|---|---|
| `Apple-M2-Pro-20261126-212956/` | Apple M2 Pro, macOS | 4.2 → 3.3 | full run; scalar parser (ARM) |
| `tails-MacBookPro15,2_-20261126-122250.txt` | Intel Core i7-8569U, macOS 15.6 | 2.4 → 7.0 | tail harness; rustls decrypting the data |
| `tails-MacBookPro15,2_-20261126-130544.txt` | the same | 9.0 → 3.5 | with the TLS record layer; heavily loaded, so OS-involving rows are unreliable |
| `tails-MacBookPro15,2_-20261126-140506.txt` | the same | 10.8 → 5.7 | with the SIMD level parser; heavily loaded, as above |

Comparing runs: rows for our own code (pipeline warm and cold, message anatomy, criterion)
compare across machines; OS-involving rows (wire, `recv`, jitter) mostly describe each
machine's OS and load.
