# sequence_count

Aggregate function that counts the number of non-overlapping occurrences of a
pattern in the event stream.

## Signature

```
sequence_count(pattern VARCHAR, timestamp TIMESTAMP,
               cond1 BOOLEAN, cond2 BOOLEAN [, ...]) -> BIGINT
```

**Parameters:**

| Parameter | Type | Description |
|---|---|---|
| `pattern` | `VARCHAR` | Pattern string (same syntax as `sequence_match`) |
| `timestamp` | `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `TIMESTAMPTZ_NS`, `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS` | Event timestamp (see [Timestamp types](#timestamp-types)) |
| `cond1..condN` | `BOOLEAN` | Event conditions (2 to 32) |

**Returns:** `BIGINT` (nullable) -- the number of non-overlapping matches of the
pattern in the event stream, or `NULL` for an empty group, an all-`NULL`-timestamp
group, or a group with no non-`NULL` pattern.

## Usage

```sql
-- Count how many times a user viewed then purchased
SELECT user_id,
  sequence_count('(?1)(?2)', event_time,
    event_type = 'view',
    event_type = 'purchase'
  ) as conversion_count
FROM events
GROUP BY user_id;
```

## Behavior

1. Only rows matching at least one condition are stored (see
   [`sequence_match`: Which events count](./sequence-match.md#which-events-count)),
   and stored events sort deterministically by `(timestamp, conditions)`.
2. The pattern is compiled and matched with the same engine as
   [`sequence_match`](./sequence-match.md).
3. Each time the pattern matches, the count increments and the search resumes
   where the match ended: after the last matched event or, when the pattern
   ends with a time constraint, at the event that satisfied it.
4. Matches are non-overlapping: once a set of events is consumed by a match,
   those events cannot participate in another match. A match that consumes no
   events (only a pattern made of `.*` alone) still advances one event, as in
   ClickHouse, so `sequence_count('.*', ...)` counts one match per **stored**
   event (returning `0` when all rows in a valid group have all-false conditions).

### Example

Given events for a user with pattern `(?1)(?2)`:

| event_time | cond1 (view) | cond2 (purchase) |
|---|---|---|
| 10:00 | true | false |
| 10:10 | false | true |
| 10:20 | true | false |
| 10:30 | false | true |
| 10:40 | true | false |

Result: `2`

- First match: events at 10:00 and 10:10.
- Second match: events at 10:20 and 10:30.
- The event at 10:40 has no subsequent `cond2` event.

## Pattern Syntax

Uses the same pattern syntax as [`sequence_match`](./sequence-match.md). Refer
to that page for the full syntax reference.

## Errors & NULL Handling

A malformed pattern aborts the query with the parser's position-annotated
message instead of silently returning `NULL`:

```text
sequence_count: invalid sequence pattern '(?1)(?': pattern error at position 6: ...
```

Shares all validation rules with
[`sequence_match`](./sequence-match.md#errors--null-handling) (empty patterns,
out-of-range conditions, leading time constraints, `> i64::MAX` thresholds,
1,024-step / 64 KiB caps, conflicting per-group patterns, coarse timestamp
overflow, invalid UTF-8, and OOM).

**`NULL` and empty input:**

- A group with no rows, only `NULL`-timestamp rows, or no non-`NULL` pattern
  returns `NULL`.
- Rows with a `NULL` pattern still contribute their events if another row in
  the group supplies a valid pattern; non-`NULL` patterns on `NULL`-timestamp
  rows are still validated and recorded.
- `NULL` boolean conditions count as `false`.

## Timestamp Types

`TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `DATE`, `TIMESTAMP_S`,
`TIMESTAMP_MS` (all DuckDB 1.3.2+ releases), and `TIMESTAMPTZ_NS` (DuckDB 2.0+,
probed dynamically at load time) are all accepted via native overloads:

- `TIMESTAMP` and `TIMESTAMPTZ` are read as microseconds since the epoch.
- `TIMESTAMP_NS` and `TIMESTAMPTZ_NS` are read as nanoseconds since the epoch,
  preserving exact sub-microsecond ordering and nanosecond-accurate `(?t)`
  whole-second boundaries.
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
| Finalize | As [`sequence_match`](./sequence-match.md#implementation) (no backtracking iteration cap; handles 10M-event single groups cleanly) |
| Space | O(n) stored matching events (`SequenceState` = 72 B, inline `FfiState` = 80 B for `<= 2` events) + O(n · s) bits + O(n) `i32` scratch during general-matcher finalize |

Measured throughput is on the [Performance](../internals/performance.md) page.

## See Also

- [`sequence_match`](./sequence-match.md) -- check whether the pattern matches (boolean)
- [`sequence_match_events`](./sequence-match-events.md) -- return the timestamps of each matched step
- [`sequence_next_node`](./sequence-next-node.md) -- find the next event value after a pattern match
