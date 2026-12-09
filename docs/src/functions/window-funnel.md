# window_funnel

Aggregate function for conversion funnel analysis. Searches for the longest chain
of sequential conditions within a time window. Returns the maximum funnel step
reached.

## Signature

```
window_funnel(window INTERVAL, timestamp TIMESTAMP,
              cond1 BOOLEAN [, cond2 BOOLEAN, ...]) -> INTEGER

window_funnel(window INTERVAL, mode VARCHAR, timestamp TIMESTAMP,
              cond1 BOOLEAN [, cond2 BOOLEAN, ...]) -> INTEGER
```

**Parameters:**

| Parameter | Type | Description |
|---|---|---|
| `window` | `INTERVAL` | Maximum time window from the first step |
| `mode` | `VARCHAR` | Optional comma-separated mode string |
| `timestamp` | `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `TIMESTAMPTZ_NS`, `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS` | Event timestamp (see [Timestamp types](#timestamp-types)) |
| `cond1..condN` | `BOOLEAN` | Funnel step conditions (1 to 32) |

**Returns:** `INTEGER` -- the number of matched funnel steps (0 to N). A return
value of 0 means the entry condition was never satisfied.

## Usage

### Default Mode

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'checkout',
    event_type = 'purchase'
  ) as furthest_step
FROM events
GROUP BY user_id;
```

### With Mode String

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', 'strict_increase, strict_once',
    event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'purchase'
  ) as furthest_step
FROM events
GROUP BY user_id;
```

## Behavior

`window_funnel` follows ClickHouse's `windowFunnel`:

1. Each event contributes one entry per condition it satisfies, and entries
   are visited in `(timestamp, condition)` order.
2. An entry for `cond1` starts a chain. An entry for `condK` extends a chain
   that has reached step `K - 1`, provided it is within `window` of that
   chain's **entry** event.
3. The result is the highest step any chain reached.

Because every satisfied condition is an entry, one event can fill several
steps, including the entry step: an event satisfying `cond1` and `cond2`
reaches step 2 on its own (`strict_once` and `strict_increase` prevent this).
A gap exactly equal to `window` is inside the window.

### Example

Given events for a user with a 1-hour window and 3-step funnel:

| event_time | page_view | add_to_cart | purchase |
|---|---|---|---|
| 10:00 | true | false | false |
| 10:20 | false | true | false |
| 11:30 | false | false | true |

Result: `2`

- Step 1 matched at 10:00 (page_view).
- Step 2 matched at 10:20 (add_to_cart, within 1 hour of 10:00).
- Step 3 at 11:30 is outside the 1-hour window from the entry at 10:00.

### Determinism

Events sort by `(timestamp, conditions)` before the scan, so results are
deterministic regardless of thread count, physical row order, or the order in
which DuckDB's parallel aggregation combines partial states, including
same-timestamp event bursts. (ClickHouse orders same-timestamp rows by arrival
under `strict_once`; see
[ClickHouse Compatibility](../internals/clickhouse-compatibility.md#known-semantic-differences).)

## Modes

Multiple modes combine in a single comma-separated `VARCHAR` parameter (unlike
ClickHouse, which passes each mode as a separate string argument). Mode names
are case-insensitive, and surrounding whitespace is ignored.

| Mode | Description |
|---|---|
| `strict_deduplication` | A condition firing again for a step already reached stops the scan; the result is the step reached so far. `'strict'` is accepted as an alias (ClickHouse 26.9 / 26.10 rejects `'strict'`). |
| `strict_order` | Once a chain has been entered, an event matching no condition, or a step arriving before its predecessor has been reached, stops the scan. A repeated entry or step does not. |
| `strict_increase` | Each step must be strictly later than the step before it, so one event cannot fill two steps. |
| `strict_once` | An event fills at most one step of a chain. |
| `allow_reentry` | Requires `strict_order`. A step arriving before its predecessor is skipped instead of stopping the scan. |
| `timestamp_dedup` | _Extension mode._ Same as `strict_increase`. |

Under `strict_increase` this implementation keeps a valid chain that
ClickHouse loses (events `c1@0, c1@1, c2@1` give 2 here, 1 in ClickHouse); see
[ClickHouse Compatibility](../internals/clickhouse-compatibility.md#known-semantic-differences).

### Mode Combinations

Modes can be combined freely:

```sql
-- Require strictly increasing timestamps and one step per event
window_funnel(INTERVAL '1 hour', 'strict_increase, strict_once',
  ts, cond1, cond2, cond3)

