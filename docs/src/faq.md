# FAQ

Frequently asked questions about `duckdb-behavioral`.

## Loading the Extension

### How do I install the extension?

The extension is available in the
[DuckDB Community Extensions](https://github.com/duckdb/community-extensions)
repository. Install and load with:

```sql
INSTALL behavioral FROM community;
LOAD behavioral;
```

No build tools, compilation, or `-unsigned` flag required.

### Can I build from source instead?

Yes. DuckDB only loads files ending in `.duckdb_extension` that carry its
metadata footer, so build in release mode and append the footer first:

```bash
cargo build --release
git submodule update --init --recursive   # first time only
cp target/release/libbehavioral.so /tmp/behavioral.duckdb_extension   # .dylib on macOS
python3 extension-ci-tools/scripts/append_extension_metadata.py \
  -l /tmp/behavioral.duckdb_extension -n behavioral \
  -p linux_amd64 -dv v1.2.0 -ev v0.12.0 \
  -o /tmp/behavioral.duckdb_extension
```

Locally built extensions are unsigned, so load them with `-unsigned`:

```bash
duckdb -unsigned -c "LOAD '/tmp/behavioral.duckdb_extension'; SELECT behavioral_version();"
```

`make configure release` does the same through DuckDB's `extension-ci-tools`
and writes `build/release/behavioral.duckdb_extension`. See
[Getting Started](./getting-started.md) for the platform names.

### The extension fails to load. What should I check?

1. **DuckDB version mismatch**: The community repository publishes a build
   per DuckDB release; a release newer than the last community build may not
   have one yet. A locally built extension is stamped for the stable C API
   (`-dv v1.2.0`, ABI type `C_STRUCT`) and loads into any DuckDB release with
   that C API or newer; stamping it `C_STRUCT_UNSTABLE` would pin it to the one
   release named by `-dv`.

2. **Missing `-unsigned` flag** (local builds only): DuckDB rejects unsigned
   extensions by default. Use `duckdb -unsigned` or set
   `allow_unsigned_extensions=true`. This does not apply when installing via
   `INSTALL behavioral FROM community`.

3. **Wrong file path** (local builds only): Point `LOAD` at the stamped
   `.duckdb_extension` file (`build/release/behavioral.duckdb_extension` from
   `make configure release`, or the file you ran `append_extension_metadata.py`
   on). DuckDB refuses the raw `.so`/`.dylib` from `cargo build --release`
   ("DuckDB extensions are files ending with '.duckdb_extension'").

4. **Platform mismatch** (local builds only): An extension built on Linux cannot
   be loaded on macOS, and vice versa. The community extension handles platform
   selection automatically.

## Functions

### What is the difference between sequence_match, sequence_count, and sequence_match_events?

All three use the same pattern syntax and matching engine, but return different results:

| Function | Returns | Use Case |
|---|---|---|
| `sequence_match` | `BOOLEAN` | Did the pattern occur at all? |
| `sequence_count` | `BIGINT` | How many times did the pattern occur (non-overlapping)? |
| `sequence_match_events` | `LIST(TIMESTAMP)` | At what timestamps did each step match? |

Use `sequence_match` for filtering, `sequence_count` for frequency analysis, and
`sequence_match_events` for diagnostic investigation of when each step was
satisfied.

### How many boolean conditions can I use?

| Function | Conditions |
|---|---|
| `window_funnel`, `window_funnel_events` | 1 to 32 |
| `retention`, `sequence_match`, `sequence_count`, `sequence_match_events` | 2 to 32 |
| `sequence_next_node` | a base condition plus 1 to 32 event conditions |

The conditions are stored internally as a `u32` bitmask, so 32 is a hard
limit of the data type. ClickHouse's `windowFunnel` and `sequenceMatch` also
stop at 32; its `sequenceNextNode` allows up to 64 event conditions.

### How are NULL values handled?

- **NULL timestamps**: Rows with NULL timestamps are ignored during update.
- **NULL conditions**: NULL boolean conditions are treated as `false`.
- **NULL pattern**: `sequence_match` and `sequence_count` return `NULL`;
  `sequence_match_events` returns an empty list. An empty pattern string is
  malformed and raises an error.
- **NULL configuration** (other than the pattern): a `NULL` `window_funnel`
  window skips that row; a `NULL` mode means no mode; a `NULL`
  `sequence_next_node` direction is treated as `'forward'` and a `NULL` base as
  `'first_match'`.
- **sequence_next_node**: NULL event column values are stored and can be returned
  as the result. The function returns NULL when no match is found or no adjacent
  event exists.

### When should I use window_funnel vs. sequence_match?

Both functions analyze multi-step user journeys, but they serve different purposes:

- **`window_funnel`** answers: "How far did the user get through a specific ordered
  funnel within a time window?" It returns a step count (0 to N) and supports
  behavioral modes (`strict`, `strict_once`, etc.). Best for conversion funnel
  analysis where you want drop-off rates between steps.

- **`sequence_match`** answers: "Did a specific pattern of events occur?" It uses
  a flexible regex-like syntax supporting wildcards (`.`, `.*`) and time
  constraints (`(?t<=3600)`). Best for detecting complex behavioral patterns
  that go beyond simple ordered steps.

Use `window_funnel` when you need step-by-step drop-off metrics. Use
`sequence_match` when you need flexible pattern matching with arbitrary gaps
and time constraints.

## Pattern Syntax

### Quick reference

| Pattern | Description |
|---|---|
| `(?N)` | Match an event where condition N (1-indexed) is true |
| `.` | Match exactly one stored event (a row with at least one true condition) |
| `.*` | Match zero or more stored events |
| `(?t>=N)` | At least N seconds since previous match |
| `(?t<=N)` | At most N seconds since previous match |
| `(?t>N)` | More than N seconds since previous match |
| `(?t<N)` | Less than N seconds since previous match |
| `(?t==N)` | Exactly N seconds since previous match |
| `(?t!=N)` | Not exactly N seconds since previous match |

### Common patterns

```sql
-- User viewed then purchased (any events in between)
'(?1).*(?2)'

-- User viewed then purchased with no stored event in between (rows with no
-- true condition are dropped first; add a final `true` condition to count them)
'(?1)(?2)'

-- User viewed, then purchased within 1 hour (3600 seconds)
'(?1).*(?t<=3600)(?2)'

-- Three-step funnel with time constraints
'(?1).*(?t<=3600)(?2).*(?t<=7200)(?3)'
```

## Window Funnel Modes

### What modes are available and how do they combine?

Five ClickHouse-compatible modes plus one extension mode are available, each
adding an independent constraint:

| Mode | Effect |
|---|---|
| `strict_deduplication` | A condition firing again for a step already reached stops the scan (`'strict'` is an alias that ClickHouse 26.9 rejects) |
| `strict_order` | Once a chain has been entered, an event matching no condition, or a step arriving before its predecessor has been reached, stops the scan |
| `strict_increase` | Each step must be strictly later than the step before it, so one event cannot fill two steps |
| `strict_once` | An event fills at most one step of a chain |
| `allow_reentry` | Requires `strict_order`: a step arriving before its predecessor is skipped instead of stopping the scan |
| `timestamp_dedup` | _Extension._ Same as `strict_increase` |

Modes are independently combinable via a comma-separated string:

```sql
window_funnel(INTERVAL '1 hour', 'strict_increase, strict_once',
  ts, cond1, cond2, cond3)
```

## Differences from ClickHouse

### How does the syntax differ from ClickHouse?

ClickHouse uses a two-level call syntax where configuration parameters are
separated from data parameters by an extra set of parentheses. `duckdb-behavioral`
uses a flat parameter list, consistent with standard SQL function syntax.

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

| ClickHouse | duckdb-behavioral |
|---|---|
| `windowFunnel` | `window_funnel` |
| `sequenceMatch` | `sequence_match` |
| `sequenceCount` | `sequence_count` |
| `sequenceNextNode` | `sequence_next_node` |
| `retention` | `retention` |

ClickHouse uses `camelCase`. `duckdb-behavioral` uses `snake_case`, following
DuckDB's naming conventions.

### Are there differences in parameter types?

| Parameter | ClickHouse | duckdb-behavioral |
|---|---|---|
| Window size | Integer (seconds) | DuckDB `INTERVAL` type |
| Mode string | Second parameter in the parameter list | Optional `VARCHAR` before timestamp |
| Time constraints in patterns | Seconds (integer) | Seconds (integer) -- same |
| Condition limit | 32 (64 for `sequenceNextNode`) | 32 |

The `INTERVAL` type is more expressive than raw seconds. You can write
`INTERVAL '1 hour'`, `INTERVAL '30 minutes'`, or `INTERVAL '2 days'` instead of
computing the equivalent number of seconds.

### Does this extension have a sessionize equivalent in ClickHouse?

No. The `sessionize` function has no direct equivalent in ClickHouse's behavioral
analytics function set. It is an addition in this extension for assigning
session IDs based on inactivity gaps, designed to be used as a window
aggregate with `OVER (PARTITION BY ... ORDER BY ...)`.

### Do I need to set any experimental flags?

No. In ClickHouse, `sequenceNextNode` requires
`SET enable_funnel_functions = 1` (formerly `allow_experimental_funnel_functions`,
which is still accepted). In `duckdb-behavioral`, all eight
functions are available immediately after loading the extension, with no
experimental flags required.

## Data Preparation

### What columns does my data need?

The required columns depend on which function you use:

| Function | Required Columns |
|---|---|
| `sessionize` | A `TIMESTAMP` column for event time |
| `retention` | Boolean expressions for each cohort period |
| `window_funnel` | A `TIMESTAMP` column and boolean expressions for each funnel step |
| `sequence_match` / `sequence_count` / `sequence_match_events` | A `TIMESTAMP` column and boolean expressions for conditions |
| `sequence_next_node` | A `TIMESTAMP` column, a `VARCHAR` value column, and boolean expressions for conditions |

The boolean "condition" parameters are typically inline expressions rather than
stored columns. For example:

```sql
-- Conditions are computed inline from existing columns
window_funnel(INTERVAL '1 hour', event_time,
  event_type = 'page_view',       -- cond1: computed from event_type
  event_type = 'add_to_cart',     -- cond2: computed from event_type
  event_type = 'purchase'         -- cond3: computed from event_type
)
```

### What is the ideal table structure for behavioral analytics?

A single event-level table with one row per user action works best. The minimum
structure is:

```sql
CREATE TABLE events (
    user_id    VARCHAR NOT NULL,   -- or INTEGER, UUID, etc.
    event_time TIMESTAMP NOT NULL,
    event_type VARCHAR NOT NULL    -- the action taken
);
```

For richer analysis, add context columns:

```sql
CREATE TABLE events (
    user_id      VARCHAR NOT NULL,
    event_time   TIMESTAMP NOT NULL,
    event_type   VARCHAR NOT NULL,
    page_url     VARCHAR,            -- for web analytics
    product_id   VARCHAR,            -- for e-commerce
    revenue      DECIMAL(10,2),      -- for purchase events
    device_type  VARCHAR,            -- for segmentation
    campaign     VARCHAR             -- for attribution
);
```

All behavioral functions operate on this flat event stream. There is no need for
pre-aggregated or pivoted data.

### Do events need to be sorted before calling these functions?

No. All event-collecting functions (`window_funnel`, `sequence_match`,
`sequence_count`, `sequence_match_events`, `sequence_next_node`) sort events by
timestamp internally during the finalize phase. You do not need an `ORDER BY`
clause for these aggregate functions.

Do **not** put an `ORDER BY` inside the function call
(`window_funnel(... ORDER BY ts)`): DuckDB runs such ordered aggregates
through a code path that crashes every C API aggregate on DuckDB before
2.0.0, this extension's included (see [Which query shapes crash DuckDB?](#which-query-shapes-crash-duckdb)).
It is never needed, because every function sorts by timestamp itself.

When events already arrive in timestamp order, a presorted check skips the
O(n log n) sort, reducing finalize to O(n).

`sessionize` is the exception: it is an aggregate meant to be used with
`OVER (... ORDER BY ...)`, and the `ORDER BY` in the `OVER` clause is what
makes it assign a running session ID per row (without `OVER` it returns the
number of sessions in the group):

```sql
sessionize(event_time, INTERVAL '30 minutes') OVER (
    PARTITION BY user_id ORDER BY event_time
)
```

### Can I use these functions with Parquet, CSV, or other file formats?

Yes. DuckDB can read from Parquet, CSV, JSON, and many other formats directly.
The behavioral functions operate on DuckDB's internal columnar representation,
so the source format is irrelevant:

```sql
-- Query Parquet files directly
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'view', event_type = 'cart', event_type = 'purchase')
FROM read_parquet('events/*.parquet')
GROUP BY user_id;

-- Query CSV files
SELECT user_id,
  retention(
    event_date = '2024-01-01',
    event_date = '2024-01-02',
    event_date = '2024-01-03')
FROM read_csv('events.csv')
GROUP BY user_id;
```

## Scaling and Memory

### How much data can the extension handle?

Memory is what bounds a group, and it is linear in the events of one group:

| Function | Memory per group |
|---|---|
| `sessionize` | O(1) per partition segment |
| `retention` | O(1) -- a single `u32` bitmask |
| `window_funnel`, `window_funnel_events`, `sequence_match`, `sequence_count`, `sequence_match_events` | O(n) -- 16 bytes per event |
| `sequence_next_node` | O(n) -- 24-byte `StoredEvent` (`<= 10 B` strings inline), plus external value bytes only for `> 10 B` values |

Throughput, measured with Criterion.rs on the Rust aggregate state and end to
end in SQL, is on the [Performance](./internals/performance.md) page.

In practice, real-world datasets with billions of rows are easily handled because
the functions operate on partitioned groups (e.g., per-user), not the entire table
at once. A table with 1 billion rows across 10 million users has only 100 events
per user on average.

### How much memory do the functions use?

Memory usage depends on the function category:

**O(1)-state functions** (constant memory regardless of group size):
- `sessionize`: Tracks only `first_ts`, `last_ts`, and `boundaries` count. Requires
  a few dozen bytes per partition segment, regardless of how many events exist.
- `retention`: Stores a single `u32` bitmask (4 bytes) per group. One billion
  rows with retention requires effectively zero additional memory.

**Event-collecting functions** (linear memory proportional to group size):
- `window_funnel`, `window_funnel_events`, `sequence_match`, `sequence_count`,
  `sequence_match_events`: Store every event as a 16-byte `Event` struct (first
  2 events inline in `SmallVec`). For a group with 10,000 events, this requires
  approximately 160 KB.
- `sequence_next_node`: Stores every event as a 24-byte `StoredEvent` record
  (first 2 events inline in `SmallVec`) that stores strings up to 10 UTF-8
  bytes directly inline, spilling only `> 10 B` values to a single byte buffer
  per state (with adjacent equal values deduplicated). For a group with 10,000
  events, this requires approximately 240 KB plus external bytes only for
  values longer than 10 bytes.

**Rule of thumb**: For event-collecting functions, estimate memory as
`16 bytes * (events in largest group)` for most functions, or
`24 bytes * (events in largest group)` plus external bytes for `> 10 B` values
for `sequence_next_node`. The group is
defined by `GROUP BY` for aggregate functions or `PARTITION BY` for `sessionize`.

### What happens if a single user has millions of events?

Memory scales linearly with the number of events in that group: a single user
with 10 million events needs about 160 MB for the event-collecting functions
(16 bytes per event). While finalizing, `sequence_*` patterns that use more
than conditions and `.*` also need about 4 bytes per event (`u32` `NextTrue`
index, plus an `i32` difference buffer below `i32::MAX` events) plus two
rolling bitsets (`n / 4` bytes) for `sequence_match`, or one bit per event per
`(?N)`/`.` step for `sequence_count` and `sequence_match_events`; patterns are
capped at 1024 steps (and 64 KiB raw input). This memory is not counted against
DuckDB's `memory_limit`; an allocation that fails raises an `out of memory`
error instead of crashing.

Time is linear for `window_funnel`, `retention`, `sessionize`,
`sequence_next_node`, and for `sequence_*` patterns built only from
conditions and `.*` (adjacent conditions up to 1,024 steps use bit-parallel
Shift-And). Other `sequence_*` patterns (time constraints, `.`,
adjacent conditions mixed with `.*`) take O(s · n) worst-case time for `s`
pattern steps after gap normalization and monotonic two-pointer gate cursors.
With one group of 10 million events and a 3-step `sequence_*` pattern on
DuckDB 2.0.1, finalize took 0.41–0.57 s (350 MB). Through v0.9.1 these patterns
used a backtracking search that was quadratic when the pattern did not complete:
8.3–9.1 s at 32,000 events, and 32–35 s for `sequence_match_events`. DuckDB's C
API gives an aggregate no way to observe an interrupt, so a query cannot be
cancelled while one group is being finalized.

If you have users with extremely large event counts, consider pre-filtering to a
relevant time window before applying behavioral functions:

```sql
-- Pre-filter to last 90 days before funnel analysis
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'view', event_type = 'cart', event_type = 'purchase')
FROM events
WHERE event_time >= CURRENT_TIMESTAMP - INTERVAL '90 days'
GROUP BY user_id;
```

### Does the extension support out-of-core processing?

The extension itself does not implement out-of-core (disk-spilling) strategies.
However, DuckDB's query engine handles memory management for the overall query
pipeline. The aggregate state for each group is held in memory during execution.
For most workloads where `GROUP BY` partitions data into reasonably sized groups
(thousands to tens of thousands of events per user), this is not a concern.

## Combine and Aggregate Behavior

### How does GROUP BY work with these functions?

The aggregate functions (`retention`, `window_funnel`, `sequence_match`,
`sequence_count`, `sequence_match_events`, `sequence_next_node`) follow standard
SQL `GROUP BY` semantics. Each group produces one output row:

```sql
-- One result per user
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'view', event_type = 'purchase') as steps
FROM events
GROUP BY user_id;

-- One result per user per day
SELECT user_id, event_time::DATE as day,
  sequence_match('(?1).*(?2)', event_time,
    event_type = 'view', event_type = 'purchase') as converted
FROM events
GROUP BY user_id, day;
```

If you omit `GROUP BY`, the function aggregates over the entire table (all rows
form a single group):

```sql
-- Single result for the entire table
SELECT retention(
    event_date = '2024-01-01',
    event_date = '2024-01-02'
  ) as overall_retention
FROM events;
```

### What is the combine operation and why does it matter?

DuckDB processes aggregate functions using a segment tree, which requires merging
partial aggregate states. The `combine` operation merges two states into one.
For event-collecting functions, this means appending one state's events to
another's.

This is an internal implementation detail that you do not need to worry about for
correctness. However, it affects performance:

- `sessionize` and `retention` have O(1) combine (constant time regardless of
  data size), making them extremely fast even at billion-row scale.
- Event-collecting functions have O(m) combine where m is the number of events
  in the source state. With many partial states, combine becomes the dominant
  cost; the [Performance](./internals/performance.md) page has the measured
  figures.

### Can I use these functions with PARTITION BY (window functions)?

Yes. DuckDB can run any aggregate as a window function, and `sessionize` is
designed to be used that way:

```sql
SELECT sessionize(event_time, INTERVAL '30 minutes') OVER (
    PARTITION BY user_id ORDER BY event_time
) as session_id
FROM events;
```

The other functions are normally used with `GROUP BY`:

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time, cond1, cond2)
FROM events
GROUP BY user_id;
```

They also work over running or sliding frames, for example
`OVER (PARTITION BY user_id ORDER BY event_time)` gives a running funnel
step per row; over large partitions that is slow (see
[Why is my windowed query slow](#why-is-my-windowed-query-slow-or-using-a-lot-of-memory)).
Avoid `OVER ()` and `UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING` frames; see
the next question.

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
on every crashing shape. The extension cannot work around this: it never sees
the problem state array (see below). So on a release older than 2.0.0:

- Drop `ORDER BY` from inside the call: every function sorts by timestamp itself.
- Do not use `OVER ()`, `UNBOUNDED..UNBOUNDED` frames, or a window with only a
  `PARTITION BY`. **`OVER (PARTITION BY u)` is safe only from DuckDB 1.5.0**;
  earlier versions of this page recommended it as the replacement, which
  crashes on 1.3.2, 1.4.4 and 1.4.5.
- For one value per partition use `GROUP BY` and join back (below), or a
  bounded frame such as `ROWS BETWEEN 100000 PRECEDING AND 100000 FOLLOWING`
  with an `ORDER BY`, which ran cleanly.

The safe alternatives return the same values as the equivalent `GROUP BY` (0
mismatches over 50 partitions of 400 rows).

The extension cannot detect or refuse the crashing shapes: DuckDB passes a
one-element state array while reporting several rows, and the C API has no
bind hook through which an aggregate could reject the query. Valgrind showed
no invalid reads for `GROUP BY`, `FILTER`, `DISTINCT`, running frames
(`OVER (... ORDER BY ts)`), sliding frames, or `EXCLUDE`.

A whole-partition value can also be computed with `GROUP BY` and joined back:

```sql
WITH f AS (
  SELECT user_id, window_funnel(INTERVAL '1 hour', ts, c1, c2) AS step
  FROM events GROUP BY user_id
)
SELECT e.*, f.step FROM events e JOIN f USING (user_id);
```

### Why is my windowed query slow or using a lot of memory?

Over a running frame (`OVER (ORDER BY ts)`) every row is a separate
aggregate over all rows before it, so the event-collecting functions
(`window_funnel`, `window_funnel_events`, the `sequence_*` functions,
`sequence_next_node`) do work quadratic in the partition size. DuckDB also
keeps about 2,048 of those frames in memory at once. Measured on DuckDB 2.0.1
LTS over one 40,000-row partition:

| Query | Time | Peak memory |
|---|---|---|
| `window_funnel` over running frame `OVER (ORDER BY ts)` | 3.35 s | 712 MB |
| `window_funnel` over bounded frame `ROWS 1000 PRECEDING` | 0.23 s | 80 MB |
| `sessionize` / `retention` over running frame `OVER (ORDER BY ts)` | O(N log N) | ~48 MB (flat) |

This is inherent to running frames through DuckDB's C API, which has no
window-specific callback. Partition by user (`PARTITION BY user_id ORDER BY
ts`) so each partition stays small, bound the frame (`ROWS BETWEEN 1000
PRECEDING AND CURRENT ROW`; the cost is then proportional to rows times frame
width), or use `GROUP BY` when one value per user is enough. Both `sessionize`
and `retention` are constant-size exceptions: their states fit inline in 56 B
and 24 B (`O(N log N)` segment-tree combine, flat ~48 MB RAM at 40,000 rows).

### Why does memory grow after `GROUP BY ... LIMIT`?

When DuckDB stops a grouped scan early, for example `SELECT g, window_funnel_events(...)
FROM t GROUP BY g LIMIT 10`, or when a query is interrupted or fails above the
aggregate, it never destroys the aggregate states of the groups it did not
reach. Any heap-allocated event buffers owned by those unreached states stay
allocated until the process exits. This is DuckDB's behaviour for every
aggregate that owns heap memory, and valgrind attributes the loss to the
unreached groups only: a full scan leaks nothing.

Confirmed still present on DuckDB 2.0.1 LTS for spilled groups: on 300,000
groups of 10 events, each `LIMIT 10` query leaks about 37 MB for
`window_funnel_events` and `sequence_count` and about 124 MB for
`sequence_next_node`. By contrast, all five aggregate states live inline in
DuckDB's aggregate state arena (via `FfiState<T>`) and the event-collecting
functions keep their first 2 events inline in `SmallVec`, so **`retention`**
(`+0.01 MB`, 100% inline) and small 1–2 matching-event groups in
`window_funnel` (`+0.01 MB`), `sequence_*`, and 1–2 event `<= 10 B`
`sequence_next_node` groups (`+0.00 MB`) never spill to the Rust heap and leak
nothing. If you need the first few groups over larger event histories, put an
`ORDER BY` before the `LIMIT` (the scan then reaches every group), filter first
(`WHERE user_id IN (...)`), or materialise the aggregate into a table and
`LIMIT` that. A process that runs many such queries and lives long, such as a
notebook, will grow.

### Why does `sessionize` give odd results with `GROUP BY`, or an error with a descending order?

`sessionize` compares each row with the previous one in window order, so it
needs `OVER (... ORDER BY ts)` with an ascending order. A plain `GROUP BY`
aggregate sees rows in whatever order and thread split DuckDB chooses and
merges per-thread states in any order, so a run is either correct or raises
`rows must arrive in ascending timestamp order` (it used to return a different
count per run). A descending order is that same error: it used to read every
gap as enormous and open a session on every row. Within an ascending window
the result is exact, including across `±infinity` timestamps.

### How many conditions can I pass?

At most 32 (`retention`, `sequence_match`, `sequence_count` and
`sequence_match_events` need at least 2; `window_funnel` and
`window_funnel_events` at least 1; `sequence_next_node` takes a base condition
plus 1 to 32 event conditions). With a 33rd, DuckDB reports a binder error that
lists every overload (tens of kilobytes); the limit is not mentioned in it.

### Can I nest these functions or use them in subqueries?

Yes. The results of behavioral functions can be used in subqueries, CTEs, and
outer queries like any other SQL expression:

```sql
-- Use window_funnel results in a downstream aggregation
WITH user_funnels AS (
    SELECT user_id,
      window_funnel(INTERVAL '1 hour', event_time,
        event_type = 'view', event_type = 'cart', event_type = 'purchase'
      ) as steps
    FROM events
    GROUP BY user_id
)
SELECT steps, COUNT(*) as user_count
FROM user_funnels
GROUP BY steps
ORDER BY steps;
```

## Integration

### How do I use this extension with Python?

Use the `duckdb` Python package. Install and load the extension from the
community repository:

```python
import duckdb

