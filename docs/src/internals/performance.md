# Performance

All performance claims in this project are backed by measured data from
[Criterion.rs](https://bheisler.github.io/criterion.rs/book/) benchmarks (95%
confidence intervals across 3+ runs), synthetic 10M-row SQL timings
(`scripts/bench-sql.sh`), and real-data
[ClickBench `hits`](./hits-benchmark.md) benchmarks (`scripts/bench-hits.py`).
Improvements are accepted only when confidence intervals do not overlap or
strictly interleaved A/B runs confirm a clean win.

The Criterion benchmarks time the Rust aggregate state functions (`update`,
`combine`, `finalize`) in isolation; `scripts/bench-sql.sh` and
`scripts/bench-hits.py` time end-to-end SQL queries through DuckDB. See
[Benchmarking Methodology](../operations/benchmarking.md) for reproduction
instructions.

> **Hardware disclosure:** Sessions 24–26 (Criterion, `scripts/bench-sql.sh`,
> and the 10M ClickBench `hits` vs ClickHouse `26.12.1` comparison) were
> measured on a **shared, noisy-neighbor CPU** (Intel Core Ultra 7 155H, 22
> logical CPUs, Linux x86_64, Rust `1.100.1`, DuckDB `v2.0.1 LTS`). Always
> inspect min–max spreads alongside medians and compare only numbers measured
> on the same machine.

## Current Baseline

### Criterion Microbenchmarks (Rust Aggregate State)

Measured in `PERF.md` Session 24 on the shared, noisy-neighbor Intel Core Ultra
7 155H host (Linux x86_64, Rust `1.100.1`, `bench` profile, Criterion `0.8.2`,
95% CI of the mean; 10 samples at 100M/1B, 100 samples at 10M):

| Benchmark | Scale | Time [95% CI] | Throughput | Cost / Element |
|---|---|---|---|---|
| `sessionize_update` | 1 billion | 1.18 s [1.11, 1.26] | 845 Melem/s | 1.18 ns |
| `retention_combine` | 100 million | 104 ms [98.4, 109] | 959 Melem/s | 1.04 ns |
| `window_funnel_finalize` (8 conditions) | 100 million | 468 ms [445, 492] | 214 Melem/s | 4.68 ns |
| `window_funnel_events_finalize` (8 conditions) | 100 million | 468 ms [419, 511] | 214 Melem/s | 4.68 ns |
| `sequence_match` | 100 million | 432 ms [430, 435] | 232 Melem/s | 4.32 ns |
| `sequence_count` | 100 million | 472 ms [471, 473] | 212 Melem/s | 4.72 ns |
| `sequence_match_events` | 100 million | 430 ms [429, 432] | 232 Melem/s | 4.30 ns |
| `sequence_next_node` (unique values) | 10 million | 265 ms [242, 280] | 37.8 Melem/s | 26.5 ns |
| `sequence_next_node_realistic` (100 distinct values) | 10 million | 178 ms [162, 196] | 56.1 Melem/s | 17.8 ns |

### SQL Timings (`scripts/bench-sql.sh`)

10 million rows in 100,000 groups of 100 events; fresh `duckdb` `v2.0.1 LTS`
process per query, median [min–max] of 7 runs (release profile with
`overflow-checks = true`, includes process startup, `LOAD`, scan, and grouping;
measured on the same shared, noisy-neighbor CPU).

**4 threads (`threads=4` — `v0.11.0` & Session 24 vs final `v0.12.0` Session 26):**

