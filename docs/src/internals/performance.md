# Performance

All performance claims in this project are backed by measured data from
[Criterion.rs](https://bheisler.github.io/criterion.rs/book/) benchmarks with
95% confidence intervals, validated across three or more consecutive runs.
Improvements are accepted only when confidence intervals do not overlap.

The Criterion benchmarks are microbenchmarks of the Rust aggregate state
(update, combine, finalize), not end-to-end SQL queries through DuckDB.
`scripts/bench-sql.sh` times the SQL queries (10 million rows, 100,000 groups,
4 threads); its numbers are in the [SQL timings](#sql-timings) below.

## Current Baseline

Measured in PERF.md Session 24 on an Intel Core Ultra 7 155H (22 logical CPUs),
Linux x86_64, Rust 1.100.1, `bench` profile, Criterion 0.8.2 (95% CI of the
mean). Absolute numbers vary by hardware; compare only with numbers taken on
the same machine in the same session.

### Headline Numbers

| Benchmark | Scale | Time [95% CI] | Throughput |
|---|---|---|---|
| `sessionize_update` | 1 billion | 1.18 s [1.11, 1.26] | 845 Melem/s |
| `retention_combine` | 100 million | 104 ms [98.4, 109] | 959 Melem/s |
| `window_funnel_finalize` (8 conditions) | 100 million | 468 ms [445, 492] | 214 Melem/s |
| `window_funnel_events_finalize` (8 conditions) | 100 million | 468 ms [419, 511] | 214 Melem/s |
| `sequence_match` | 100 million | 432 ms [430, 435] | 232 Melem/s |
| `sequence_count` | 100 million | 472 ms [471, 473] | 212 Melem/s |
| `sequence_match_events` | 100 million | 430 ms [429, 432] | 232 Melem/s |
| `sequence_next_node` | 10 million | 265 ms [242, 280] | 37.8 Melem/s |
| `sequence_next_node_realistic` (100 distinct values) | 10 million | 178 ms [162, 196] | 56.1 Melem/s |

The 100-million and 1-billion rows have 10 samples each.

### Per-Element Cost

| Function | Cost per Element |
|---|---|
| `sessionize` | 1.18 ns |
| `retention` | 1.04 ns |
| `window_funnel` | 4.68 ns |
| `window_funnel_events` | 4.68 ns |
| `sequence_match` | 4.32 ns |
| `sequence_count` | 4.72 ns |
| `sequence_match_events` | 4.30 ns |
| `sequence_next_node` (unique values) | 26.5 ns |
| `sequence_next_node` (100 distinct values) | 17.8 ns |

### SQL timings

`scripts/bench-sql.sh`: 10 million rows in 100,000 groups of 100 events,
wall time in seconds of a fresh `duckdb` v2.0.1 LTS (Cyanoptera) process,
median [min-max] of 7 alternating reps (release profile with
`overflow-checks = true`, includes process startup, `LOAD`, scan, and grouping).
Measured in PERF.md Session 24 on the same Intel Core Ultra 7 155H machine as
the Criterion numbers above, comparing `v0.11.0`, `v0.12-pre (3baa221)`, and
`v0.12-final`:

**4 threads (`threads=4`):**

| Query | v0.11.0 | v0.12-pre (3baa221) | v0.12-final | Speedup (vs v0.11 / vs pre) |
|---|---|---|---|---|
| `window_funnel`, 3 steps | 0.586 [0.540-0.601] | 0.573 [0.552-0.579] | 0.556 [0.530-0.587] | 1.05x / 1.03x |
| `window_funnel_events` | 0.573 [0.545-0.591] | 0.562 [0.546-0.570] | 0.530 [0.525-0.561] | 1.08x / 1.06x |
| `sequence_count('(?1).*(?2).*(?3)')` | 0.600 [0.589-0.630] | 0.606 [0.596-0.620] | 0.592 [0.568-0.603] | 1.01x / 1.02x |
| `sequence_match_events('(?1).*(?2)')` | 0.586 [0.576-0.589] | 0.595 [0.586-0.606] | 0.562 [0.544-0.576] | 1.04x / 1.06x |
| `sequence_next_node` | 1.434 [1.319-1.756] | 1.605 [1.420-1.749] | 0.875 [0.860-0.951] | 1.64x / 1.83x |
| `retention`, 3 conditions | 0.167 [0.164-0.170] | 0.196 [0.191-0.201] | 0.208 [0.206-0.221] | 0.80x / 0.94x* |
| `sessionize` over `PARTITION BY u ORDER BY ts` | 0.833 [0.812-0.845] | 0.915 [0.895-2.797] | 0.839 [0.835-0.859] | 0.99x / 1.09x |
| `window_funnel` over one 10M-row group | 0.239 [0.235-0.454] | 0.248 [0.244-1.889] | 0.261 [0.258-0.273] | 0.92x / 0.95x* |

**1 thread (`threads=1`, medians of 7 alternating reps):**

| Query | v0.11.0 | v0.12-pre (3baa221) | v0.12-final | Speedup (vs v0.11 / vs pre) |
|---|---|---|---|---|
| `window_funnel`, 3 steps | 0.830 | 0.818 | 0.788 | 1.05x / 1.04x |
| `window_funnel_events` | 0.894 | 0.823 | 0.784 | 1.14x / 1.05x |
| `sequence_count('(?1).*(?2).*(?3)')` | 0.929 | 0.960 | 0.917 | 1.01x / 1.05x |
| `sequence_match_events('(?1).*(?2)')` | 0.917 | 0.969 | 0.910 | 1.01x / 1.06x |
| `sequence_next_node` | 2.346 | 2.946 | 1.489 | 1.58x / 1.98x |
| `retention`, 3 conditions | 0.294 | 0.297 | 0.314 | 0.94x / 0.95x* |
| `sessionize` over `PARTITION BY u ORDER BY ts` | 2.409 | 2.627 | 2.418 | 1.00x / 1.09x |
| `window_funnel` over one 10M-row group | 0.365 | 0.358 | 0.368 | 0.99x / 0.97x* |

\*Each measurement launches a fresh `duckdb` process and runs `LOAD`:
registering 1,810 overloads on DuckDB 2.0.1 (vs 1,048 in `v0.12-pre` and 540
in `v0.11.0`) adds `+12–41 ms` of one-time `LOAD` registration time (warm
CLI+LOAD: `100.4 ms` vs `81.8 ms` / `68.3 ms`), which accounts for the delta on
`retention` and the single 10M-row `window_funnel` group.

## Algorithmic Complexity

| Function | Update | Combine | Finalize | Space |
|---|---|---|---|---|
| `sessionize` | O(1) | O(1) | O(1) | O(1) |
| `retention` | O(k) | O(1) | O(k) | O(1) |
| `window_funnel` | O(1) | O(m) | O(n*k) | O(n) |
| `sequence_match` | O(1) | O(m) | O(n*s) | O(n) |
| `sequence_count` | O(1) | O(m) | O(n*s) | O(n) |
| `sequence_match_events` | O(1) | O(m) | O(n*s) | O(n) |
| `sequence_next_node` | O(1) | O(m) | O(n) | O(n) |

Where n = events, m = events in other state, k = conditions (up to 32),
s = pattern steps. Finalize of `window_funnel` and `sequence_*` starts by
sorting collected events: O(n log n), or O(n) when they already arrive in
order, which DuckDB often provides. `sequence_next_node` uses O(n) anchor
and top-K selection (zero-swap stack scan for `k <= 4`; partition +
`select_nth_unstable_by` + O(k log k) sort for `5 <= k <= 32`) instead of
sorting all `n` events.

## Optimization History

`PERF.md` records the optimization sessions (numbered from Session 1 to
Session 26) that produced the current performance profile. Each
optimization below was measured independently with before/after Criterion data
and non-overlapping confidence intervals (except where noted as negative results).

### Event Bitmask Optimization

Replaced `Vec<bool>` per event with a `u32` bitmask, eliminating per-event heap
allocation and enabling `Copy` semantics. The `Event` struct shrank from 32+
bytes with heap allocation to 16 bytes with zero heap allocation.

| Function | Scale | Before | After | Speedup |
|---|---|---|---|---|
| `window_funnel` | 1,000 events | 18.6 us | 1.65 us | 11.3x |
| `window_funnel` | 100,000 events | 2.35 ms | 188 us | 12.5x |
| `sequence_match` | 10,000 events | 260 us | 28.0 us | 9.3x |

### In-Place Combine

Replaced O(N^2) merge-allocate combine with O(N) in-place extend. Switched from
stable sort (TimSort) to unstable sort (pdqsort). Eliminated redundant pattern
cloning.

| Function | Scale | Before | After | Speedup |
|---|---|---|---|---|
| `window_funnel_combine` | 100 states | 10.9 us | 466 ns | 23x |
| `window_funnel_combine` | 1,000 states | 781 us | 3.03 us | 258x |
| `window_funnel_combine` | 10,000 states | 75.3 ms | 30.9 us | 2,436x |

### NFA Lazy Matching

Fixed `.*` exploration order in the NFA executor. The NFA was using greedy
matching (consume event first), causing O(n^2) backtracking. Switching to lazy
matching (advance pattern first) reduced complexity to O(n * pattern_len).

| Function | Scale | Before | After | Speedup |
|---|---|---|---|---|
| `sequence_match` | 100 events | 750 ns | 427 ns | 1.76x |
| `sequence_match` | 1,000,000 events | 4.43 s | 2.23 ms | 1,961x |

### Billion-Row Benchmarks

Expanded benchmarks to 100M for event-collecting functions and 1B for O(1)-state
functions (PERF.md Session 4; the `retention_combine` benchmark has since been
capped at 100M, so only `sessionize_update` still runs at 1B). Validated that all functions scale as documented with no hidden
bottlenecks at extreme scale.

| Function | Scale | Wall Clock | Throughput |
|---|---|---|---|
| `sessionize_update` | 1 billion | 1.21 s | 824 Melem/s |
| `retention_combine` | 1 billion | 3.06 s | 327 Melem/s |
| `window_funnel` | 100 million | 898 ms | 111 Melem/s |
| `sequence_match` | 100 million | 1.08 s | 92.7 Melem/s |
| `sequence_count` | 100 million | 1.57 s | 63.5 Melem/s |

### ClickHouse Feature Parity

Architectural refactoring session. Implemented combinable `FunnelMode` bitflags,
three new `window_funnel` modes (`strict_increase`, `strict_once`,
`allow_reentry`), multi-step advancement per event, and the
`sequence_match_events` function. No performance optimization targets.

### Presorted Detection + 32-Condition Support

Added an O(n) `is_sorted` check before sorting. When events already arrive in
timestamp order, the O(n log n) sort is skipped entirely. The O(n) overhead for unsorted input is negligible.

Also expanded condition support from `u8` (8 conditions) to `u32` (32
conditions). This was a zero-cost change: the `Event` struct remains 16 bytes
due to alignment padding from the `i64` field.

### Negative Results

Session 7 measured two optimization hypotheses that produced negative results
and ruled out a third without implementing it. These are documented to prevent
redundant investigation:

- **LSD Radix Sort**: 8-bit radix, 8 passes. Measured 4.3x slower at 100M
  elements. The scatter pattern has poor cache locality for 16-byte structs.
  pdqsort's in-place partitioning is superior for embedded-key structs.

- **Branchless Sessionize**: Replaced conditional branches with `i64::from(bool)`
  and `max`/`min`. Measured 5-10% slower. The branch predictor handles the
  90/10 gap-exceeds-threshold pattern with near-perfect accuracy. CMOV adds
  fixed overhead that exceeds the near-zero cost of correctly predicted branches.

- **Retention Update Micro-optimization**: Analysis showed the benchmark
  bottleneck is `Vec<bool>` allocation in the test harness, not the bitmask
  update loop. No optimization possible without changing the benchmark structure.

### sequence_next_node Implementation

Implemented `sequence_next_node` with full direction (forward/backward) and
base (head/tail/first_match/last_match) support. Uses a dedicated
`NextNodeEvent` struct with per-event string storage (separate from the
`Copy` `Event` struct). Simple sequential matching algorithm.

Added a dedicated benchmark (`benches/sequence_next_node_bench.rs`) measuring
update + finalize throughput and combine operations at multiple scales. No
performance optimization targets — this session focused on feature
completeness, achieving complete ClickHouse behavioral analytics parity.

### Arc\<str\> Optimization

Replaced `Option<String>` with `Option<Arc<str>>` in `NextNodeEvent`, reducing
struct size from 40 to 32 bytes and enabling O(1) clone via reference counting.

| Function | Scale | Improvement |
|---|---|---|
| `sequence_next_node` update+finalize | all scales | 1.8x-5.8x |
| `sequence_next_node` combine | all scales | 2.8x-6.4x |

A string pool attempt (`PooledEvent` with `Copy` semantics, 24 bytes) was
measured 10-55% slower at most scales due to dual-vector overhead. The key
insight: below one cache line (64 bytes), clone cost matters more than absolute
struct size. `Arc::clone` (~1ns atomic increment) consistently beats
`String::clone` (copies len bytes).

Also added a realistic cardinality benchmark using a pool of 100 distinct
`Arc<str>` values, showing 35% improvement over unique strings at 1M events.

> Superseded in 0.10.1 (Session 21: single byte buffer per state) and again in
> 0.12.0 (Session 24 below: 24-byte `StoredEvent` storing `<= 10 B` strings
> inline + external byte buffer for `> 10 B` + `SmallVec<[StoredEvent; 2]>`).

### E2E Validation + Custom C Entry Point

Discovered and fixed 3 critical bugs that all 375 passing unit tests at the time (now 603) missed:

1. **SEGFAULT on extension load**: `extract_raw_connection` used incorrect
   pointer arithmetic. Replaced with a custom C entry point
   (`behavioral_init_c_api`) that obtains `duckdb_connection` via
   `duckdb_connect` directly from `duckdb_extension_access`.

2. **Silent function registration failure**: `duckdb_aggregate_function_set_name`
   must be called on each function in a set. Without this, 6 of 7 functions
   silently failed to register.

3. **Incorrect combine propagation**: `combine_in_place` did not propagate
   `window_size_us` or `mode`. DuckDB's segment tree creates fresh
   zero-initialized target states, so these fields remained zero at finalize
   time.

No performance optimization targets. 11 E2E tests added against real DuckDB
v1.4.4 CLI.

### NFA Fast Paths

Two Criterion-validated optimizations for the NFA pattern executor:

1. **NFA reusable stack**: Pre-allocate the NFA state Vec once and reuse
   across all starting positions via `clear()`. Eliminates O(N) alloc/free
   pairs in `sequence_count`.

2. **Fast-path linear scan**: Pattern classification dispatches common shapes
   to specialized O(n) scans:
   - Adjacent conditions (`(?1)(?2)`): sliding window scan
   - Wildcard-separated (`(?1).*(?2)`): single-pass step counter
   - Complex patterns: fall back to NFA

| Function | Scale | Improvement |
|---|---|---|
| `sequence_count` | 100-1M events | 33-47% (NFA reusable stack) |
| `sequence_count` | 100-1M events | 39-40% additional (fast-path linear scan) |
| `sequence_count` | 1K-1M events | 56-60% combined improvement |

A first-condition pre-check was tested and produced negative results (0-8%
regression). The NFA already handles non-matching starts efficiently (~5ns per
check), so the extra branch in the hot loop costs more than it saves. Reverted.

### Session 21 (v0.11.0): safe FFI views, edition 2024, byte-buffer store

Base (v0.10.1, commit 63e5a64) and the branch were built and run alternately on
the same machine; the full tables are in `PERF.md`.

- Eight Criterion state benchmarks at 10 million elements, three alternating
  passes: no difference beyond the spread of the passes (ratios 0.96 to 1.06).
  The 1.06 is `retention_combine`: ranges did not overlap in those passes, but
  five more alternating passes gave +2.5% with overlapping ranges, and its
  production code is unchanged.
- Eight SQL queries at 10 million rows: no difference beyond the spread of 9
  runs, except `sequence_next_node`: 6.85 s to 3.33 s (0.49) on the reproducible
  data, 0.58 on a second data set in both wall and CPU time.
- `sequence_next_node` stores values in one byte buffer per state, with a
  24-byte record per event, instead of an `Arc<str>` per event. The per-row
  ingest cost in Criterion (allocating an `Arc` from a borrowed string and
  `update`, against `try_push`) fell to 0.48 at 10 million unique values and
  0.42 with 100 distinct values.

### Session 24 (v0.12.0): inline `StoredEvent` values, `SmallVec/union`, cache-line `SessionizeBoundaryState`, and `strict_once` burst collapse

Measured in `PERF.md` Session 24 on Intel Core Ultra 7 155H, Linux x86_64,
Rust 1.100.1, DuckDB v2.0.1 LTS (7 alternating reps per build):

- **`sequence_next_node` Variant 5A-2**: Each 24-byte `Copy` `StoredEvent`
  now stores strings `<= 10 B` directly inline (spilling only `> 10 B` values
  to the per-state byte buffer), and the first 2 events live inline in
  `SmallVec<[StoredEvent; 2]>` (`SequenceNextNodeState` = 96 B, `FfiState` =
  104 B). On `scripts/bench-sql.sh` (10M rows, 100k groups), wall time dropped
  from `1.434 s` (`v0.11.0`) / `1.605 s` (`v0.12-pre`) to `0.875 s` (`1.64x` /
  `1.83x` at `threads=4`; `1.58x` / `1.98x` at `threads=1`). On targeted
  workloads: 1M tiny 2-row groups dropped `0.978 s → 0.286 s` (`3.42x`), 40
  long 36 B URLs improved `1.575 s → 1.492 s` (`1.06x`), unique 16 B strings
  improved `1.854 s → 1.754 s` (`1.06x`), and `LIMIT 10` RSS leak on 1–2 event
  `<= 10 B` groups dropped `+45.50 MB → +0.00 MB/query`.
- **Compact inline `FfiState<T>` + `smallvec/union`**: Packing
  `SessionizeBoundaryState` to 48 B (`FfiState` = 56 B, single cache line,
  `Copy`) and enabling `smallvec/union` shrinks `WindowFunnelState` to 64 B
  (72 B `FfiState`) and `SequenceState` to 72 B (80 B `FfiState`). Small 1–2
  matching-event `window_funnel` groups drop their `LIMIT 10` RSS leak from
  `+22.77 MB` to `+0.01 MB/query`.
- **`strict_once` non-candidate span collapse & `i32` `DeltaBuf`**: Collapsing
  non-candidate spans in `window_funnel` `strict_once` cut a 5M-row
  same-timestamp burst from `0.856 s` to `0.444 s` (`1.93x`); selecting
  `Vec<i32>` for `DeltaBuf` below `i32::MAX` events halves `sequence_*`
  difference-array peak scratch memory (`80 MB → 40 MB` at 10M events).

### Session 25 (v0.12.0): thread-local pattern cache, `PreparedPattern`, O(N) `sequence_next_node` selection, and first-spill tuning

Follow-up profiling on DuckDB v2.0.1 LTS (`PERF.md` Session 25, 100% safe Rust):

- **Thread-local pattern cache & `PreparedPattern`**: Replaced per-chunk `Arc`
  re-parsing and `replace_pattern` atomic RMW churn in `src/ffi/sequence.rs`
  with an 8-slot per-thread MRU cache (`<= 1,024 B` patterns) and pre-normalized
  `PreparedPattern` (same 80 B `FfiState`), plus stack-inline `SmallVec`
  scratch buffers inside `Matcher` and reusable finalize `Vec<i64>` buffers in
  `window_funnel_events` and `sequence_match_events`. On the 10M-row / 100k-group
  in-memory workload (`t=4`), `sequence_count` improved `1.29x` (`0.471 → 0.365 s`),
  `sequence_match_events` `1.25x` (`0.451 → 0.361 s`), `sequence_match` `1.21x`
  (`0.433 → 0.359 s`), `sequence_count` with `(?t<=600)` `1.18x` (`0.458 → 0.387 s`),
  and `window_funnel_events` `1.14x` (`0.406 → 0.357 s`).
- **O(N) `sequence_next_node` anchor + top-K selection & first-spill tuning**:
  Replaced `finalize_str`'s full `O(N log N)` sort with an `O(N)` anchor scan +
  top-K selection across all 6 valid `(Direction, Base)` pairs (read-only
  zero-swap stack scan for `k <= 4`; partition + `select_nth_unstable_by` for
  `k > 4`) and jumped first heap spills straight to 8 slots (`window_funnel` /
  `sequence_*`) or 16 slots (`sequence_next_node`), bringing `sequence_next_node`
  down further to `0.787 s` in `scripts/bench-sql.sh` (`t=4`, median of 7 runs;
  `1.13x–1.24x` over Session 24 on in-memory `head` / `first_match`, `1.18x–1.20x`
  at `t=8`). Widening `SmallVec<[Event; 2]>` to `[Event; 4]` was rejected as a
  documented negative result (`+72.9 MB` MaxRSS and `-8% to -13%` on tiny groups
  and single-thread `strict_order`).

### Session 26 (v0.12.0): lock-free pattern interning, zero-byte O(1) short-circuits, and read-only non-matching rows

Driven by profiling ClickBench's real web-analytics `hits` dataset (10M rows,
1.53M users) on DuckDB v2.0.1 LTS (`PERF.md` Session 26, 100% safe Rust, zero
struct-size growth):

- **Lock-free-on-read pattern interning (`pattern_slot: u16`)**: Short SQL
  patterns (`<= 128 B`, up to 256 per process) intern into a static
  `[OnceLock<InternedPattern>; 256]` table and store only a `u16` slot ID in
  `SequenceState`'s existing trailing padding (`FfiState` stays 80 B),
  eliminating 12M–24M cross-core `Arc::clone`/`Arc::drop` atomic RMWs across
  parallel partial states. On ClickBench `hits` (1.53M users, strictly
  interleaved 5 rounds), `sequence_match` (`(?t<=300)`) improved `1.59x`
  (`0.214 → 0.135 s` at `t=4`; `1.27x` at `t=8`), `sequence_count` `1.30x`
  (`0.202 → 0.155 s` at `t=4`; `1.25x` at `t=8`), and `sequence_match_events`
  `1.54x` (`0.215 → 0.140 s` at `t=4`; `1.21x` at `t=8`).
- **Zero-byte `seen_conditions: u32` & `has_anchor: bool` O(1) short-circuits
  and read-only non-matching rows**: Packed `seen_conditions: u32` into
  `WindowFunnelState` (64 B) and `SequenceState` (72 B) and `has_anchor: bool`
  into `SequenceNextNodeState` (96 B) to reject impossible/1-step groups in
  O(1) without sorting, guarded unchanged config writes across
  `window_funnel`, `sequence_*`, and `retention` so non-matching rows never
  dirty hash-table cache lines, and hoisted per-run `seen_run` accumulation out
  of inner loops. Fresh-process `scripts/bench-sql.sh` (`t=4`, 7 reps) dropped
  further to `0.498 s` (`window_funnel`), `0.506 s` (`sequence_count`),
  `0.485 s` (`sequence_match_events`), and `0.771 s` (`sequence_next_node`).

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
| `sequence_match_time_constraint` | `sequence_match` | 100,000 and 1 million |
| `sequence_match_events` | `sequence_match_events` | 100 to 100 million |
| `sequence_match_events_combine` | `sequence_match_events` | 100 to 1 million |
| `sort_events` | (isolated; reverse-ordered timestamps with jitter) | 100 to 100 million |
| `sort_events_presorted` | (isolated) | 100 to 100 million |
| `sequence_next_node` | `sequence_next_node` | 100 to 10 million |
| `sequence_next_node_combine` | `sequence_next_node` | 100 to 1 million |
| `sequence_next_node_realistic` | `sequence_next_node` | 100 to 10 million |

## Reproduction

```bash
# Run all benchmarks
cargo bench

# Run a specific group
cargo bench -- sessionize
cargo bench -- window_funnel
cargo bench -- sequence_match_events

# Results stored in target/criterion/ for comparison
```

Criterion automatically compares against previous runs and reports confidence
intervals. Run benchmarks three or more times before drawing conclusions from
the data. For SQL timings:

```bash
scripts/bench-sql.sh "$(command -v duckdb)" build/release/behavioral.duckdb_extension
```

## Methodology

- **Framework**: Criterion.rs 0.8, 100 samples per benchmark, 95% CI
- **Large-scale benchmarks**: reduced sample counts and longer measurement
  times for 100M and 1B element counts
- **Validation**: Every claim requires three consecutive runs with non-overlapping
  confidence intervals
- **Negative results**: Documented with the same rigor as positive results,
  including measured data and root cause analysis

Full optimization history with raw Criterion data, confidence intervals, and
detailed analysis is maintained in
[`PERF.md`](https://github.com/tomtom215/duckdb-behavioral/blob/main/PERF.md)
in the repository.
