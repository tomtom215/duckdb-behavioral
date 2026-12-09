# FAQ

Frequently asked questions about `duckdb-behavioral`. For exact signatures and
modes see the [Quick Reference](./quick-reference.md) and
[Function Reference](./functions/sessionize.md); for ready-to-run SQL templates
see the [SQL Cookbook](./cookbook.md).

## Loading the Extension

### How do I install the extension?

`duckdb-behavioral` is published in the
[DuckDB Community Extensions](https://github.com/duckdb/community-extensions)
repository (DuckDB 1.4.4+ on Linux, macOS, and Windows x86_64). Install and load
with:

```sql
INSTALL behavioral FROM community;
LOAD behavioral;
```

No build tools, compilation, or `-unsigned` flag required. Prebuilt,
provenance-attested archives are also available on
[GitHub Releases](https://github.com/tomtom215/duckdb-behavioral/releases).

### Can I build from source instead?

Yes. DuckDB only loads files ending in `.duckdb_extension` that carry its
metadata footer, so build the release `cdylib` and stamp the footer first:

```bash
git submodule update --init --recursive   # first time only
DUCKDB_DOWNLOAD_LIB=0 cargo build --release --lib --locked
python3 extension-ci-tools/scripts/append_extension_metadata.py \
  -l target/release/libbehavioral.so -n behavioral \
  -p linux_amd64 -dv v1.2.0 -ev v0.12.0 \
  -o /tmp/behavioral.duckdb_extension
```

Replace `libbehavioral.so` with `libbehavioral.dylib` on macOS or
`behavioral.dll` on Windows, and adjust `-p` (`linux_arm64`, `osx_amd64`,
`osx_arm64`, `windows_amd64`). Locally built extensions are unsigned, so start
DuckDB with `-unsigned`:

```bash
duckdb -unsigned -c "LOAD '/tmp/behavioral.duckdb_extension'; SELECT behavioral_version();"
```

`make configure release` runs the same build and stamping step through DuckDB's
`extension-ci-tools` and writes `build/release/behavioral.duckdb_extension`. See
[Installation & Quick Start](./getting-started.md) for details.

### The extension fails to load. What should I check?

1. **DuckDB version mismatch**: The community repository publishes a build per
   DuckDB release; a brand-new DuckDB release may not have a community binary
   published yet. A locally built or GitHub Release binary is stamped for the
   stable C API (`-dv v1.2.0`, ABI type `C_STRUCT`) and loads into any DuckDB
   release from `1.3.2` through `2.0.1 LTS`+. Stamping `C_STRUCT_UNSTABLE` pins
   the binary to one release and breaks loading on other versions.

2. **Missing `-unsigned` flag** (local / GitHub Release builds only): DuckDB
   rejects unsigned extensions by default. This setting must be enabled **when
   opening the database** (`duckdb -unsigned` or
   `duckdb.connect(config={"allow_unsigned_extensions": "true"})`) — calling
   `SET allow_unsigned_extensions = true` mid-session is rejected by DuckDB.
   Community installs are signed by DuckDB Labs and never need this flag.

3. **Wrong file path** (local builds only): Point `LOAD` at the stamped
   `.duckdb_extension` file (`build/release/behavioral.duckdb_extension`).
   DuckDB refuses raw `.so` / `.dylib` / `.dll` files (`DuckDB extensions are
   files ending with '.duckdb_extension'`).

4. **Platform or glibc mismatch** (local / GitHub Release builds): An extension
   must match the OS and CPU architecture of DuckDB (Linux release archives
   target glibc 2.34+). Community installs select the right platform
   automatically.

### How can I check which extension version is loaded?

Call [`behavioral_version()`](./functions/behavioral-version.md):

```sql
SELECT behavioral_version();  -- e.g. '0.12.0'
```

## Functions & Semantics

### What is the difference between `sequence_match`, `sequence_count`, and `sequence_match_events`?

All three share the same pattern syntax and O(s · n) matching engine, but return
different outputs:

| Function | Returns | Use Case |
|---|---|---|
| [`sequence_match`](./functions/sequence-match.md) | `BOOLEAN` | Did the pattern occur at least once? |
| [`sequence_count`](./functions/sequence-count.md) | `BIGINT` | How many non-overlapping times did the pattern occur? |
| [`sequence_match_events`](./functions/sequence-match-events.md) | `TIMESTAMP[]`\* | At what timestamps did each matched `(?N)` step occur (or longest partial chain)? |

\* `sequence_match_events` (and `window_funnel_events`) return `TIMESTAMP[]`,
`TIMESTAMPTZ[]`, `TIMESTAMP_NS[]`, or `TIMESTAMPTZ_NS[]` matching the input
column (`DATE`, `TIMESTAMP_S`, and `TIMESTAMP_MS` return `TIMESTAMP[]`).

### How many boolean conditions can I use?

| Function | Conditions |
|---|---|
| `window_funnel`, `window_funnel_events` | 1 to 32 |
| `retention`, `sequence_match`, `sequence_count`, `sequence_match_events` | 2 to 32 |
| `sequence_next_node` | a base condition plus 1 to 32 event conditions |

Conditions are packed into a `u32` bitmask, so 32 is a hard limit. ClickHouse's
`windowFunnel` and `sequenceMatch` also stop at 32; its `sequenceNextNode`
allows up to 64 event conditions. Passing a 33rd condition triggers a large
DuckDB binder error listing registered overloads without explicitly mentioning
the 32-condition limit.

### Which timestamp types and time zones are supported?

All timestamp-bearing functions register native overloads for seven types with
no casting required:

- **`DATE`**, **`TIMESTAMP_S`**, **`TIMESTAMP_MS`** — converted losslessly to
  microseconds internally; `*_events` functions return `TIMESTAMP[]` (preserving
  the full ±290,000-year range without implicit-cast hijacking to
  `TIMESTAMP_NS`).
- **`TIMESTAMP`** — native microsecond precision (`TIMESTAMP[]` on `*_events`).
- **`TIMESTAMPTZ`** — native UTC microsecond epoch (`TIMESTAMPTZ[]` on
  `*_events`), completely safe across daylight-saving transitions.
- **`TIMESTAMP_NS`** — native nanosecond precision (`TIMESTAMP_NS[]` on
  `*_events`).
- **`TIMESTAMPTZ_NS`** — native UTC nanosecond precision (`TIMESTAMPTZ_NS[]` on
  `*_events`), dynamically probed and registered on DuckDB 2.0+.

### How are NULL values handled?

- **NULL timestamps**: Ignored by event-collecting functions during update
  (configuration arguments such as patterns, modes, intervals, and directions on
  those rows are still validated for invalid or conflicting values). In
  `sessionize`, a `NULL` timestamp or `NULL` gap emits `NULL` for that row
  without resetting the running session chain.
- **Empty or all-NULL-timestamp groups**: `sequence_match`, `sequence_count`,
  and `sequence_next_node` return `NULL`; `window_funnel` returns `0`;
  `retention`, `window_funnel_events`, and `sequence_match_events` return `[]`.
- **NULL boolean conditions**: Treated as `false`.
- **NULL pattern**: `sequence_match` and `sequence_count` return `NULL`;
  `sequence_match_events` returns `[]`. Mixing `NULL` and non-`NULL` patterns
  within the same group raises a conflicting-configuration error. An empty
  string `''` is malformed and raises an error.
- **NULL configuration arguments**: A `NULL` `window_funnel` window skips that
  row (its mode string is still validated); a `NULL` mode means no mode
  (default); a `NULL` `sequence_next_node` direction defaults to `'forward'` and
  a `NULL` base defaults to `'first_match'` — so `(NULL, 'tail')` resolves to
  the invalid `('forward', 'tail')` pair and raises an error.
- **`sequence_next_node` value column**: `NULL` values are stored as events and
  can be returned as `NULL`. The function also returns `NULL` when no anchor
  matches, the consecutive chain fails, or no adjacent event exists.

### When should I use `window_funnel` vs. `sequence_match`?

- **`window_funnel`** (and **`window_funnel_events`**) answers: *"How far did
  the user progress through an ordered conversion funnel within a fixed total
  time window?"* It returns a step count (`0`..`N`) or the step timestamps, and
  supports combinable modes (`strict_deduplication`, `strict_order`,
  `strict_increase`, `strict_once`, `allow_reentry`, `timestamp_dedup`).
- **`sequence_match`** (plus **`sequence_count`** and
  **`sequence_match_events`**) answers: *"Did this regex-like event pattern
  occur, how many times, and when?"* It supports wildcards (`.`, `.*`) and
  per-step elapsed-second constraints (`(?t<=3600)`).

### Why do I get a conflicting-configuration or month-interval error?

- **Conflicting configuration**: Pattern strings, funnel windows, funnel modes,
  `sequence_next_node` directions/bases, and `sessionize` gaps must be uniform
  across every row in a group (otherwise the query would depend on scan order).
- **Month-based intervals**: Intervals containing months or years (such as
  `INTERVAL '1 month'`) are rejected because calendar months do not have a fixed
  duration in microseconds or nanoseconds. Use fixed-length units (`days`,
  `hours`, `minutes`, `seconds`, `milliseconds`, `microseconds`).

### Are results deterministic across multiple threads?

Yes. Every aggregate produces identical results regardless of `SET threads` or
input chunk ordering:
- Event-collecting functions break equal-timestamp ties using a deterministic
  total order (e.g. `(timestamp, conditions)` in funnels and sequences;
  `(timestamp, value, base_condition, conditions)` in `sequence_next_node`).
- `window_funnel` with `strict_once` resolves equal-timestamp tie groups with
  exact maximum bipartite matching (Kuhn's algorithm).
- `sessionize` enforces ascending timestamp order across both `update` and
  `combine`, raising an explicit error instead of returning thread-dependent
  results.

## Pattern Syntax

### Quick reference

| Pattern | Description |
|---|---|
| `(?N)` | Match an event where condition `N` (1-indexed, `1..=32`) is true |
| `.` | Match exactly one stored event (a row with at least one true condition) |
| `.*` | Match zero or more stored events |
| `(?t>=N)` | At least `N` seconds since previous matched condition |
| `(?t<=N)` | At most `N` seconds since previous matched condition |
| `(?t>N)` | More than `N` seconds since previous matched condition |
| `(?t<N)` | Less than `N` seconds since previous matched condition |
| `(?t==N)` | Exactly `N` seconds since previous matched condition |
| `(?t!=N)` | *Extension:* not exactly `N` seconds since previous matched condition |

### Why does `(?1)(?2)` match when other events occurred in between?

Following ClickHouse's `sequenceMatch` semantics, rows where **all** passed
boolean conditions are `false` (or `NULL`) are dropped before matching begins.
So in `sequence_match('(?1)(?2)', ts, type = 'view', type = 'buy')`, an
intervening `'click'` row satisfies neither condition and is invisible to the
matcher.

To require true row-level adjacency across *all* rows in the table, pass a
trailing `true` condition so every row is kept in the stream:

```sql
sequence_match('(?1)(?2)', ts, type = 'view', type = 'buy', true)
```

### Common patterns

```sql
-- User viewed then purchased (any events in between)
'(?1).*(?2)'

-- User viewed then purchased with no stored event in between (add trailing `true` to count all rows)
'(?1)(?2)'

-- User viewed, then purchased within 1 hour (3600 seconds)
'(?1).*(?t<=3600)(?2)'

-- Three-step funnel with per-step time constraints
'(?1).*(?t<=3600)(?2).*(?t<=7200)(?3)'
```

## Window Funnel Modes

### What modes are available and how do they combine?

Five ClickHouse-compatible modes plus one extension mode are available, each
adding an independent constraint:

| Mode | Effect |
|---|---|
| `strict_deduplication` | A condition firing again for a step already reached stops the scan (`'strict'` is an alias that ClickHouse rejects) |
| `strict_order` | Once a chain has been entered, an event matching no condition, or a step arriving before its predecessor has been reached, stops the scan |
| `strict_increase` | Each step must be strictly later than the step before it, so one event cannot fill two steps |
| `strict_once` | An event fills at most one step of a chain |
| `allow_reentry` | Requires `strict_order`: a step arriving before its predecessor is skipped instead of stopping the scan |
| `timestamp_dedup` | *Extension.* Same as `strict_increase` |

Modes are independently combinable via a comma-separated string:

```sql
window_funnel(INTERVAL '1 hour', 'strict_increase, strict_once',
  ts, cond1, cond2, cond3)
```

## Differences from ClickHouse

See [ClickHouse Compatibility](./internals/clickhouse-compatibility.md) for the
complete parity matrix and five documented differences.

### How does the syntax differ from ClickHouse?

ClickHouse uses a two-level parametric call syntax separating configuration
arguments from data columns. `duckdb-behavioral` uses standard flat SQL
arguments:

```sql
-- ClickHouse syntax
windowFunnel(3600)(timestamp, cond1, cond2, cond3)
sequenceMatch('(?1).*(?2)')(timestamp, cond1, cond2)
sequenceNextNode('forward', 'head')(timestamp, value, base_cond, ev1, ev2)

-- duckdb-behavioral syntax
window_funnel(INTERVAL '1 hour', timestamp, cond1, cond2, cond3)
sequence_match('(?1).*(?2)', timestamp, cond1, cond2)
sequence_next_node('forward', 'head', timestamp, value, base_cond, ev1, ev2)
```

### What are the naming convention differences?

| ClickHouse | `duckdb-behavioral` |
|---|---|
| `windowFunnel` | `window_funnel` (plus extension `window_funnel_events`) |
| `sequenceMatch` | `sequence_match` |
| `sequenceCount` | `sequence_count` |
| `sequenceMatchEvents` | `sequence_match_events` |
| `sequenceNextNode` | `sequence_next_node` |
| `retention` | `retention` |

ClickHouse uses `camelCase`; `duckdb-behavioral` uses `snake_case`, following
DuckDB's naming conventions.

### Are there differences in parameter types?

| Parameter | ClickHouse | `duckdb-behavioral` |
|---|---|---|
| Window size | Integer (seconds) | DuckDB `INTERVAL` type |
| Mode string | Extra arguments in parameter list | Single optional comma-separated `VARCHAR` before timestamp |
| Time constraints in patterns | Seconds (integer) | Seconds (integer) — same |
| Condition limit | 32 (64 for `sequenceNextNode`) | 32 |
| Timestamp precision | `DateTime` / `DateTime64` (`windowFunnel` rejects `DateTime64` in ClickHouse 26.12) | 7 native types (`DATE` through `TIMESTAMPTZ_NS`) across every function |

### Does ClickHouse have a `sessionize` equivalent?

No. `sessionize` has no direct equivalent in ClickHouse's behavioral analytics
function set; it is an extension addition designed to be called as a window
aggregate with `OVER (PARTITION BY ... ORDER BY ts ASC)`.

### Do I need to set any experimental flags?

No. In ClickHouse, `sequenceNextNode` requires `SET enable_funnel_functions = 1`
(formerly `allow_experimental_funnel_functions`). In `duckdb-behavioral`, all
eight aggregate functions and `behavioral_version()` are enabled immediately on
`LOAD behavioral;`.

## Data Preparation

### What columns does my data need?

| Function | Required Columns |
|---|---|
| `sessionize` | A timestamp column (`DATE` through `TIMESTAMPTZ_NS`) |
| `retention` | Boolean expressions for each cohort period |
| `window_funnel`, `window_funnel_events` | A timestamp column and 1–32 boolean expressions |
| `sequence_match`, `sequence_count`, `sequence_match_events` | A timestamp column and 2–32 boolean expressions |
| `sequence_next_node` | A timestamp column, a `VARCHAR` value column, a base boolean expression, and 1–32 event boolean expressions |

Boolean conditions are normally inline SQL expressions:

```sql
window_funnel(INTERVAL '1 hour', event_time,
  event_type = 'page_view',
  event_type = 'add_to_cart',
  event_type = 'purchase'
)
```

### What is the ideal table structure for behavioral analytics?

A flat event-level table (or Parquet dataset) with one row per user action:

```sql
CREATE TABLE events (
    user_id      VARCHAR NOT NULL,
    event_time   TIMESTAMP NOT NULL,
    event_type   VARCHAR NOT NULL,
    page_url     VARCHAR,
    product_id   VARCHAR,
    revenue      DECIMAL(10,2),
    device_type  VARCHAR,
    campaign     VARCHAR
);
```

No pre-aggregation or pivoting is required.

### Do events need to be sorted before calling these functions?

No. `window_funnel`, `window_funnel_events`, `sequence_match`,
`sequence_count`, and `sequence_match_events` check `(timestamp, conditions)`
order in O(n) and skip `O(n log n)` `pdqsort` whenever events already arrive
sorted; `sequence_next_node` does not even need a full sort, using an O(n)
anchor scan and top-K selection directly over unsorted events.

Do **not** put `ORDER BY` inside the function call
(`window_funnel(... ORDER BY ts)`): on DuckDB before 2.0.0 that hits a DuckDB C
API crash ([Which query shapes crash DuckDB?](#which-query-shapes-crash-duckdb)),
and on DuckDB 2.0+ it only adds unnecessary sorting overhead.

`sessionize` is the exception: it is an aggregate built for
`OVER (... ORDER BY ts ASC)`, where the ascending `ORDER BY` assigns a running
1-based session ID per row. Calling `sessionize` in a plain `GROUP BY` without
`OVER` fails whenever DuckDB delivers rows or merges thread states out of
timestamp order (see
[Why does `sessionize` error with `GROUP BY` or descending order?](#why-does-sessionize-give-odd-results-with-group-by-or-an-error-with-a-descending-order)).

### Can I use these functions with Parquet, CSV, or other file formats?

Yes. DuckDB feeds the extension standard columnar vectors regardless of storage
format (Parquet, CSV, JSON, DuckLake, Iceberg, S3, GCS, local files):

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'view', event_type = 'cart', event_type = 'purchase')
FROM read_parquet('events/*.parquet')
GROUP BY user_id;
```

## Scaling and Memory

### How much data can the extension handle?

Memory per group is constant for `sessionize` and `retention`, and linear in
group size for event-collecting functions:

| Function | Inline `FfiState` | Memory per group |
|---|---|---|
| `retention` | 24 B | O(1) — single `u32` bitmask, zero heap allocations |
| `sessionize` | 56 B | O(1) — first/last timestamps + boundary counter, zero heap allocations |
| `window_funnel`, `window_funnel_events` | 72 B | O(n) — 16 B per matching event (first 2 inline in `SmallVec`) |
| `sequence_match`, `sequence_count`, `sequence_match_events` | 80 B | O(n) — 16 B per matching event (first 2 inline in `SmallVec`) |
| `sequence_next_node` | 104 B | O(n) — 24 B `StoredEvent` (`<= 10 B` UTF-8 values inline; first 2 events inline in `SmallVec`) + external byte buffer only for `> 10 B` values |

Throughput numbers — Criterion.rs microbenchmarks, 10M-row SQL timings, and
10M / 100M real-data ClickBench `hits` comparisons — are on the
[Performance](./internals/performance.md) and
[ClickBench `hits` Benchmark](./internals/hits-benchmark.md) pages.

### How much memory do the functions use?

**O(1)-state functions (constant memory, 100% inline in DuckDB's arena):**
- `retention`: 24 B `FfiState` holding a `u32` bitmask.
- `sessionize`: 56 B `FfiState` (fits in a single 64-byte cache line) holding
  `first_ts`, `last_ts`, `gap`, and `boundaries`.

**Event-collecting functions (linear in events per group):**
- `window_funnel`, `window_funnel_events`, `sequence_match`, `sequence_count`,
  `sequence_match_events`: 72 B or 80 B `FfiState` with the first 2 events
  stored inline in `SmallVec<[Event; 2]>`. Larger groups spill to 16 bytes per
  stored event (~160 KB for 10,000 events).
- `sequence_next_node`: 104 B `FfiState` with the first 2 events inline in
  `SmallVec<[StoredEvent; 2]>`. Each 24-byte `StoredEvent` packs UTF-8 strings
  `<= 10 B` directly inline; only values `> 10 B` spill into a single byte
  buffer per state (with adjacent equal values deduplicated). For 10,000 events
  with short labels (`<= 10 B`), that is ~240 KB total with zero per-string
  allocations.

### What happens if a single user has millions of events?

Memory scales linearly with the events in that single group: 10 million stored
events need ~160 MB for `window_funnel` / `sequence_*`. While finalizing,
general `sequence_*` patterns (those using time constraints, `.`, or mixed
adjacent + `.*` steps) also need ~4 B/event (`u32` `NextTrue` index + `i32`
difference buffer below `i32::MAX` events) plus two rolling bitsets (`n / 4` B)
for `sequence_match` or 1 bit per event per `(?N)`/`.` step for
`sequence_count` and `sequence_match_events`; patterns are capped at 1,024
steps and 64 KiB raw input. Extension heap allocations are not tracked by
DuckDB's `memory_limit`, and an allocation failure raises a clean `out of
memory` SQL error instead of aborting.

Time is linear for `retention`, `sessionize`, `window_funnel` (default and
non-tie paths), `sequence_next_node` (O(n) anchor + top-K selection), and
`sequence_*` patterns built only from conditions and `.*` (or adjacent
conditions via bit-parallel Shift-And). General `sequence_*` patterns run in
worst-case O(s · n) time via gap normalization and monotonic two-pointer gate
cursors — with no ClickHouse-style 1M-iteration `TOO_SLOW` abort. On DuckDB
2.0.1 LTS, finalizing a single 10M-event group with a 3-step `sequence_*`
pattern took 0.41–0.57 s (~350 MB). DuckDB's C API provides no interrupt hook
inside an aggregate finalize call, so a query cannot be cancelled mid-finalize
of one huge group.

Pre-filter by date range when scanning multi-year logs for a single entity:

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'view', event_type = 'cart', event_type = 'purchase')
FROM events
WHERE event_time >= CURRENT_TIMESTAMP - INTERVAL '90 days'
GROUP BY user_id;
```

### Does the extension support out-of-core processing?

No. Aggregate states are held in memory during execution (DuckDB's C API does
not expose external hash-aggregation spilling callbacks to extensions). For
typical `GROUP BY user_id` workloads, per-user groups stay small enough to fit
comfortably in RAM.

## Combine and Aggregate Behavior

### How does `GROUP BY` work with these functions?

All seven grouped aggregates (`retention`, `window_funnel`,
`window_funnel_events`, `sequence_match`, `sequence_count`,
`sequence_match_events`, `sequence_next_node`) follow standard SQL `GROUP BY`
semantics and emit one output row per group (or one row for the whole table if
`GROUP BY` is omitted).

### What is the combine operation and why does it matter?

DuckDB executes aggregates in parallel across worker threads — building
per-thread partial hash-table states during `GROUP BY`, or segment-tree nodes
during windowed `OVER (...)` execution — and merges them through `combine`:

- `sessionize` and `retention` combine in **O(1)** (single cache-line merge or
  bitmask OR).
- Event-collecting functions combine in **O(m)** by appending the source
  state's events in place (`combine` never mutates `source`, because DuckDB's
  `WindowSegmentTree` can share source nodes across frames).

### Can I use these functions with `PARTITION BY` (window functions)?

Yes. `sessionize` is designed specifically for
`OVER (PARTITION BY user_id ORDER BY event_time)`. The other seven aggregates
can also run over running or bounded frames (`OVER (PARTITION BY user_id ORDER
BY event_time ROWS BETWEEN 1000 PRECEDING AND CURRENT ROW)`), though running
frames over large partitions are quadratic for event-collecting functions (see
[Why is my windowed query slow or using a lot of memory?](#why-is-my-windowed-query-slow-or-using-a-lot-of-memory)).
On DuckDB before 2.0.0, avoid `OVER ()` and `UNBOUNDED PRECEDING AND UNBOUNDED
FOLLOWING` frames (next question).

### Which query shapes crash DuckDB?

A defect in DuckDB's C API for aggregate functions
([duckdb/duckdb#26109](https://github.com/duckdb/duckdb/issues/26109)) makes
DuckDB read out of bounds, and usually crash with a segmentation fault, when
**any** aggregate registered through the C API, including every function in
this extension, is called in certain shapes. DuckDB fixed it in 2.0.0 and later
([duckdb/duckdb#26455](https://github.com/duckdb/duckdb/pull/26455) makes the C
API aggregate update flatten the state vector); the heads of the 1.4 and 1.5
branches still lack the fix, and the community channel builds this extension
for 1.4.5 and 1.5.6 as well as 2.0.x. Which DuckDB release crashes on which
shape (`window_funnel`, run by `scripts/crash-shapes.sh`):

| Query shape | 1.3.2 | 1.4.4 | 1.4.5 | 1.5.0 | 1.5.6 | 2.0.0 | 2.0.1 |
|---|---|---|---|---|---|---|---|
| `ORDER BY` inside the call, such as `retention(c1, c2 ORDER BY ts)` | crash | crash | crash | crash | crash | ok | ok |
| `OVER ()` | crash | crash | crash | crash | crash | ok | ok |
| A frame written `BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING` | crash | crash | crash | crash | crash | ok | ok |
| `OVER (PARTITION BY g)` or `OVER (PARTITION BY 1)`, no `ORDER BY` | crash | crash | crash | ok | ok | ok | ok |
| `OVER (PARTITION BY g ORDER BY ts)`, running or bounded frame | ok | ok | ok | ok | ok | ok | ok |

On DuckDB 2.0.0 and 2.0.1 none of the shapes crashed for any of the eight
functions (100,000 rows in one partition), and the seven event functions
returned the same values as the plain aggregate. On 1.3.2 all eight functions
crashed in the whole-partition shapes. On 2.0.1 CI asserts all eight functions
on every crashing shape. The extension cannot work around this: DuckDB passes a
one-element state array while reporting several rows, and the C API has no bind
hook through which an aggregate could reject the query. On a release older than
2.0.0:

- Drop `ORDER BY` from inside the call: every event function sorts by timestamp
  itself.
- Do not use `OVER ()`, `UNBOUNDED..UNBOUNDED` frames, or (before 1.5.0)
  `OVER (PARTITION BY u)` without `ORDER BY`.
- For one value per partition, use `GROUP BY` and join back, or use a bounded
  frame with `ORDER BY`:

```sql
WITH f AS (
  SELECT user_id, window_funnel(INTERVAL '1 hour', ts, c1, c2) AS step
  FROM events GROUP BY user_id
)
SELECT e.*, f.step FROM events e JOIN f USING (user_id);
```

### Why is my windowed query slow or using a lot of memory?

Over a running frame (`OVER (ORDER BY ts)`) every row evaluates a separate
aggregate over all preceding rows, so the event-collecting functions
(`window_funnel`, `window_funnel_events`, `sequence_*`, `sequence_next_node`)
do quadratic work in the partition size, and DuckDB holds ~2,048 active frames
in memory at once. Measured on DuckDB 2.0.1 LTS over one 40,000-row partition:

| Query | Time | Peak memory |
|---|---|---|
| `window_funnel` over running frame `OVER (ORDER BY ts)` | 3.35 s | 712 MB |
| `window_funnel` over bounded frame `ROWS 1000 PRECEDING` | 0.23 s | 80 MB |
| `sessionize` / `retention` over running frame `OVER (ORDER BY ts)` | O(N log N) | ~48 MB (flat) |

Partition by user (`PARTITION BY user_id ORDER BY ts`), bound the frame
(`ROWS BETWEEN 1000 PRECEDING AND CURRENT ROW`), or use `GROUP BY` when one
result per user suffices. Both `sessionize` (56 B inline) and `retention` (24 B
inline) are constant-size exceptions with flat memory and O(N log N)
segment-tree work.

### Why does memory grow after `GROUP BY ... LIMIT`?

When DuckDB stops a grouped scan early — for example
`SELECT g, window_funnel_events(...) FROM t GROUP BY g LIMIT 10` — or when a
query is interrupted or errors above the aggregate, DuckDB does not invoke
`destroy` on aggregate states of groups it never finalized. Any heap buffers
owned by those unreached states stay allocated until process exit. A full scan
leaks nothing.

Confirmed still present on DuckDB 2.0.1 LTS for spilled groups: across 300,000
groups of 10 events, each `LIMIT 10` query leaks ~37 MB for
`window_funnel_events` / `sequence_count` and ~124 MB for `sequence_next_node`.
By contrast, all five aggregate states live inline in DuckDB's arena and the
event-collecting functions keep their first 2 events inline in `SmallVec`, so
**`retention`** (`+0.01 MB`, 100% inline) and small 1–2 matching-event groups in
`window_funnel` (`+0.01 MB`), `sequence_*`, and 1–2 event `<= 10 B`
`sequence_next_node` groups (`+0.00 MB`) never touch the Rust heap and leak
nothing. For larger groups, add `ORDER BY` before `LIMIT` (forcing DuckDB to
finalize all groups), filter with `WHERE` first, or materialize the `GROUP BY`
before applying `LIMIT`.

### Why does `sessionize` give odd results with `GROUP BY`, or an error with a descending order?

`sessionize` compares each row with the previous row in window order, so it
requires `OVER (... ORDER BY ts ASC)`. A plain `GROUP BY` feeds rows in
arbitrary thread order and merges partial states arbitrarily, which either
succeeds accidentally or fails with an explicit ordering error:
- Out-of-order rows within `update`: `sessionize: rows must arrive in ascending timestamp order (got ... before ...); add ORDER BY <timestamp> ASC to the OVER (...) clause`
- Out-of-order states within `combine`: `sessionize: out-of-order window combine (state ending at ... merged before state starting at ...); use sessionize(...) OVER (PARTITION BY ... ORDER BY <timestamp> ASC)`

Descending windows (`ORDER BY ts DESC`) trigger the same error immediately.
Within an ascending window, results are exact across all supported timestamp
types including `±infinity`.

### Can I nest these functions or use them in subqueries?

Yes. Behavioral aggregate results behave like ordinary SQL values in CTEs,
subqueries, `HAVING`, `QUALIFY`, and downstream aggregations:

```sql
WITH user_funnels AS (
    SELECT user_id,
      window_funnel(INTERVAL '1 hour', event_time,
        event_type = 'view', event_type = 'cart', event_type = 'purchase'
      ) AS steps
    FROM events
    GROUP BY user_id
)
SELECT steps, COUNT(*) AS user_count
FROM user_funnels
GROUP BY steps
ORDER BY steps;
```

## Integration

### How do I use this extension with Python?

```python
import duckdb

conn = duckdb.connect()
conn.execute("INSTALL behavioral FROM community")
conn.execute("LOAD behavioral")

df = conn.execute("""
    SELECT user_id,
      window_funnel(INTERVAL '1 hour', event_time,
        event_type = 'view',
        event_type = 'cart',
        event_type = 'purchase') AS steps
    FROM events
    GROUP BY user_id
""").fetchdf()
```

You can also query pandas DataFrames directly:

```python
import pandas as pd

events_df = pd.DataFrame({
    'user_id': ['u1', 'u1', 'u1', 'u2', 'u2'],
    'event_time': pd.to_datetime([
        '2024-01-01 10:00', '2024-01-01 10:30', '2024-01-01 11:00',
        '2024-01-01 09:00', '2024-01-01 09:15'
    ]),
    'event_type': ['view', 'cart', 'purchase', 'view', 'cart']
})

result = conn.execute("""
    SELECT user_id,
      window_funnel(INTERVAL '1 hour', event_time,
        event_type = 'view', event_type = 'cart', event_type = 'purchase'
      ) AS steps
    FROM events_df
    GROUP BY user_id
""").fetchdf()
```

### How do I use this extension with Node.js?

Use the official [`@duckdb/node-api`](https://duckdb.org/docs/stable/clients/nodejs/overview)
package:

```javascript
import { DuckDBInstance } from '@duckdb/node-api';

const instance = await DuckDBInstance.create(':memory:');
const connection = await instance.connect();

await connection.run('INSTALL behavioral FROM community');
await connection.run('LOAD behavioral');

const reader = await connection.runAndReadAll(`
  SELECT user_id,
    window_funnel(INTERVAL '1 hour', event_time,
      event_type = 'view',
      event_type = 'cart',
      event_type = 'purchase') AS steps
  FROM read_parquet('events.parquet')
  GROUP BY user_id
`);
console.log(reader.getRowObjects());
```

### How do I use this extension with dbt?

Add `behavioral` from `community` to `profiles.yml` with `dbt-duckdb`:

```yaml
my_project:
  target: dev
  outputs:
    dev:
      type: duckdb
      path: ':memory:'
      extensions:
        - name: behavioral
          repo: community
```

Then call the functions directly in SQL models:

```sql
-- models/staging/stg_user_funnels.sql
SELECT
    user_id,
    window_funnel(
        INTERVAL '1 hour',
        event_time,
        event_type = 'view',
        event_type = 'cart',
        event_type = 'purchase'
    ) AS furthest_step
FROM {{ ref('stg_events') }}
GROUP BY user_id
```

### Can I use the extension in DuckDB's WASM or HTTP client?

Not yet. The extension is distributed as a native binary (`.so` on Linux,
`.dylib` on macOS, `.dll` on Windows) and requires a native DuckDB runtime.
While CI verifies that the crate compiles for `wasm32-unknown-emscripten`,
DuckDB-WASM targets remain excluded from community distribution pending
end-to-end Emscripten linking and browser load verification.

## Performance

### How fast is the extension?

See [Performance](./internals/performance.md) for Criterion.rs microbenchmarks
(up to 1B elements) and 10M-row SQL timings (`scripts/bench-sql.sh`), and
[ClickBench `hits` Benchmark](./internals/hits-benchmark.md) for real-data
10M & 100M web-analytics comparisons against plain SQL and ClickHouse `26.12.1`.

### Can I run the benchmarks myself?

Yes — see [Benchmarking Methodology](./operations/benchmarking.md) for full
instructions covering Criterion (`cargo bench`), `scripts/bench-sql.sh`, and
`scripts/bench-hits.py`.

### What can I do to improve query performance?

1. **Pre-filter by time range.** A `WHERE event_time >= TIMESTAMP '2024-01-01'`
   clause pushes straight into Parquet row-group pruning and shrinks every
   user's event vector.

2. **Compute multiple behavioral metrics in one `GROUP BY` scan.** Putting
   `window_funnel`, `window_funnel_events`, `sequence_match`, and
   `sequence_count` in the same `SELECT ... GROUP BY user_id` avoids scanning
   and hashing the table multiple times.

3. **Keep `sequence_next_node` labels concise (`<= 10 B` UTF-8) when practical.**
   Values of 10 UTF-8 bytes or fewer pack inline inside each 24-byte
   `StoredEvent` with zero external value-buffer traffic.

4. **Don't add `ORDER BY` for the functions' sake.** Every event-collecting
   function handles unsorted input internally (`sequence_next_node` in O(n)
   without sorting; funnels and sequences with an O(n) presorted check that
   skips `pdqsort` whenever Parquet files are already ordered by timestamp).

5. **Add `ORDER BY` before `LIMIT` on large `GROUP BY` queries.** Prevents
   DuckDB's early-stop `LIMIT` from skipping `destroy` on unreached spilled
   groups in long-lived sessions.