| Query | v0.11.0 (S24) | v0.12 (S24) | **v0.12.0 final (S26)** | Speedup vs v0.11.0 |
|---|---|---|---|---|
| `window_funnel`, 3 steps | 0.586 [0.540-0.601] | 0.556 [0.530-0.587] | **0.498 [0.484-0.529]** | **1.18x** |
| `window_funnel_events` | 0.573 [0.545-0.591] | 0.530 [0.525-0.561] | **0.527 [0.510-0.553]** | **1.09x** |
| `sequence_count('(?1).*(?2).*(?3)')` | 0.600 [0.589-0.630] | 0.592 [0.568-0.603] | **0.506 [0.480-0.525]** | **1.19x** |
| `sequence_match_events('(?1).*(?2)')` | 0.586 [0.576-0.589] | 0.562 [0.544-0.576] | **0.485 [0.468-0.527]** | **1.21x** |
| `sequence_next_node` | 1.434 [1.319-1.756] | 0.875 [0.860-0.951] | **0.771 [0.757-0.799]** | **1.86x** |
| `retention`, 3 conditions | 0.167 [0.164-0.170] | 0.208 [0.206-0.221] | 0.214 [0.206-0.217] | 0.78x\* |
| `sessionize` over `PARTITION BY u ORDER BY ts` | 0.833 [0.812-0.845] | 0.839 [0.835-0.859] | 0.851 [0.841-0.871] | 0.98x |
| `window_funnel` over one 10M-row group | 0.239 [0.235-0.454] | 0.261 [0.258-0.273] | 0.272 [0.261-1.620] | 0.88x\* |

**1 thread (`threads=1`, Session 24 alternating medians of 7 reps):**

| Query | v0.11.0 | v0.12-pre (`3baa221`) | v0.12 (S24) | Speedup (vs v0.11 / vs pre) |
|---|---|---|---|---|
| `window_funnel`, 3 steps | 0.830 | 0.818 | 0.788 | 1.05x / 1.04x |
| `window_funnel_events` | 0.894 | 0.823 | 0.784 | 1.14x / 1.05x |
| `sequence_count('(?1).*(?2).*(?3)')` | 0.929 | 0.960 | 0.917 | 1.01x / 1.05x |
| `sequence_match_events('(?1).*(?2)')` | 0.917 | 0.969 | 0.910 | 1.01x / 1.06x |
| `sequence_next_node` | 2.346 | 2.946 | 1.489 | **1.58x / 1.98x** |
| `retention`, 3 conditions | 0.294 | 0.297 | 0.314 | 0.94x / 0.95x\* |
| `sessionize` over `PARTITION BY u ORDER BY ts` | 2.409 | 2.627 | 2.418 | 1.00x / 1.09x |
| `window_funnel` over one 10M-row group | 0.365 | 0.358 | 0.368 | 0.99x / 0.97x\* |

\*Each measurement launches a fresh `duckdb` process and runs `LOAD`:
registering 1,810 overloads on DuckDB 2.0.1 (vs 1,048 in `v0.12-pre` and 540 in
`v0.11.0`) adds `+12–41 ms` of one-time `LOAD` registration time (`100.4 ms` vs
`81.8 ms` / `68.3 ms` warm CLI+`LOAD`), which accounts for the delta on
`retention` and the single 10M-row `window_funnel` group.

For real-world web-analytics SQL timings (10M ClickBench `hits` vs ClickHouse
`26.12.1` and the archived 100M-row `v0.11.0` run), see the
[ClickBench `hits` Benchmark](./hits-benchmark.md).

## Algorithmic Complexity

| Function | Update | Combine | Finalize | Space |
|---|---|---|---|---|
| `sessionize` | O(1) | O(1) | O(1) | O(1) — 56 B inline `FfiState` |
| `retention` | O(k) | O(1) | O(k) | O(1) — 24 B inline `FfiState` (`u32` bitmask) |
| `window_funnel` | O(1) | O(m) | O(1) short-circuit; else O(n·k) scan (Kuhn matching on `strict_once` ties) | O(n) — 16 B/event |
| `window_funnel_events` | O(1) | O(m) | O(1) short-circuit; else O(n·k) scan + path recording | O(n) — 16 B/event + 320 B stack path |
| `sequence_match` | O(1) | O(m) | O(1) short-circuit; O(n) fast paths; else O(s·n) | O(n) events + O(n) bytes rolling bitsets |
| `sequence_count` | O(1) | O(m) | O(1) short-circuit; O(n) fast paths; else O(s·n) | O(n) events + O(n·s) bits + O(n) `i32` scratch |
| `sequence_match_events` | O(1) | O(m) | O(1) short-circuit; O(n) fast paths; else O(s·n) | O(n) events + O(n·s) bits + O(n) `i32` scratch |
| `sequence_next_node` | O(1) | O(m) | O(1) `has_anchor` short-circuit; else O(n) anchor + top-K selection | O(n) — 24 B `StoredEvent` (`<= 10 B` inline) + external bytes for `> 10 B` |