conn = duckdb.connect()
conn.execute("INSTALL behavioral FROM community")
conn.execute("LOAD behavioral")

# Run behavioral queries and get results as a DataFrame
df = conn.execute("""
    SELECT user_id,
      window_funnel(INTERVAL '1 hour', event_time,
        event_type = 'view',
        event_type = 'cart',
        event_type = 'purchase') as steps
    FROM events
    GROUP BY user_id
""").fetchdf()
```

You can also pass pandas DataFrames directly to DuckDB:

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
      ) as steps
    FROM events_df
    GROUP BY user_id
""").fetchdf()
```

### How do I use this extension with Node.js?

Use the `duckdb-async` or `duckdb` npm package:

```javascript
const duckdb = require('duckdb');
const db = new duckdb.Database(':memory:');

db.run("INSTALL behavioral FROM community", (err) => {
    if (err) throw err;
    db.run("LOAD behavioral", (err) => {
        if (err) throw err;

        db.all(`
            SELECT user_id,
              window_funnel(INTERVAL '1 hour', event_time,
                event_type = 'view',
                event_type = 'cart',
                event_type = 'purchase') as steps
            FROM read_parquet('events.parquet')
            GROUP BY user_id
        `, (err, rows) => {
            console.log(rows);
        });
    });
});
```

