# sequence_match_events

Aggregate function that returns the timestamps of each matched condition step
in a pattern. This is the diagnostic counterpart to `sequence_match`: instead
of returning a boolean, it returns the actual timestamps where each `(?N)` step
was satisfied.

## Signature

```
sequence_match_events(pattern VARCHAR, timestamp TIMESTAMP,
                      cond1 BOOLEAN, cond2 BOOLEAN [, ...]) -> TIMESTAMP[]
```

**Parameters:**

| Parameter | Type | Description |
|---|---|---|
| `pattern` | `VARCHAR` | Pattern string (same syntax as `sequence_match`) |
| `timestamp` | `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `TIMESTAMPTZ_NS`, `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS` | Event timestamp (see [Timestamp types](#timestamp-types)) |
| `cond1..condN` | `BOOLEAN` | Event conditions (2 to 32) |

**Returns:** `TIMESTAMP[]` (`TIMESTAMPTZ[]`, `TIMESTAMP_NS[]`, or `TIMESTAMPTZ_NS[]` matching the input timestamp type; `TIMESTAMP[]` for `DATE`, `TIMESTAMP_S`, and `TIMESTAMP_MS`) -- a list of timestamps corresponding to each
matched `(?N)` step in the pattern. If the full pattern does not match, it returns
the timestamps of the longest partial chain (see [Behavior](#behavior)). Returns
an empty list `[]` when no `(?N)` step is reached, on a `NULL` pattern, on empty
or all-`NULL`-timestamp groups, or on patterns containing no `(?N)` steps (such
as `'.*'` or `'.'`).

## Usage

```sql
-- Get the timestamps where view and purchase occurred
SELECT user_id,
  sequence_match_events('(?1).*(?2)', event_time,
    event_type = 'view',
    event_type = 'purchase'
  ) as match_timestamps
FROM events
GROUP BY user_id;
-- Returns e.g. [2024-01-01 10:00:00, 2024-01-01 11:30:00]
```

## Behavior

1. Events are sorted by `(timestamp, conditions)`.
2. The pattern is compiled and matched with the same engine as
   [`sequence_match`](./sequence-match.md).
3. If the full pattern matches, the timestamps of the `(?N)` steps of the
   first match are returned: the match starting at the earliest event, with
   `.*` matching as few events as possible.
4. If the full pattern never matches, the timestamps of the **longest partial
   chain** are returned — the chain reaching the furthest `(?N)` step, the
   earliest-starting one if several do. This matches ClickHouse's
   `sequenceMatchEvents` behavior ("timestamps for the longest chain of
   events matched the pattern"). Returns `[]` when no `(?N)` step is reached,
   when the pattern has no `(?N)` steps, or on empty / `NULL`-pattern /
   all-`NULL`-timestamp groups.

The returned list contains one timestamp per matched `(?N)` step. Wildcard
steps (`.` and `.*`) and time constraint steps do not contribute timestamps
to the output.

### Example

Given events for a user with pattern `(?1).*(?2)`:

| event_time | cond1 (view) | cond2 (purchase) |
|---|---|---|
| 10:00 | true | false |
| 10:15 | false | false |
| 10:30 | false | true |

Result: `[10:00, 10:30]`

The timestamp of the `(?1)` match (10:00) and the `(?2)` match (10:30). Note
that the 10:15 row satisfies neither condition and is dropped before matching
(see [`sequence_match`: Which events count](./sequence-match.md#which-events-count)).

## Pattern Syntax

Uses the same pattern syntax as [`sequence_match`](./sequence-match.md). Refer
to that page for the full syntax reference.

## Errors & NULL Handling

A malformed pattern aborts the query with the parser's position-annotated
message instead of silently returning `[]`:

```text
sequence_match_events: invalid sequence pattern '(?1)(?': pattern error at position 6: ...
```

Shares all validation rules with
[`sequence_match`](./sequence-match.md#errors--null-handling) (empty patterns,
out-of-range conditions, leading time constraints, `> i64::MAX` thresholds,
1,024-step / 64 KiB caps, conflicting per-group patterns, coarse timestamp
overflow, invalid UTF-8, OOM, plus the `2^28`-element chunk list output limit).

**`NULL` and empty input:**

- A group with no rows, only `NULL`-timestamp rows, or no non-`NULL` pattern
  returns an empty list `[]` (unlike `sequence_match` and `sequence_count`,
  which return `NULL`).
- Non-`NULL` patterns on `NULL`-timestamp rows are still validated and recorded
  for the group; `NULL` boolean conditions count as `false`.

## Timestamp Types

`TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `DATE`, `TIMESTAMP_S`,
`TIMESTAMP_MS` (all DuckDB 1.3.2+ releases), and `TIMESTAMPTZ_NS` (DuckDB 2.0+,
probed dynamically at load time) are all accepted via native overloads:

- `TIMESTAMP` and `TIMESTAMPTZ` are read as microseconds since the epoch and
  return `TIMESTAMP[]` and `TIMESTAMPTZ[]`, respectively.
- `TIMESTAMP_NS` and `TIMESTAMPTZ_NS` are read as nanoseconds since the epoch,
  preserving exact sub-microsecond precision and nanosecond-accurate `(?t)`
  whole-second boundaries, returning `TIMESTAMP_NS[]` and `TIMESTAMPTZ_NS[]`.
- `DATE`, `TIMESTAMP_S`, and `TIMESTAMP_MS` are registered natively (avoiding
  DuckDB's implicit-cast preference for `TIMESTAMP_NS`), convert losslessly to
  `i64` microseconds internally (preserving `±infinity` and the full
  `±290,000`-year range; finite overflow raises a SQL error), and return
  `TIMESTAMP[]` for backward compatibility.
- For `TIMESTAMPTZ` and `TIMESTAMPTZ_NS`, timestamps represent UTC instants
  independent of the session time zone (casting to naive `TIMESTAMP` instead
  converts to local time, which can reorder events around a daylight-saving
  change).

## Implementation

For wildcard-separated patterns such as `(?1).*(?2).*(?3)`, a single scan
takes the earliest event for each condition in turn and stops at the first
full match; for adjacent-condition patterns up to 1,024 steps, bit-parallel
Shift-And finds the first full match (or earliest longest partial prefix) in a
single pass. Other patterns run the lightweight forward reachability pass first
and only allocate multi-level feasibility bitsets for the steps actually
reached, using monotonic two-pointer gate cursors in O(s · n) worst-case time.

| Operation | Complexity |
|---|---|
| Update | O(1) amortized (read-only on non-matching rows; lock-free `u16` pattern interning) |
| Combine | O(m) where m = stored events in other state |
| Finalize | O(1) when first `(?N)` never fires; otherwise O(n log n) sort (O(n) if presorted), then O(n) for wildcard-separated patterns and O(n · ceil(k / 64)) Shift-And for adjacent conditions, or O(s · n) worst-case with a single reused `Vec<i64>` output buffer |
| Space | O(n) stored matching events (`SequenceState` = 72 B, inline `FfiState` = 80 B for `<= 2` events) + O(n · s) bits + O(n) `i32` scratch during general-matcher finalize |

Measured throughput is on the [Performance](../internals/performance.md) page.

When a pattern matches, the timestamps are those of the events that matched.
ClickHouse's `sequenceMatchEvents` can instead report an earlier attempt that
matched every step but then failed a later time constraint; see
[ClickHouse Compatibility](../internals/clickhouse-compatibility.md#known-semantic-differences).

## See Also

- [`sequence_match`](./sequence-match.md) -- check whether the pattern matches (boolean)
- [`sequence_count`](./sequence-count.md) -- count non-overlapping matches of the same pattern
- [`window_funnel_events`](./window-funnel-events.md) -- matched step timestamps for conversion funnels
- [`sequence_next_node`](./sequence-next-node.md) -- find the next event value after a pattern match