Where `n` = events in group, `m` = events in source state, `k` = conditions (up
to 32), `s` = pattern steps (up to 1,024). Finalize of `window_funnel*` and
`sequence_*` checks `(timestamp, conditions)` order in O(n) and skips
`O(n log n)` `pdqsort` whenever input is already ordered. `sequence_next_node`
never sorts all `n` events (zero-swap stack scan for `k <= 4`; partition +
`select_nth_unstable_by` + O(k log k) sort for `5 <= k <= 32`).

## Optimization History

`PERF.md` records all 26 optimization sessions (Sessions 1 through 26). Each
change below was measured independently with before/after Criterion CIs or
interleaved SQL runs (except where noted as negative results).

### Event Bitmask Optimization (Session 1)

Replaced `Vec<bool>` per event with a `u8` bitmask (later widened zero-cost to
`u32` in Session 6), eliminating per-event heap allocation and enabling `Copy`
semantics. The `Event` struct shrank from 32+ bytes + heap to 16 bytes with
zero heap allocation.

| Function | Scale | Before | After | Speedup |
|---|---|---|---|---|
| `window_funnel` | 1,000 events | 18.6 us | 1.65 us | 11.3x |
| `window_funnel` | 100,000 events | 2.35 ms | 188 us | 12.5x |
| `sequence_match` | 10,000 events | 260 us | 28.0 us | 9.3x |

### In-Place Combine (Session 2)

Replaced O(N²) merge-allocate combine with O(N) in-place extend, switched to
unstable `pdqsort`, and eliminated redundant pattern cloning.

| Function | Scale | Before | After | Speedup |
|---|---|---|---|---|
| `window_funnel_combine` | 100 states | 10.9 us | 466 ns | 23x |
| `window_funnel_combine` | 1,000 states | 781 us | 3.03 us | 258x |
| `window_funnel_combine` | 10,000 states | 75.3 ms | 30.9 us | 2,436x |

### NFA Lazy Matching (Session 3 — historical, engine replaced in Session 19)

Fixed `.*` exploration order in the original backtracking NFA executor from
greedy to lazy, eliminating O(n²) backtracking on common patterns (1,961× at
1M events: 4.43 s → 2.23 ms). Later replaced entirely in Session 19 by the
worst-case O(s · n) feasibility-then-greedy matcher.

### Billion-Row Benchmarks (Session 4)

Expanded benchmarks to 100M for event-collecting functions and 1B for
O(1)-state functions (`sessionize_update` 1.21 s = 824 Melem/s;
`retention_combine` 3.06 s = 327 Melem/s — later capped at 100M in the bench
harness; `window_funnel` 898 ms; `sequence_match` 1.08 s; `sequence_count`
1.57 s).

### Presorted Detection + 32-Condition Support (Session 6)

Added an O(n) presorted check before `pdqsort` and widened the bitmask from
`u8` (8 conditions) to `u32` (32 conditions) at zero struct-size cost (`Event`
remains 16 bytes due to `i64` alignment padding).

### Negative Results (Session 7)

Documented to prevent redundant exploration:
- **LSD Radix Sort**: 4.3× slower at 100M events due to poor scatter cache locality on 16-byte embedded-key structs.
- **Branchless `sessionize`**: 5–10% slower; branch predictor achieves ~99% accuracy on monotonic streams.
- **`retention_update` micro-optimization**: Not attempted; harness bottleneck was `Vec<bool>` allocation rather than the scalar bitmask loop.

### `sequence_next_node` & `Arc<str>` (Sessions 8–9 — superseded in Sessions 21 & 24)

Implemented `sequence_next_node` and replaced `Option<String>` with
`Option<Arc<str>>` (1.8×–5.8× faster update+finalize; 2.8×–6.4× faster
combine; a separate `Vec<String>` pool regressed 10–55% due to dual-vector
indirection). Later superseded in v0.10.1 (Session 21: single byte buffer per
state) and v0.12.0 (Session 24: 24-byte `StoredEvent` packing `<= 10 B` strings
inline).