### How do I use this extension with dbt?

dbt-duckdb supports loading community extensions. Add the extension to your
`profiles.yml`:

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

Then use the behavioral functions directly in your dbt models:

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
    ) as furthest_step
FROM {{ ref('stg_events') }}
GROUP BY user_id
```

```sql
-- models/staging/stg_user_sessions.sql
SELECT
    user_id,
    event_time,
    sessionize(event_time, INTERVAL '30 minutes') OVER (
        PARTITION BY user_id ORDER BY event_time
    ) as session_id
FROM {{ ref('stg_events') }}
```

### Can I use the extension in DuckDB's WASM or HTTP client?

No. The extension is a native loadable binary (`.so` on Linux, `.dylib` on macOS)
and requires the native DuckDB runtime. It cannot be loaded in DuckDB-WASM
(browser) or through the DuckDB HTTP API without a native DuckDB server process
backing the connection.

## Performance

### How fast is the extension?

The current numbers, with their intervals, the machine and the build, are on
the [Performance](./internals/performance.md) page: Criterion.rs microbenchmarks
of the Rust aggregate state, and end-to-end SQL timings for 10 million rows.

See the [Performance](./internals/performance.md) page for full methodology and
optimization history.

### Can I run the benchmarks myself?

Yes:

```bash
cargo bench                    # Run all benchmarks
cargo bench -- sessionize      # Run a specific group
cargo bench -- sequence_match  # Another specific group
```

Results are stored in `target/criterion/` and automatically compared against
previous runs.

### What can I do to improve query performance?

1. **Pre-filter by time range.** Reduce the number of events before applying
   behavioral functions. A `WHERE event_time >= '2024-01-01'` clause can
   dramatically reduce the working set.

2. **Use `GROUP BY` to keep group sizes reasonable.** Partitioning by `user_id`
   ensures each group contains only one user's events rather than the entire table.

3. **Don't add `ORDER BY` for the functions' sake.** Every event-collecting
   function sorts by timestamp itself, and when rows already arrive in
   timestamp order (for example, from a file written in that order) a
   presorted check skips the O(n log n) sort. Never put `ORDER BY` inside the
   call (`window_funnel(... ORDER BY ts)`): it crashes DuckDB before 2.0.0 (see
   [Which query shapes crash DuckDB?](#which-query-shapes-crash-duckdb)).

4. **Use Parquet format.** Parquet's columnar storage and predicate pushdown
   work well with DuckDB's query optimizer, reducing I/O for behavioral queries
   that typically read only a few columns.
