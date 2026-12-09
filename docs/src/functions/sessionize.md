# sessionize

Window function that assigns monotonically increasing session IDs. A new session
begins when the gap between consecutive events exceeds a configurable threshold.

## Signature

```
sessionize(timestamp TIMESTAMP, gap INTERVAL) -> BIGINT
```

**Parameters:**

| Parameter | Type | Description |
|---|---|---|
| `timestamp` | `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `TIMESTAMPTZ_NS`, `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS` | Event timestamp (see [Timestamp types](#timestamp-types)) |
| `gap` | `INTERVAL` | Maximum allowed inactivity gap between events in the same session |

**Returns:** `BIGINT` -- the session ID (1-indexed, monotonically increasing within each partition).

## Usage

`sessionize` is an aggregate designed to be used as a window function with
`OVER (PARTITION BY ... ORDER BY timestamp)`. Order the window by the
timestamp, ascending, and keep the default frame (or any frame ending at
`CURRENT ROW`): the ID counts sessions from the start of the frame, so a frame
that starts at `UNBOUNDED PRECEDING` gives IDs that are stable across the
partition. A descending order, or an order by another column, is an error
(`sessionize: rows must arrive in ascending timestamp order`); it used to
return a session per row without a word. On DuckDB before 2.0.0 do not use `OVER ()`, a
`BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING` frame, or a window with
only a `PARTITION BY`: DuckDB crashes on those for every C API aggregate
([FAQ](../faq.md#which-query-shapes-crash-duckdb)). Without `OVER` it is an
ordinary aggregate whose rows DuckDB does not order and whose per-thread states
it merges in any order: a run is either correct or fails with the
ascending-order error, depending on thread scheduling (it used to return a
different count per run). Use the window form.

```sql
SELECT user_id, event_time,
  sessionize(event_time, INTERVAL '30 minutes') OVER (
    PARTITION BY user_id ORDER BY event_time
  ) as session_id
FROM events;
```

## Behavior

- The first event in each partition is assigned session ID 1.
- Each subsequent event is compared to the previous event's timestamp.
- If the gap exceeds the threshold, the session ID increments.
- A gap exactly equal to the threshold does **not** start a new session; the gap
  must strictly exceed the threshold.
- The threshold may differ per row: each row is compared with its own gap.
- Gaps touching DuckDB's `±infinity` timestamp sentinels (`i64::MIN + 1` /
  `i64::MAX` ticks in microseconds or nanoseconds) are computed in unsigned
  64-bit arithmetic without signed wrap-around (`infinity - infinity = 0`,
  finite-to-`±infinity` uses the sentinel tick distance, and huge `INTERVAL`
  gaps saturate cleanly when scaled to nanoseconds).
- A row whose timestamp is below the previous row's in the same window raises
  an error; order ascending. Equal timestamps are fine.

### Example

Given events for a single user with a 30-minute threshold:

| event_time | session_id | Reason |
|---|---|---|
| 10:00 | 1 | First event |
| 10:15 | 1 | 15 min gap (within threshold) |
| 10:25 | 1 | 10 min gap (within threshold) |
| 11:30 | 2 | 65 min gap (exceeds threshold) |
| 11:45 | 2 | 15 min gap (within threshold) |
| 13:00 | 3 | 75 min gap (exceeds threshold) |

## Errors

Invalid gap intervals abort the query with a descriptive SQL error instead of
silently sessionizing with a zero threshold:

- **Month-based gap** — month intervals are ambiguous (28-31 days); use
  day/hour/minute/second units (e.g. `INTERVAL '30 minutes'`)
- **Negative gap** — the gap must be non-negative

With a frame ending at the current row (the default), a `NULL` timestamp or a
`NULL` gap produces a `NULL` session ID for that row (without advancing or
corrupting the session chain for subsequent non-`NULL` rows). The rule follows
the frame's last row, so with a frame that ends elsewhere it applies to that
row instead: over `ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING`
with `NULL` rows sorted last (`NULLS LAST`) every row of the partition is
`NULL`, and sorted first every row gets the last session's ID. Keep `NULL`
timestamps and gaps out of such windows (`WHERE ts IS NOT NULL`). Non-`NULL`
gaps on `NULL`-timestamp rows are still validated (month-based or negative gaps
raise an error).


### Timestamp types

`TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `DATE`, `TIMESTAMP_S`,
`TIMESTAMP_MS` (all DuckDB 1.3.2+ releases), and `TIMESTAMPTZ_NS` (DuckDB 2.0+,
probed dynamically at load time) are all accepted via native overloads:

- `TIMESTAMP` and `TIMESTAMPTZ` are read as microseconds since the epoch.
- `TIMESTAMP_NS` and `TIMESTAMPTZ_NS` are read as nanoseconds since the epoch,
  preserving exact sub-microsecond precision (`INTERVAL` gaps are scaled from
  microseconds to nanoseconds with saturating `u64` arithmetic).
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

The state tracks the first timestamp, last timestamp, and the number of session
boundaries (gaps exceeding the threshold). The `combine` operation is O(1),
which enables efficient evaluation via DuckDB's segment tree windowing machinery.

| Operation | Complexity |
|---|---|
| Update | O(1) |
| Combine | O(1) |
| Finalize | O(1) |
| Space | O(1) per partition segment |

Measured throughput is on the [Performance](../internals/performance.md) page.

## See Also

- [`retention`](./retention.md) -- cohort retention analysis using boolean conditions
- [`window_funnel`](./window-funnel.md) -- conversion funnel step tracking within time windows
