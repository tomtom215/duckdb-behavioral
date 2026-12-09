# sequence_next_node

Aggregate function that returns the value of the next event after a matched
sequential pattern. Implements ClickHouse's `sequenceNextNode` for flow analysis.

## Signature

```
sequence_next_node(direction VARCHAR, base VARCHAR, timestamp TIMESTAMP,
                   event_column VARCHAR, base_condition BOOLEAN,
                   event1 BOOLEAN [, event2 BOOLEAN, ...]) -> VARCHAR
```

**Parameters:**

| Parameter | Type | Description |
|---|---|---|
| `direction` | `VARCHAR` | `'forward'` or `'backward'` |
| `base` | `VARCHAR` | `'head'`, `'tail'`, `'first_match'`, or `'last_match'` |
| `timestamp` | `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `TIMESTAMPTZ_NS`, `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS` | Event timestamp (see [Timestamp types](#timestamp-types)) |
| `event_column` | `VARCHAR` | Value column (returned as result) |
| `base_condition` | `BOOLEAN` | Condition for the base/anchor event |
| `event1..eventN` | `BOOLEAN` | Sequential event conditions (1 to 32) |

**Returns:** `VARCHAR` (nullable) -- the value of the adjacent event after a
successful sequential match, or `NULL` if no match or no adjacent event exists.

## Direction

Controls which direction to scan for the next event:

| Direction | Behavior |
|---|---|
| `'forward'` | Match events earliest-to-latest, return the event **after** the last matched step |
| `'backward'` | Match events latest-to-earliest, return the event **before** the earliest matched step |

## Base

Selects the single anchor event the chain starts from:

| Base | Anchor | Valid with |
|---|---|---|
| `'head'` | The first event; it must satisfy `base_condition` | `forward` only |
| `'tail'` | The last event; it must satisfy `base_condition` | `backward` only |
| `'first_match'` | The first event satisfying `base_condition` and `event1` | both |
| `'last_match'` | The last event satisfying `base_condition` and `event1` | both |

If the chain does not match from that anchor, the result is `NULL`; other
anchors are not tried.

## Usage

```sql
-- What page do users visit after Home → Product?
SELECT user_id,
  sequence_next_node('forward', 'first_match', event_time, page,
    page = 'Home',        -- base_condition
    page = 'Home',        -- event1
    page = 'Product'      -- event2
  ) as next_page
FROM events
GROUP BY user_id;

-- What page did users come from before reaching Checkout?
SELECT user_id,
  sequence_next_node('backward', 'tail', event_time, page,
    page = 'Checkout',    -- base_condition
    page = 'Checkout'     -- event1
  ) as previous_page
FROM events
GROUP BY user_id;

-- Flow analysis: what happens after the first Home → Product → Cart sequence?
SELECT user_id,
  sequence_next_node('forward', 'first_match', event_time, page,
    page = 'Home',        -- base_condition
    page = 'Home',        -- event1
    page = 'Product',     -- event2
    page = 'Cart'         -- event3
  ) as next_after_cart