### E2E Validation & FFI Bug Fixes (Session 10)

Added real DuckDB CLI E2E tests and caught three critical FFI bugs that all 375
passing unit tests at the time (now 610) missed: entry-point pointer arithmetic
segfault, missing `duckdb_aggregate_function_set_name`, and missing config
propagation in `combine_in_place`.

### Fast-Path Linear Scans (Session 11 — NFA replaced in Session 19)

Added O(n) fast-path classification for adjacent and wildcard-separated
patterns (`sequence_count` improved 56–60% at 1K–1M events combined with stack
reuse). A first-condition pre-check regressed 0–8% and was reverted.

### Feasibility-Then-Greedy Sequence Matcher & Run-Based Update (Sessions 19–22)

- **Session 19**: Replaced the backtracking NFA (which remained quadratic when
  a pattern failed to complete: 8.3–9.1 s at 32k events) with the worst-case
  O(s · n) feasibility-then-greedy matcher (normalized gaps, monotonic
  two-pointer gate cursors, bit-parallel Shift-And for adjacent patterns up to
  1,024 steps).
- **Session 20**: Eliminated per-row allocations and added run-based chunk
  updates (`validity_words`).
- **Session 21 (v0.11.0)**: Replaced per-event `Arc<str>` in
  `sequence_next_node` with one contiguous byte buffer and 24-byte records
  (`6.85 s → 3.33 s` SQL; `0.42–0.48×` Criterion ingest cost).
- **Session 22**: Identified and fixed the `strict_once` tie-group quadratic
  cliff with Kuhn maximum matching.

### Session 24 (v0.12.0): Inline `StoredEvent`, `SmallVec/union`, Cache-Line `sessionize`, and `strict_once` Burst Collapse

Measured on the shared, noisy-neighbor Intel Core Ultra 7 155H host (DuckDB
`v2.0.1 LTS`, Rust `1.100.1`, 7 alternating reps):

- **`sequence_next_node` Variant 5A-2**: 24-byte `Copy` `StoredEvent` packs
  `<= 10 B` UTF-8 values inline + `SmallVec<[StoredEvent; 2]>` (`FfiState` =
  104 B). `scripts/bench-sql.sh` dropped `1.434 s → 0.875 s` (`1.64×` vs
  v0.11.0; `1.83×` vs `v0.12-pre` at `t=4`), 1M tiny 2-row groups improved
  `3.42×` (`0.978 → 0.286 s`), long 36 B URLs and unique 16 B strings improved
  `1.06×`, and `LIMIT 10` RSS leak on 1–2 event `<= 10 B` groups dropped
  `+45.50 MB → +0.00 MB/query`.
- **Compact inline `FfiState<T>` + `smallvec/union`**: `SessionizeBoundaryState`
  packed to 48 B (`56 B` `FfiState`, single cache line, `Copy`),
  `WindowFunnelState` 64 B (`72 B`), `SequenceState` 72 B (`80 B`). Small 1–2
  matching-event `window_funnel` groups dropped their `LIMIT 10` RSS leak from
  `+22.77 MB` to `+0.01 MB/query`.
- **`strict_once` non-candidate span collapse & `i32` `DeltaBuf`**: 5M-row
  same-timestamp `strict_once` burst improved `1.93×` (`0.856 → 0.444 s`);
  `Vec<i32>` `DeltaBuf` halved difference-array scratch RAM (`80 → 40 MB` at
  10M events).

### Session 25 (v0.12.0): Thread-Local Pattern Cache, `PreparedPattern`, O(n) `sequence_next_node` Selection & First-Spill Tuning

100% safe Rust on the same shared, noisy-neighbor host:
- **8-slot TLS pattern cache & `PreparedPattern`**: Eliminated per-chunk
  re-parsing and ~40M `replace_pattern` atomic RMWs, moved `Matcher` scratch
  onto stack-inline `SmallVec`s, and hoisted reusable `Vec<i64>` buffers in
  `*_events` finalize (`1.14×–1.29×` faster on 10M-row in-memory `t=4` queries).
