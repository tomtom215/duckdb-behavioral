# ClickHouse Compatibility

`duckdb-behavioral` implements all six ClickHouse
[behavioral parametric aggregate functions](https://clickhouse.com/docs/en/sql-reference/aggregate-functions/parametric-functions),
plus `sessionize`, `window_funnel_events`, and `behavioral_version()`.
This page documents the compatibility matrix, differential test verification,
extensions beyond ClickHouse, and every known semantic difference.

## Compatibility Matrix

### Behavioral Functions

All six ClickHouse behavioral functions are implemented. "Verified" means
differential testing against `clickhouse local` `26.10.2.103` (with additional
10M-row ClickBench and synthetic parity checks on `26.12.1`) found zero
unexplained differences outside the documented ones under
[Known Semantic Differences](#known-semantic-differences).

| ClickHouse Function | `duckdb-behavioral` | Status |
|---|---|---|
| `retention(cond1, cond2, ...)` | `retention(cond1, cond2, ...)` | Verified |
| `windowFunnel(window)(timestamp, cond1, ...)` | `window_funnel(window, timestamp, cond1, ...)` | Verified |
| `windowFunnel(window, 'strict_deduplication')(...)` | `window_funnel(window, 'strict_deduplication', ...)` (also `'strict'`) | Verified |
| `windowFunnel(window, 'strict_order')(...)` | `window_funnel(window, 'strict_order', ...)` | Verified |
| `windowFunnel(window, 'strict_increase')(...)` | `window_funnel(window, 'strict_increase', ...)` | Verified; ClickHouse defect fixed (difference 1) |
| `windowFunnel(window, 'strict_once')(...)` | `window_funnel(window, 'strict_once', ...)` | Verified; deterministic ties (difference 2) |
| `windowFunnel(window, 'strict_order', 'allow_reentry')(...)` | `window_funnel(window, 'strict_order, allow_reentry', ...)` | Verified |
| `sequenceMatch(pattern)(timestamp, cond1, ...)` | `sequence_match(pattern, timestamp, cond1, ...)` | Verified; deterministic ties (diff 3), anchoring (diff 4), bounds-safe (diff 6) |
| `sequenceCount(pattern)(timestamp, cond1, ...)` | `sequence_count(pattern, timestamp, cond1, ...)` | Verified; deterministic ties (diff 3), anchoring (diff 4), bounds-safe (diff 6), no 1M-iter abort |
| `sequenceMatchEvents(pattern)(timestamp, cond1, ...)` | `sequence_match_events(pattern, timestamp, cond1, ...)` | Verified; deterministic ties (diff 3), anchoring (diff 4), reports matching chain (diff 5) |
| `sequenceNextNode(dir, base)(ts, val, base_cond, ev1, ...)` | `sequence_next_node(dir, base, ts, val, base_cond, ev1, ...)` | Verified; deterministic ties (difference 2) |
| *(none)* | `window_funnel_events(window[, mode], timestamp, cond1, ...)` | Extension |
| *(none)* | `sessionize(timestamp, interval) OVER (... ORDER BY ts)` | Extension |
| *(none)* | `behavioral_version()` | Extension (diagnostic scalar) |

### Non-Behavioral Parametric Functions (Out of Scope)

ClickHouse's [parametric aggregate functions](https://clickhouse.com/docs/en/sql-reference/aggregate-functions/parametric-functions)
page lists 10 functions total. Six are behavioral analytics functions (all
implemented above). The remaining four share ClickHouse's parametric call
syntax but operate on statistical distributions, cardinality caps, or key/value
maps — not temporal user event streams — and are intentionally out of scope:

| ClickHouse Function | Signature | Return Type | What It Does | Why Not Behavioral |
|---|---|---|---|---|
| `histogram(number_of_bins)(values)` | `(UInt)(Column)` | `Array(Tuple(Float64, Float64, Float64))` | Adaptive streaming histogram over numeric values | **Statistical distribution** — no timestamps or event sequences (`WIDTH_BUCKET` / histogram) |
| `uniqUpTo(N)(x)` | `(UInt8)(Column)` | `UInt64` | Distinct count capped at `N` (max 100) | **Cardinality estimation** — no timestamps or sequences |
| `sumMapFiltered(keys_to_keep)(keys, values)` | `(Array)(Array, Array)` | `Tuple(Array, Array)` | Key-filtered summation over parallel arrays | **Map aggregation** — no timestamps or sequences |
| `sumMapFilteredWithOverflow(keys_to_keep)(keys, values)` | `(Array)(Array, Array)` | `Tuple(Array, Array)` | Same as `sumMapFiltered`, preserving input integer type | **Map aggregation** — same as above |

## Syntax Differences

ClickHouse uses a two-level call syntax for parametric aggregates;
`duckdb-behavioral` uses standard flat SQL parameters:

```sql
-- ClickHouse syntax
windowFunnel(3600)(timestamp, cond1, cond2, cond3)

-- duckdb-behavioral syntax
window_funnel(INTERVAL '1 hour', timestamp, cond1, cond2, cond3)
```

| Aspect | ClickHouse | `duckdb-behavioral` |
|---|---|---|
| Window parameter | Integer (seconds) | DuckDB `INTERVAL` (days/hours/minutes/seconds/sub-second; month intervals rejected) |
| Mode parameter | Additional string arguments in parameter list | Single optional comma-separated `VARCHAR` before timestamp |
| Function names | `camelCase` | `snake_case` |
| Session function | Not a built-in behavioral function | `sessionize(ts, gap) OVER (... ORDER BY ts ASC)` |
| Condition limit | 32 (`sequenceNextNode`: 64) | 32 |
| Timestamp precision | Column units (`windowFunnel` rejects `DateTime64` in ClickHouse 26.12) | 7 native types (`DATE`, `TIMESTAMP_S`, `TIMESTAMP_MS`, `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, and DuckDB 2.0+ `TIMESTAMPTZ_NS`); `(?t)` thresholds in whole seconds |

## How Parity Was Verified

Each function was run in both engines on identical randomly generated event
groups (whole-second timestamps, frequent ties, events matching zero, one, or
several conditions) and compared group by group. Primary differential testing
ran on `clickhouse local` `26.10.2.103` (`window_funnel` also matched
identically on `26.9.8.3`). Additional real-data ClickBench `hits` (10M rows)
and synthetic 10M-row parity & benchmark checks also ran on `clickhouse local`
`26.12.1` — confirming exact result parity on all matching queries while
surfacing two operational limits in ClickHouse `26.12.1`: `windowFunnel`
rejecting `DateTime64(6)` (`Code 43`) and `sequenceCount` aborting with
`Code 160 (TOO_SLOW)` past its hardcoded 1,000,000-iteration cap on a single
10M-row group.

| Function | Cases | Outcome |
|---|---|---|
| `retention` | 200,000 groups, 2 to 32 conditions | Identical |
| `window_funnel` | 96,000 groups × 24 mode combinations × 3 windows = 6,912,000 results | 70,314 differ, all within 9 of 24 combinations; the other 15 are identical in every variant. Six use `strict_increase` without `strict_once` (difference 1). Three pair `strict_deduplication` + `strict_once` and differ only when tied rows arrive in a different order than the extension's sort (difference 2): 353 with shuffled ties, 0 in extension order |
| `sequence_next_node` (6 valid pairs, 1–5 conditions) | 100,000 groups = 600,000 results per variant | Identical with distinct timestamps and with ties in extension order; 10,862 differ with shuffled ties (difference 2) |
| `sequence_match`, `sequence_count`, `sequence_match_events` | 57.6M results (2 seeds; see below) | Every result of both engines matches its formal Python model |

### The Sequence Functions (`scripts/clickhouse-sequence-diff.py`)

`scripts/clickhouse-sequence-diff.py` generates 150 random patterns per
condition count (2–5) and 1,000 random groups (up to 14 events each), executes
all three functions in both engines, and checks each engine against a compact
model of its semantics (seed 1 below; seed 2 hold-out confirms 0 surprises across
another 28.8M cells):

- **Pattern classes:** **A1** = time constraints only after `(?N)` or `.`, not
  ending in `.*` or a trailing vacuous constraint; **A2** = ending in one of
  those; **B** = a time constraint directly following `.*`.
- **Timestamps:** `unique` = distinct within group; `ties_extorder` = ties
  delivered in extension sort order; `ties_shuffled` = ties in random order.

| Case | Cells | `sequence_match_events` differs | Any of the three differs |
|---|---|---|---|
| A1, unique | 600,000 | 5,174 | 5,174 |
| A1, ties in extension order | 600,000 | 4,385 | 4,385 |
| A1, shuffled ties | 600,000 | 39,812 | 48,669 |
| A2, unique | 600,000 | 21,372 | 21,372 |
| A2, ties in extension order | 600,000 | 19,823 | 19,823 |
| A2, shuffled ties | 600,000 | 49,680 | 59,673 |
| B, unique | 600,000 | 56,804 | 129,636 |
| B, ties in extension order | 600,000 | 47,995 | 113,920 |

Across all eight cases (28.8M cells on seed 1 + 28.8M hold-out cells on seed 2
= 57.6M total), both engines agree 100% with their respective models, which
differ strictly by rules 3, 4, and 5 below.

## Semantic Compatibility

### `retention`

Compatible. `result[1]` reflects the 1-based anchor condition; `result[i]`
requires both the anchor and condition `i` to have been true somewhere in the
group.

### `window_funnel`

Ports ClickHouse's `windowFunnel` scan (`AggregateFunctionWindowFunnel.cpp`):
each event contributes one entry per true condition, entries are visited in
`(timestamp, condition)` order, and per funnel level the chain with the latest
start is kept. All five ClickHouse modes plus one extension mode are supported:

- **`strict_deduplication`** (also `'strict'`, which ClickHouse 26.9 / 26.10 rejects):
  a condition firing again for an already-reached step stops the scan.
- **`strict_order`**: once a chain is entered, a non-matching event or an
  out-of-order step stops the scan.
- **`strict_increase`**: strictly increasing timestamps between steps.
- **`strict_once`**: each event fills at most one step (exact Kuhn matching on ties).
- **`allow_reentry`**: requires `strict_order` (error otherwise, matching
  ClickHouse); a too-early step is skipped rather than stopping the scan.
- **`timestamp_dedup`** *(extension)*: alias of `strict_increase`.

### `sequence_match`, `sequence_count`, `sequence_match_events`

Pattern syntax matches ClickHouse: `(?N)` conditions (`1..=32`, up to the
number of conditions passed), `.`, `.*`, and `(?t op N)` for `>=`, `<=`, `>`,
`<`, `==`, plus extension `!=`. Patterns are capped at 1,024 steps and 64 KiB
raw input. Time constraints gate the next step without consuming events;
non-matching rows are dropped before matching; `sequence_count` counts
non-overlapping matches (advancing 1 event on zero-event matches such as `.*`,
matching ClickHouse).

### `sequence_next_node`

Matches ClickHouse's `sequenceNextNode`: a single anchor per base
(`head`/`tail` = literal first/last sorted event, which must satisfy
`base_condition`; `first_match`/`last_match` = first/last event satisfying both
`base_condition` and `event1`), consecutive chain matching with no fallback to
later anchors, and rejection of `('forward', 'tail')` and `('backward', 'head')`.

## Extensions Beyond ClickHouse

| Feature | Description |
|---|---|
| `sessionize` | Session IDs over an ascending ordered window (no ClickHouse equivalent) |
| `window_funnel_events` | Step timestamps of the winning funnel chain, returning matching typed lists (`TIMESTAMP[]`, `TIMESTAMPTZ[]`, `TIMESTAMP_NS[]`, `TIMESTAMPTZ_NS[]`; `TIMESTAMP[]` for `DATE`/`TIMESTAMP_S`/`TIMESTAMP_MS`) |
| `behavioral_version()` | Diagnostic scalar reporting the loaded extension version |
| Native sub-second & nanosecond funnels | All 7 timestamp types (`DATE` through `TIMESTAMPTZ_NS`) work across every function, including `window_funnel` (ClickHouse 26.12 rejects `DateTime64` in `windowFunnel`) |
| No iteration cap on `sequence_*` | O(s · n) matcher never aborts with `Code 160 (TOO_SLOW)` on multi-million-row single groups |
| `'timestamp_dedup'` & `'strict'` modes | Aliases for `strict_increase` and `strict_deduplication` |
| `(?t!=N)` time constraint | Not-equal operator in sequence patterns |
| Zero experimental flags | All functions work immediately on `LOAD behavioral;` without `SET enable_funnel_functions = 1` |

## Known Semantic Differences

Deliberate differences (1–6), each because ClickHouse has a bug, reads out of
bounds, or depends on input row order:

1. **`windowFunnel` with `strict_increase` (without `strict_once`) loses valid
   chains in ClickHouse.** ClickHouse stores one chain per level, so a later
   entry overwrites an earlier chain that it cannot extend strictly
   (`c1@0, c1@1, c2@1` gives `1` in ClickHouse vs `2` here). Combined with
   `strict_deduplication`, keeping the valid earlier chain can also cause a
   later repeat to trigger deduplication.

2. **Ties that ClickHouse leaves in arrival order.** ClickHouse keeps
   same-timestamp rows in arrival order for `windowFunnel` (`strict_once` +
   `strict_deduplication`) and `sequenceNextNode` (`(timestamp, value)` ties),
   so its answer depends on scan/thread order. `duckdb-behavioral` uses
   deterministic total keys (`(timestamp, conditions)` and
   `(timestamp, value, base_condition, conditions)`), verified against an
   exhaustive oracle in `src/oracle_tests.rs`.

3. **Same-timestamp arrival order in `sequence_*`.** ClickHouse keeps
   same-timestamp rows in arrival order; `duckdb-behavioral` orders ties by
   condition bitmask for full parallel determinism.

4. **Time-constraint anchor after `.*`.** `duckdb-behavioral` measures
   `(?t op N)` from the event consumed by the last `(?N)` or `.` step. After
   `.*`, ClickHouse measures from where `.*` stopped consuming (which makes
   `(?1).*(?t>0)(?2)` impossible to match and `(?1).*(?t<=2)(?2)` vacuously
   true over `c1@0, c2@5`). A leading constraint before any `(?N)` or `.` is
   rejected as an error here.

5. **`sequenceMatchEvents` reporting an abandoned attempt.** ClickHouse only
   replaces its recorded chain when a *strictly longer* chain appears, so an
   earlier attempt that matched every `(?N)` step and then failed a trailing
   time constraint shadows a later completing chain (`(?1)(?t==2)` over
   `c1@0, c1@3, c2@5` returns `[0]` in ClickHouse vs `[3]` here).

6. **ClickHouse out-of-bounds read on trailing `.*` / `(?t...)`.** On
   ClickHouse `26.9.8.3`, patterns ending in `.*` or a skipping time constraint
   gave non-deterministic answers across identical runs (308 and 144 mismatches
   out of 1.8M cells); `26.10.2.103` was stable in our test setup.
   `duckdb-behavioral` is 100% bounds-checked safe Rust.

Additional SQL/type differences (7–11):

7. **NULL inputs.** ClickHouse skips any row containing a `NULL` argument.
   `duckdb-behavioral` treats `NULL` boolean conditions as `false`, skips rows
   with `NULL` timestamps (while still validating configuration arguments on
   those rows), emits `NULL` without breaking the chain in `sessionize`, and
   stores/returns `NULL` values in `sequence_next_node`.

8. **Units & `±infinity`.** Windows are DuckDB `INTERVAL`s (month-based
   rejected); timestamps run natively at microsecond or nanosecond precision
   with `(?t op N)` elapsed times floored to whole seconds (`(?t==N)` means
   `[N, N+1)`). Gaps touching DuckDB `±infinity` sentinels use overflow-safe
   `u64` arithmetic.

9. **Accepted & rejected pattern/mode inputs.** `duckdb-behavioral` accepts
   whitespace inside patterns, `'strict'`, and consecutive time constraints
   after an event (all rejected by ClickHouse), and rejects empty patterns,
   thresholds above `i64::MAX`, patterns exceeding 1,024 steps or 64 KiB, and
   `(?N)` referencing `N > 32` or beyond the passed condition count.

10. **Empty / 0-row / all-NULL-timestamp groups.** Over zero rows: `retention`
    returns `[]`, `window_funnel` returns `0`, `window_funnel_events` and
    `sequence_match_events` return `[]`, and `sequence_match`, `sequence_count`,
    `sequence_next_node`, and `sessionize` return `NULL` (ClickHouse returns
    zeros for `retention` / `sequenceMatch` / `sequenceCount`). Over rows where
    every condition is `false`, `sequence_match('.*', ...)` is `true` and
    `sequence_count('.*', ...)` is `0`, matching ClickHouse.

11. **`sequenceNextNode` condition limit.** ClickHouse allows up to 64 event
    conditions; `duckdb-behavioral` allows up to 32 (plus base condition).
