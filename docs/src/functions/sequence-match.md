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

**Returns:** `BOOLEAN` -- `true` if the event stream contains a subsequence
matching the pattern, `false` otherwise.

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
| `(?t!=N)` | Time constraint: not exactly N seconds since the last `(?N)` or `.` event |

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

## Errors

A malformed pattern aborts the query with the parser's position-annotated
message instead of silently returning `NULL`:

```text
sequence_match: invalid sequence pattern '(?1)(?': pattern error at position 6: ...
```

So do a condition number above the number of conditions passed
(`condition (?3) is out of range; 2 conditions were passed (valid range: (?1)..=(?2))`)
and a time constraint with no `(?N)` or `.` before it (`time constraint must
follow an event condition`). Long invalid pattern strings are truncated at 60
UTF-8 characters in error output.

A pattern of more than 1024 steps or more than 64 KiB of raw pattern text is
rejected; consecutive `.*` count once. Condition indices must be in `1..=32`.

A `NULL` pattern yields a `NULL` result (lenient), matching SQL aggregate
conventions, as does a group with no rows or only rows whose timestamp is
`NULL`.

The `pattern` argument must be the same for every row of a group (normally a
literal). A group with two different non-`NULL` values is an error, whatever
the row order (`... the pattern argument must be the same for every row of a
group`). `NULL` values are ignored.

### Timestamp types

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
| Update | O(1) amortized (event append) |
| Combine | O(m) where m = events in other state |
| Finalize | O(n log n) sort; then O(n) for wildcard-separated patterns and bit-parallel Shift-And O(n · ceil(k / 64)) for adjacent conditions (k <= 1024), otherwise O(s · n) worst-case with normalized gaps and monotonic two-pointer gate cursors |
| Space | O(n) -- all collected events |

Measured throughput is on the [Performance](../internals/performance.md) page.

Patterns outside the fast paths first normalize redundant gap gates and then
match in two passes: a backward pass using monotonic two-pointer gate cursors
marks, for each `(?N)` or `.` step, the events from which the rest of the
pattern can still complete; a forward walk then takes the earliest such event
at each step. This returns the same match as a lazy backtracking search
would find first, in O(s · n) worst-case time without any quadratic or
`O(s · n log n)` blowup. Through v0.9.1 the extension used that search, and a
group that did not match could take seconds (8.3–9.1 s for
`(?1).*(?t<5)(?2).*(?3)` at 32,000 events). For `sequence_match`, finalize
keeps only two rolling bitsets (`n / 4` bytes) plus a compact `u32` index table
(`4 * n` bytes) regardless of pattern length; `sequence_count` and
`sequence_match_events` keep one bit per event per `(?N)`/`.` step. Patterns
are capped at 1024 steps (64 KiB raw input), and an allocation that fails
raises an `out of memory` error instead of crashing.

## See Also

- [`sequence_count`](./sequence-count.md) -- count non-overlapping matches of the same pattern
- [`sequence_match_events`](./sequence-match-events.md) -- return the timestamps of each matched step
- [`sequence_next_node`](./sequence-next-node.md) -- find the next event value after a pattern match
