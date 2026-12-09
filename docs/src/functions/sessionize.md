# sessionize

Aggregate function designed to be used as a window function (`OVER (PARTITION BY ... ORDER BY ts)`) that assigns monotonically increasing session IDs. A new session begins when the gap between consecutive events exceeds a configurable threshold.

## Signature

```
sessionize(timestamp TIMESTAMP, gap INTERVAL) -> BIGINT
```

**Parameters:**

| Parameter | Type | Description |
|---|---|---|
| `timestamp` | `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `TIMESTAMPTZ_NS`, `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS` | Event timestamp (see [Timestamp types](#timestamp-types)) |
| `gap` | `INTERVAL` | Maximum allowed inactivity gap between events in the same session |

**Returns:** `BIGINT` (nullable) -- the session ID (1-indexed, monotonically increasing within each partition), or `NULL` for empty input, a `NULL` timestamp, or a `NULL` gap.

## Usage

`sessionize` is an aggregate designed to be used as a window function with
`OVER (PARTITION BY ... ORDER BY timestamp)`. Order the window by the
timestamp, ascending, and keep the default frame (or any frame ending at
`CURRENT ROW`): the ID counts sessions from the start of the frame, so a frame
that starts at `UNBOUNDED PRECEDING` gives IDs that are stable across the
partition.

- **Descending or non-timestamp order:** Raises
  `sessionize: rows must arrive in ascending timestamp order (got a timestamp earlier than the previous row); use OVER ([PARTITION BY ...] ORDER BY <timestamp_col> ASC)`.
- **Plain `GROUP BY` without `OVER`:** DuckDB does not order rows or segment
  combines for plain aggregates, so out-of-order parallel combines raise
  `sessionize: segments must be combined in ascending timestamp order; sessionize is a window function and cannot be used as a plain GROUP BY aggregate — use OVER ([PARTITION BY ...] ORDER BY <timestamp_col> ASC)`. Always use the window form.
- **Pre-2.0 DuckDB (`duckdb/duckdb#26109`):** Fixed in DuckDB 2.0.0+. On DuckDB
  before 2.0.0, avoid `OVER ()` and `BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING`
  frames (and on 1.3.2–1.4.5, also avoid `OVER (PARTITION BY ...)` without
  `ORDER BY`); see [FAQ](../faq.md#which-query-shapes-crash-duckdb).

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

## Errors & NULL Handling

Invalid inputs abort the query with a descriptive SQL error instead of silently
sessionizing with a zero threshold:

- **Month-based gap** — month intervals are ambiguous (28–31 days); use
  day/hour/minute/second units (e.g. `INTERVAL '30 minutes'`).
- **Negative gap** — the gap must be non-negative (reports the offending span,
  e.g. `got INTERVAL -1800 seconds`).
- **Interval overflow** — `sessionize: invalid INTERVAL gap: the total must fit in signed 64-bit microseconds`.
- **Out-of-order timestamps / plain `GROUP BY`** — raises the ascending-order
  update or combine error with an actionable `OVER (... ORDER BY <ts> ASC)` hint.
- **Coarse timestamp overflow** — finite `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS`
  values outside signed 64-bit microseconds raise a range error (even on
  `NULL`-gap rows).

**`NULL` and empty input:**

- Empty input (zero rows) returns `NULL`.
- With a frame ending at the current row (the default), a `NULL` timestamp or a
  `NULL` gap produces a `NULL` session ID for that row without advancing or
  corrupting the session chain for subsequent non-`NULL` rows.
- The rule follows the frame's last row, so with a frame that ends elsewhere
  (such as `ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING`) filter
  `NULL` timestamps and gaps out (`WHERE ts IS NOT NULL`).
- Non-`NULL` gaps on `NULL`-timestamp rows are still validated (month-based,
  negative, or overflowing gaps raise an error).

## Timestamp Types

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

`SessionizeBoundaryState` (48 B `Copy`, inline `FfiState` = 56 B — fits in a
single 64-byte cache line with zero heap allocations) tracks the first and last
valid timestamps, threshold metadata, boundary count, and a `has_rows` monoid
identity flag. The `combine` operation is O(1) and associative, enabling
efficient evaluation via DuckDB's `WindowSegmentTree`.

| Operation | Complexity |
|---|---|
| Update | O(1) |
| Combine | O(1) |
| Finalize | O(1) |
| Space | O(1) -- 56 B inline `FfiState` per partition segment (zero heap allocations) |

Measured throughput is on the [Performance](../internals/performance.md) page.

## See Also

- [`retention`](./retention.md) -- cohort retention analysis using boolean conditions
- [`window_funnel`](./window-funnel.md) -- conversion funnel step tracking within time windows