- **O(n) `sequence_next_node` anchor + top-K selection & first-spill jump**:
  Replaced `finalize_str`'s full `O(n log n)` sort with O(n) selection across
  all 6 valid `(Direction, Base)` pairs and jumped first heap spills `2 → 8`
  (`window_funnel`/`sequence_*`) and `2 → 16` (`sequence_next_node`), bringing
  `bench-sql.sh` `sequence_next_node` down to `0.787 s`.
- **Negative Result #6**: Widening `SmallVec<[Event; 2]>` → `[Event; 4]`
  regressed MaxRSS by `+72.9 MB` (+19.5%) and slowed tiny-group and
  single-thread `strict_order` workloads by `-9% to -13%`; rejected.

### Session 26 (v0.12.0): Lock-Free Pattern Interning, Zero-Byte O(1) Short-Circuits & Read-Only Non-Matching Rows

Driven by real-world ClickBench `hits` (10M rows, 1.53M users) profiling on the
same shared, noisy-neighbor host (100% safe Rust, zero struct-size growth):
- **Lock-free `pattern_slot: u16` interning**: Static 256-slot
  `[OnceLock<InternedPattern>; 256]` table for `<= 128 B` SQL patterns
  eliminated 12M–24M cross-core `Arc` atomic RMWs across parallel partial
  states (`1.21×–1.59×` faster `sequence_*` on ClickBench `hits`).
- **Zero-byte `seen_conditions: u32` & `has_anchor: bool` O(1) short-circuits +
  read-only non-matching rows**: Rejected impossible/1-step groups in O(1)
  without sorting, avoided dirtying hash-table cache lines on non-matching rows,
  and hoisted `seen_run` accumulation into a register — lowering fresh-process
  `scripts/bench-sql.sh` (`t=4`) to `0.498 s` (`window_funnel`), `0.506 s`
  (`sequence_count`), `0.485 s` (`sequence_match_events`), and `0.771 s`
  (`sequence_next_node` — `1.86×` vs `v0.11.0`).

## Benchmark Inventory

| Benchmark | Function | Input Sizes |
|---|---|---|
| `sessionize_update` | `sessionize` | 100 to 1 billion |
| `sessionize_combine` | `sessionize` | 100 to 100 million |
| `retention_update` | `retention` | 4, 8, 16, 32 conditions |
| `retention_combine` | `retention` | 100 to 100 million |
| `window_funnel_finalize` | `window_funnel` | 100 to 100 million |
| `window_funnel_combine` | `window_funnel` | 100 to 1 million |
| `window_funnel_events_finalize` | `window_funnel_events` | 10,000 to 100 million |
| `sequence_match` | `sequence_match` | 100 to 100 million |
| `sequence_count` | `sequence_count` | 100 to 100 million |
| `sequence_combine` | `sequence_*` | 100 to 1 million |
| `sequence_match_time_constraint` | `sequence_count` (with `(?t<=...)`) | 100,000 and 1 million |
| `sequence_match_events` | `sequence_match_events` | 100 to 100 million |
| `sequence_match_events_combine` | `sequence_match_events` | 100 to 1 million |
| `sort_events` | (isolated; reverse-ordered timestamps with jitter) | 100 to 100 million |
| `sort_events_presorted` | (isolated) | 100 to 100 million |
| `sequence_next_node` | `sequence_next_node` | 100 to 10 million |
| `sequence_next_node_combine` | `sequence_next_node` | 100 to 1 million |
| `sequence_next_node_realistic` | `sequence_next_node` | 100 to 10 million |

## Reproduction

```bash
# Criterion microbenchmarks (Rust aggregate states)
cargo bench
cargo bench -- sessionize
cargo bench -- window_funnel

# Synthetic 10M-row SQL timings
scripts/bench-sql.sh "$(command -v duckdb)" build/release/behavioral.duckdb_extension
```

Full optimization history with raw Criterion tables, 95% CIs, and methodology
details is maintained in
[`PERF.md`](https://github.com/tomtom215/duckdb-behavioral/blob/main/PERF.md)
and [Benchmarking Methodology](../operations/benchmarking.md).