-- Strict order, skipping steps that arrive too early
window_funnel(INTERVAL '1 hour', 'strict_order, allow_reentry',
  ts, cond1, cond2, cond3)
```

## Errors & NULL Handling

Invalid configuration aborts the query with a descriptive SQL error instead of
silently producing wrong results:

- **Unknown mode string** — `window_funnel: unknown mode 'strict_typo'; valid
  modes are 'strict', 'strict_deduplication', 'strict_order',
  'strict_increase', 'strict_once', 'allow_reentry', 'timestamp_dedup'
  (comma-separated for combinations)` (long invalid values are truncated at 60
  UTF-8 characters).
- **Month-based window** — month intervals are ambiguous (28–31 days); use
  day/hour/minute/second units (e.g. `INTERVAL '30 days'`).
- **Negative window** — the window must be non-negative (reports the offending
  span, e.g. `got INTERVAL -3600 seconds`).
- **Interval overflow** — `window_funnel: invalid INTERVAL window: the total must fit in signed 64-bit microseconds`.
- **`allow_reentry` without `strict_order`** — `window_funnel: mode
  'allow_reentry' requires 'strict_order' (e.g. 'strict_order, allow_reentry')`.
- **Conflicting per-group config** — `window` and `mode` must agree across all
  non-`NULL` rows of a group (`... the window argument must be the same for every row of a group`). Note that an empty mode string `''` explicitly selects `'default'` (and conflicts with non-default modes), and `'strict_increase'` vs `'timestamp_dedup'` occupy distinct mode bits.
- **Coarse timestamp overflow** — finite `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS`
  values outside signed 64-bit microseconds raise a range error.
- **Out of memory** — allocation failure raises `window_funnel: out of memory while collecting events for one group` instead of aborting the process.

**`NULL` and empty input:**

- Empty groups, all-`NULL`-timestamp groups, and all-`NULL`-window groups return `0`.
- Rows with a `NULL` timestamp or `NULL` window do not record an event, **but**
  any non-`NULL` `window` or `mode` on those rows is still validated and
  recorded for the group.
- `NULL` boolean conditions count as `false`. A `NULL` mode means no mode
  constraint on that row.

## Timestamp Types

`TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `DATE`, `TIMESTAMP_S`,
`TIMESTAMP_MS` (all DuckDB 1.3.2+ releases), and `TIMESTAMPTZ_NS` (DuckDB 2.0+,
probed dynamically at load time) are all accepted via native overloads:

- `TIMESTAMP` and `TIMESTAMPTZ` are read as microseconds since the epoch.
- `TIMESTAMP_NS` and `TIMESTAMPTZ_NS` are read as nanoseconds since the epoch,
  preserving exact sub-microsecond precision (e.g., two events 399 ns apart are
  strictly increasing under `strict_increase`, and `INTERVAL` windows scale from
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

`WindowFunnelState` (64 B, inline `FfiState` = 72 B) stores the first 2 matching
events inline in `SmallVec<[Event; 2]>` (dropping conditionless rows except
under `strict_order` or before a mode is observed) and tracks a zero-byte
`seen_conditions: u32` bitmask in trailing padding. During finalize, groups with
`max_possible <= 1` return `0` or `1` in O(1) without sorting; otherwise an O(n)
presorted check skips `pdqsort` when events arrive in `(timestamp, conditions)`
order, and a specialized `Scan<NoPath, N>` (`N ∈ {4, 8, 16, 32}`) tracks the
latest-entry chain per step (with bounded Kuhn bipartite matching and
non-candidate span collapse for `strict_once` same-timestamp bursts).

| Operation | Complexity |
|---|---|
| Update | O(1) amortized (read-only on non-matching rows) |
| Combine | O(m) where m = stored events in other state |
| Finalize | O(1) when `max_possible <= 1`; otherwise O(n log n) sort (O(n) if presorted) + O(n · k) scan (+ bounded O(k²) matching per same-timestamp group under `strict_once`) |
| Space | O(n) stored matching events (72 B inline `FfiState` for `<= 2` events) |

Measured throughput is on the [Performance](../internals/performance.md) page.

## See Also

- [`window_funnel_events`](./window-funnel-events.md) -- matched step timestamps of the winning funnel chain
- [`sequence_match`](./sequence-match.md) -- pattern matching for more flexible event sequences
- [`sequence_count`](./sequence-count.md) -- count non-overlapping pattern occurrences
- [`sequence_next_node`](./sequence-next-node.md) -- find what happens after a matched pattern
- [ClickHouse Compatibility](../internals/clickhouse-compatibility.md) -- full compatibility matrix including all mode mappings