FROM events
GROUP BY user_id;
```

## Behavior

Follows ClickHouse's `sequenceNextNode` (differential testing against
ClickHouse 26.10.2.103 — and 26.9.8.3 — found no difference for events with
distinct `(timestamp, value)`):

1. Events are ordered by `(timestamp, value, base_condition, conditions)`.
   ClickHouse sorts by `(timestamp, value)` and keeps events tying on both in
   arrival order, so its result can change with row order; the extra keys
   make the order total here.
2. A **single anchor** is selected by `base`:
   - `head` / `tail`: the literal first/last event in sorted order, which must
     itself satisfy `base_condition` and `event1` — otherwise the result is `NULL`.
   - `first_match` / `last_match`: the first/last event satisfying both
     `base_condition` **and** `event1`.
3. The chain must match **consecutive** events: `eventK` (1-indexed) must hold
   at `anchor + (K - 1)` for `forward` or `anchor - (K - 1)` for `backward`
   (`event1` at the anchor itself, `event2` at `anchor ± 1`, etc.). Interleaved
   non-matching events break the chain, and a failed chain is **not** retried at
   other anchors.
4. On a full match, the value of the event immediately after (`forward`) or
   before (`backward`) the chain is returned; `NULL` when that position falls
   off either end.
5. Returns `NULL` if no anchor exists or the chain does not match.

## Differences from ClickHouse

| Aspect | ClickHouse | duckdb-behavioral |
|---|---|---|
| Syntax | `sequenceNextNode(direction, base)(ts, val, base_cond, ev1, ...)` | `sequence_next_node(direction, base, ts, val, base_cond, ev1, ...)` |
| Function name | camelCase | snake_case |
| Parameters | Two-level call syntax | Flat parameter list |
| Return type | `Nullable(String)` | `VARCHAR` (nullable) |
| Max event conditions | 64 | 32 (plus `base_condition`) |
| Experimental flag | Requires `enable_funnel_functions = 1` (formerly `allow_experimental_funnel_functions`) | Always available |

See [ClickHouse Compatibility](../internals/clickhouse-compatibility.md) for the
full parity matrix.

## Errors & NULL Handling

Invalid configuration or resource limits abort the query with a descriptive SQL
error instead of silently returning `NULL`:

- **Unknown direction** — expected `'forward'` or `'backward'` (truncated at 60 UTF-8 characters on long invalid strings).
- **Unknown base** — expected `'head'`, `'tail'`, `'first_match'`, or `'last_match'` (truncated at 60 UTF-8 characters).
- **`forward` with `tail`, `backward` with `head`** — the chain would start at
  an end of the sequence, so there is never an adjacent event (ClickHouse
  rejects these too).
- **Conflicting per-group config** — `direction` and `base` must agree across
  all non-`NULL` rows of a group (`... the direction argument must be the same for every row of a group`).
- **Coarse timestamp overflow** — finite `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS`
  values outside signed 64-bit microseconds.
- **Invalid UTF-8** — non-UTF-8 bytes in `direction`, `base`, or `event_column`.
- **4 GiB external value buffer limit** — `sequence_next_node: the values of one group exceed 4 GiB`.
- **Out of memory** — `sequence_next_node: out of memory while collecting events for one group`.

Direction and base names are case-insensitive and ignore surrounding whitespace.

**`NULL` and empty input:**

- Empty groups and all-`NULL`-timestamp groups return `NULL`.
- A `NULL` direction defaults to `'forward'` and a `NULL` base defaults to
  `'first_match'`, so `(NULL, 'tail')` raises the forbidden `forward`/`tail` error.
- Rows with a `NULL` timestamp do not record an event, **but** any non-`NULL`
  `direction` or `base` on those rows is still validated and recorded for the group.
- A `NULL` `event_column` value is kept as an event and can be returned as the
  next value; a `NULL` `base_condition` or event condition counts as `false`
  (ClickHouse skips any row with a `NULL` argument).

## Timestamp Types

`TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `DATE`, `TIMESTAMP_S`,
`TIMESTAMP_MS` (all DuckDB 1.3.2+ releases), and `TIMESTAMPTZ_NS` (DuckDB 2.0+,
probed dynamically at load time) are all accepted via native overloads:

- `TIMESTAMP` and `TIMESTAMPTZ` are read as microseconds since the epoch.
- `TIMESTAMP_NS` and `TIMESTAMPTZ_NS` are read as nanoseconds since the epoch,
  preserving exact sub-microsecond ordering.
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
| Update | O(1) amortized (inline for `<= 10 B` values; appends external bytes for `> 10 B` values) |
| Combine | O(m) where m = events (plus external value bytes for `> 10 B` values) in the other state |
| Finalize | O(1) when no event satisfies `base_condition AND event1` (`!has_anchor`); otherwise O(n) anchor scan and top-K selection under `(timestamp, value, base_condition, conditions)` (read-only zero-swap stack scan for `k <= 4`; in-place partition + `select_nth_unstable_by` + O(k log k) sort for `5 <= k <= 32`), plus O(k) chain check, where n = events, k = event conditions |
| Space | O(n) -- one 24-byte `StoredEvent` per event (`<= 10 B` strings inline), plus external value bytes only for `> 10 B` values |

Measured throughput is on the [Performance](../internals/performance.md) page.

Note: Unlike the other event-collecting functions, which store a 16-byte `Copy`
`Event`, `sequence_next_node` stores each event as a 24-byte `Copy`
`StoredEvent` that packs strings up to 10 UTF-8 bytes directly inline (zero
heap allocation, zero second-buffer DRAM miss during `update`, pure `memcpy`
during `combine`). Values longer than 10 bytes are appended back to back into
one byte buffer per state with adjacent equal values deduplicated and stored as
a `(start, len)` span in the record. The first two events live inline in
`SmallVec<[StoredEvent; 2]>` (`SequenceNextNodeState` = 96 B, `FfiState` =
104 B, with a zero-byte `has_anchor: bool` flag in trailing padding for O(1)
anchor-less rejection), so 1–2 event groups with short values make zero heap
allocations and leak nothing if DuckDB stops a grouped scan early (`LIMIT`).
First-spill growth jumps directly to 16 slots (384 B) with exact `+1` OOM
fallback, and running out of memory or exceeding 4 GiB of value bytes raises a
SQL error rather than aborting.

## See Also

- [`sequence_match`](./sequence-match.md) -- check whether a pattern matches (boolean)
- [`sequence_count`](./sequence-count.md) -- count non-overlapping matches of a pattern
- [`sequence_match_events`](./sequence-match-events.md) -- return the timestamps of each matched step
- [ClickHouse Compatibility](../internals/clickhouse-compatibility.md) -- full compatibility matrix
