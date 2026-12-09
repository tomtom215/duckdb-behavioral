# Benchmarking

This page documents the three-tier benchmark infrastructure — Criterion.rs
microbenchmarks, synthetic 10M-row SQL timings (`scripts/bench-sql.sh`), and
real-data ClickBench `hits` benchmarks (`scripts/bench-hits.py`) — along with
measurement discipline and reproduction commands.

For measured results and optimization history, see
[Performance](../internals/performance.md) and the
[ClickBench `hits` Benchmark](../internals/hits-benchmark.md).

---

## Tier 1: Criterion.rs Microbenchmarks (Rust Aggregate States)

Seven Criterion.rs (`0.8`) benchmark files time the Rust aggregate states
(`update`, `combine`, `finalize`) in isolation without DuckDB SQL overhead:

- **Sample size:** 100 samples by default, reduced to 10 for large scales
  (`>= 10M` in `window_funnel_bench`, `>= 1M` in `sequence_next_node_bench`,
  `>= 100M` in the remaining suites)
- **Confidence level:** 95% confidence intervals with built-in outlier analysis
- **Statistical bar:** A change is accepted as a speedup only when 95%
  confidence intervals do not overlap across 3+ runs

| Benchmark | Functions | Max Scale | Memory / State Footprint |
|---|---|---|---|
| `sessionize_bench` | `sessionize_update` (1B), `sessionize_combine` (100M) | **1 billion** (update) / 100M (combine) | O(1) — 56 B inline `FfiState` |
| `retention_bench` | `retention_update` (4–32 conds), `retention_combine` (100M) | 100 million | O(1) — 24 B inline `FfiState` |
| `window_funnel_bench` | `finalize`, `combine`, `window_funnel_events_finalize` | 100 million | 16 B/event (`SmallVec<[Event; 2]>`) |
| `sequence_bench` | `match`, `count`, `combine`, `sequence_match_time_constraint` | 100 million | 16 B/event (`SmallVec<[Event; 2]>`) |
| `sort_bench` | reverse-ordered with jitter, presorted | 100 million | 16 B/event + clone |
| `sequence_next_node_bench` | `update` + `finalize`, `combine`, `realistic` (100 distinct values) | 10 million | 24 B `StoredEvent` (`<= 10 B` inline) + external bytes for `> 10 B` |
| `sequence_match_events_bench` | `update` + `finalize`, `combine` | 100 million | 16 B/event (`SmallVec<[Event; 2]>`) |

### Running Criterion Benchmarks

```bash
# Run all Criterion benchmarks (full 100M/1B suite takes significant time)
cargo bench

# Run a single benchmark target or group
cargo bench --bench sessionize_bench
cargo bench --bench window_funnel_bench
cargo bench --bench sequence_bench -- sequence_match
cargo bench --bench sequence_next_node_bench

# Convenience runner script (saves timestamped logs)
./scripts/run-benchmarks.sh

# Compile-check all benchmarks without running (CI checks this via `cargo clippy --all-targets`)
cargo bench --no-run
```

Criterion writes interactive HTML reports to
`target/criterion/report/index.html` and prints 95% CIs on stdout (illustrative
format):

```
sequence_match/100000000
    time:   [430.1 ms 432.4 ms 434.8 ms]
    thrpt:  [230.0 Melem/s 231.3 Melem/s 232.5 Melem/s]
```

---

## Tier 2: Synthetic 10M-Row SQL Timings (`scripts/bench-sql.sh`)

`scripts/bench-sql.sh` generates 10 million rows across 100,000 groups (100
events per group) and runs eight end-to-end SQL queries in fresh `duckdb`
processes (including process startup, `LOAD`, scan, grouping, and finalize),
reporting median and `[min–max]` wall time:

```bash
make configure release
scripts/bench-sql.sh "$(command -v duckdb)" build/release/behavioral.duckdb_extension
```

When comparing two extension builds side by side, DuckDB derives its entry-point
symbol (`behavioral_init_c_api`) from the filename — keep each build named
`behavioral.duckdb_extension` in a separate directory, and alternate **BEFORE**
and **AFTER** runs on an idle machine so thermal drift or shared-host noise
affects both arms equally.

---

## Tier 3: Real-Data ClickBench `hits` Benchmark (`scripts/bench-hits.py`)

`scripts/bench-hits.py` downloads SHA-256-verified partitions of ClickBench's
real web-analytics `hits` dataset (1M, 10M, or all 99,997,497 rows), runs 11
queries (including `scan` floor and pure-SQL baselines for `sessionize` and
`retention`), verifies exact result parity across repetitions and thread counts,
and records JSON + Markdown output in `benches/hits/results/`:

```bash
scripts/bench-hits.py fetch --partitions 10
scripts/bench-hits.py run --duckdb "$(command -v duckdb)" \
    --extension build/release/behavioral.duckdb_extension --partitions 10

# Regenerate the SVG charts from checked-in JSON results
python3 -I scripts/bench-hits-charts.py
```

---

## Shared / Noisy-Neighbor CPU Discipline

Recent sessions (`PERF.md` Sessions 24–26, including the 10M ClickBench `hits`
comparison against ClickHouse `26.12.1`) were measured on a **shared,
noisy-neighbor CPU**. Whenever running benchmarks on a shared or thermally
constrained machine:

1. Never compile Rust or run heavy background work while timing queries.
2. Always run strictly **interleaved A/B rounds** (A → B → A → B, or reversed
   order between rounds) rather than running all A reps before all B reps.
3. Report medians **and** `[min–max]` spreads (or 95% CIs), compare only
   same-machine numbers, and reject/document changes whose ranges overlap
   (see the six documented negative results in
   [`PERF.md`](https://github.com/tomtom215/duckdb-behavioral/blob/main/PERF.md)).
