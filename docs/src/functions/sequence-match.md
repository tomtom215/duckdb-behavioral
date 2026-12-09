# sequence_match

Aggregate function that checks whether a sequence of events matches a pattern.
Uses a mini-regex syntax over condition references.

## Signature

```
sequence_match(pattern VARCHAR, timestamp TIMESTAMP,
               cond1 BOOLEAN, cond2 BOOLEAN [, ...]) -> BOOLEAN
```

**Parameters:**

| Parameter | Type | Description |
|---|---|---|
| `pattern` | `VARCHAR` | Pattern string using the syntax described below |
| `timestamp` | `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `TIMESTAMPTZ_NS`, `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS` | Event timestamp (see [Timestamp types](#timestamp-types)) |
| `cond1..condN` | `BOOLEAN` | Event conditions (2 to 32) |

**Returns:** `BOOLEAN` (nullable) -- `true` if the event stream contains a subsequence
matching the pattern, `false` otherwise, or `NULL` for an empty group, an
all-`NULL`-timestamp group, or a group with no non-`NULL` pattern.

## Usage

```sql
-- Did the user view a product and then purchase?
SELECT user_id,
  sequence_match('(?1).*(?2)', event_time,
    event_type = 'view',
    event_type = 'purchase'
  ) as converted
FROM events
GROUP BY user_id;
```

## Pattern Syntax

Patterns are composed of the following elements:

| Pattern | Description |
|---|---|
| `(?N)` | Match an event where condition N (1-indexed, at most the number of conditions passed) is true |
| `.` | Match exactly one event (any conditions) |
| `.*` | Match zero or more events (any conditions) |
| `(?t>=N)` | Time constraint: at least N seconds since the last `(?N)` or `.` event |
| `(?t<=N)` | Time constraint: at most N seconds since the last `(?N)` or `.` event |
| `(?t>N)` | Time constraint: more than N seconds since the last `(?N)` or `.` event |
| `(?t<N)` | Time constraint: less than N seconds since the last `(?N)` or `.` event |
| `(?t==N)` | Time constraint: exactly N seconds since the last `(?N)` or `.` event |
| `(?t!=N)` | _Extension operator._ Time constraint: not exactly N seconds since the last `(?N)` or `.` event |

ASCII whitespace between pattern steps is ignored, `N` in `(?t op N)` must be
in `0..=9223372036854775807` (`0..=i64::MAX`), consecutive time constraints are
allowed, and each `(?N)` or `.` consumes one distinct event (one event cannot
fill two steps). `'.*'` alone matches any group with at least one non-`NULL`
timestamp, even if no condition fires.

### Pattern Examples

```sql
-- View then purchase (any events in between)
'(?1).*(?2)'

-- View then purchase with no stored event in between (see "Which events count")
'(?1)(?2)'

-- View, exactly one stored event, then purchase
'(?1).(?2)'

-- View, then purchase within 1 hour
'(?1).*(?t<=3600)(?2)'

-- Three-step sequence with time constraints
'(?1).*(?t<=3600)(?2).*(?t<=7200)(?3)'
```

## Behavior

1. Events are sorted by timestamp.
2. The pattern is compiled into a list of steps.
3. Returns `true` if the pattern matches starting at any event. `.*` matches
   as few events as possible (lazy), which decides *which* match
   `sequence_count` and `sequence_match_events` report.

Time constraints are evaluated relative to the timestamp of the event consumed
by the last `(?N)` or `.` step, in seconds. A constraint before any such step
has nothing to measure from and is an error. ClickHouse instead measures a
constraint that follows `.*` from the event after the last match, so
`(?1).*(?t<=3600)(?2)` means "`(?2)` within an hour of `(?1)`" here but not
there; see
[ClickHouse Compatibility](../internals/clickhouse-compatibility.md#known-semantic-differences).

### Time-Constraint Semantics

`(?t op N)` mirrors ClickHouse (verified against its implementation): the
constraint gates the next pattern step, and non-matching events in between
are skipped while the gate can still hold — `(?1)(?t<=10)(?2)` matches `(?2)`
at any event within 10 seconds of `(?1)`. Trailing `(?t<=N)`, `(?t<N)` and
`(?t>=0)` match the empty remainder. `N` is interpreted in seconds with the
elapsed time floored to whole seconds, so `(?t==N)` means "within `[N, N+1)`
seconds" (the faithful generalization of ClickHouse's whole-second `DateTime`
comparison to microsecond and nanosecond timestamps).

### Which events count

Matching sees only *stored* events: rows for which at least one of the
conditions you passed is true. The others are dropped first (as in
ClickHouse), so `.` and `.*` never consume them and they do not break
adjacency. With `sequence_match(p, ts, e = 'view', e = 'purchase')` over a
view, a cart event and a purchase, `'(?1)(?2)'` is **true**: the cart row
satisfies neither condition and is not there. To make every row count, pass one
more condition that is always true:
`sequence_match(p, ts, e = 'view', e = 'purchase', true)` gives **false** for
`'(?1)(?2)'` and true for `'(?1).(?2)'` on the same rows.

### Determinism

Events sort by `(timestamp, conditions)` before matching, so results are
deterministic regardless of thread count or physical row order.

## Errors & NULL Handling

A malformed pattern aborts the query with the parser's position-annotated
message instead of silently returning `NULL`:

```text
sequence_match: invalid sequence pattern '(?1)(?': pattern error at position 6: ...
```

The following inputs also raise descriptive SQL errors:

- **Empty or whitespace-only pattern** — rejected as `empty pattern`.
- **Out-of-range condition** — `condition (?3) is out of range; 2 conditions were passed (valid range: (?1)..=(?2))`. Condition indices must be in `1..=32`.
- **Leading time constraint** — `time constraint must follow an event condition` (no `(?N)` or `.` before it).
- **Time constraint overflow** — `N > i64::MAX` (`9223372036854775807`).
- **Pattern size limits** — more than 1,024 steps (consecutive `.*` collapse into one) or more than 64 KiB of raw pattern text.
- **Conflicting per-group pattern** — `... the pattern argument must be the same for every row of a group` (long invalid patterns are truncated at 60 UTF-8 characters).
- **Coarse timestamp overflow** — finite `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS` values outside signed 64-bit microseconds.
- **Invalid UTF-8** — non-UTF-8 bytes in the pattern argument.
- **Out of memory** — `sequence_match: out of memory while collecting events for one group`.

**`NULL` and empty input:**

- A group with no rows, only `NULL`-timestamp rows, or no non-`NULL` pattern
  returns `NULL`.
- Rows with a `NULL` pattern still contribute their events if another row in
  the group supplies a valid pattern.
- Non-`NULL` patterns on `NULL`-timestamp rows are still validated and recorded
  for the group (malformed or conflicting patterns cannot slip past).
- `NULL` boolean conditions count as `false`.

## Timestamp Types

`TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `DATE`, `TIMESTAMP_S`,
`TIMESTAMP_MS` (all DuckDB 1.3.2+ releases), and `TIMESTAMPTZ_NS` (DuckDB 2.0+,
probed dynamically at load time) are all accepted via native overloads:

- `TIMESTAMP` and `TIMESTAMPTZ` are read as microseconds since the epoch.
- `TIMESTAMP_NS` and `TIMESTAMPTZ_NS` are read as nanoseconds since the epoch,
  preserving exact sub-microsecond ordering and nanosecond-accurate `(?t)`
  whole-second boundaries (e.g., 999,999,999 ns floors to 0 s while
  1,000,000,000 ns floors to 1 s).
- `DATE`, `TIMESTAMP_S`, and `TIMESTAMP_MS` are registered natively (avoiding
  DuckDB's implicit-cast preference for `TIMESTAMP_NS`) and convert losslessly
  to `i64` microseconds internally, preserving DuckDB's `±infinity` sentinels
  and the full `±290,000`-year range (finite values outside signed 64-bit
  microseconds raise a SQL error).
- For `TIMESTAMPTZ` and `TIMESTAMPTZ_NS`, timestamps represent UTC instants
  independent of the session time zone (casting to naive `TIMESTAMP` instead
  converts to local time, which can reorder events around a daylight-saving
  change).

## Implementation

| Operation | Complexity |
|---|---|
| Update | O(1) amortized (read-only on non-matching rows; lock-free `u16` pattern interning) |
| Combine | O(m) where m = stored events in other state |
| Finalize | O(1) when `seen_conditions` / `min_events` proves no match; otherwise O(n log n) sort (O(n) if presorted), then O(n) for wildcard-separated patterns and bit-parallel Shift-And O(n · ceil(k / 64)) for adjacent conditions (`k <= 1024`), or O(s · n) worst-case with normalized gaps and monotonic two-pointer gate cursors |
| Space | O(n) stored matching events (`SequenceState` = 72 B, inline `FfiState` = 80 B for `<= 2` events) + O(n) bytes (`n / 4` rolling bitsets + `4 * n` `u32` index) during finalize |

Measured throughput is on the [Performance](../internals/performance.md) page.

Short patterns (`<= 128 B`, up to 256 per process) intern once into a lock-free
process-wide table (`PreparedPattern` with pre-normalized gaps and
`required_mask`), storing only a copyable `pattern_slot: u16` on
`SequenceState` (zero cross-core `Arc` atomic refcount contention; longer or
overflow patterns fall back to an 8-slot thread-local `Arc` MRU cache).
Impossible groups short-circuit in O(1) via `seen_conditions` without sorting.

Patterns outside the fast paths run a backward feasibility pass using monotonic
two-pointer gate cursors to mark, for each `(?N)` or `.` step, the events from
which the rest of the pattern can still complete. `sequence_match` checks
reachability directly using only two rolling bitsets (`n / 4` bytes) plus a
compact `u32` index table (`4 * n` bytes) regardless of pattern length;
`sequence_count` and `sequence_match_events` keep one bit per event per
`(?N)`/`.` step and follow with a greedy forward walk. This produces the exact
same match a lazy backtracking search finds first, in O(s · n) worst-case time
with no iteration cap or quadratic blowup. Through v0.9.1 the extension used
backtracking search, where a non-matching group could take seconds (8.3–9.1 s
for `(?1).*(?t<5)(?2).*(?3)` at 32,000 events). Patterns are capped at 1,024
steps (64 KiB raw input), and allocation failure raises an `out of memory` SQL
error instead of aborting.

## See Also

- [`sequence_count`](./sequence-count.md) -- count non-overlapping matches of the same pattern
- [`sequence_match_events`](./sequence-match-events.md) -- return the timestamps of each matched step
- [`sequence_next_node`](./sequence-next-node.md) -- find the next event value after a pattern match
