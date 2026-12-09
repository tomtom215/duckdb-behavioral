# window_funnel_events

Aggregate function returning the timestamps of the best conversion funnel
chain. Companion to [`window_funnel`](./window-funnel.md): where
`window_funnel` tells you *how far* users got, `window_funnel_events` tells
you *when* each step happened — invaluable for debugging funnels and
computing step-to-step latencies.

## Signature

```
window_funnel_events(window INTERVAL, timestamp TIMESTAMP,
                     cond1 BOOLEAN [, cond2 BOOLEAN, ...]) -> TIMESTAMP[]

window_funnel_events(window INTERVAL, mode VARCHAR, timestamp TIMESTAMP,
                     cond1 BOOLEAN [, cond2 BOOLEAN, ...]) -> TIMESTAMP[]
```

**Parameters:**

| Parameter | Type | Description |
|---|---|---|
| `window` | `INTERVAL` | Maximum time window from the first step |
| `mode` | `VARCHAR` | Optional comma-separated mode string |
| `timestamp` | `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `TIMESTAMPTZ_NS`, `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS` | Event timestamp (see [Timestamp types](#timestamp-types)) |
| `cond1..condN` | `BOOLEAN` | Funnel step conditions (1 to 32) |

**Returns:** `TIMESTAMP[]` (`TIMESTAMPTZ[]`, `TIMESTAMP_NS[]`, or `TIMESTAMPTZ_NS[]` matching the input timestamp type; `TIMESTAMP[]` for `DATE`, `TIMESTAMP_S`, and `TIMESTAMP_MS`) -- one timestamp per matched funnel step, in match
order. The list length always equals `window_funnel`'s return value for the
same arguments. Empty list when the entry condition never matched.

## Usage

```sql
SELECT user_id,
  window_funnel_events(INTERVAL '1 hour', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'purchase'
  ) as funnel_chain
FROM events
GROUP BY user_id;
```

### Step-to-Step Latency

```sql
WITH chains AS (
  SELECT user_id,
    window_funnel_events(INTERVAL '1 hour', event_time,
      event_type = 'page_view',
      event_type = 'add_to_cart',
      event_type = 'purchase'
    ) as chain
  FROM events
  GROUP BY user_id
)
SELECT user_id,
  chain[2] - chain[1] AS view_to_cart,
  chain[3] - chain[2] AS cart_to_purchase
FROM chains
WHERE len(chain) = 3;
```

## Behavior

- Same scan as `window_funnel` (ClickHouse's `windowFunnel` algorithm), all
  [modes](./window-funnel.md#modes) supported.
- Returns the chain that reached the most steps. When the funnel completes,
  the scan stops at the first event that completes it; of the chains that
  event completes, the one with the latest entry is returned. When it does
  not complete, the chain with the latest entry among those reaching the
  most steps is returned (on a tie, the one completed last). For example, with
  `c1` at 0 s and 2 s and `c2` at 1 s and 3 s, a two-step funnel returns
  `[0 s, 1 s]`; adding a third step that never matches returns `[2 s, 3 s]`.
- An event that fills several steps contributes its timestamp once per step,
  so the list length always equals the step count.

### Determinism

Events sort by `(timestamp, conditions)` before the scan, so the returned chain
is deterministic regardless of thread count, physical row order, or parallel
combine order, including same-timestamp bursts.

## Errors & NULL Handling

Shares `window_funnel`'s full validation (see [`window_funnel` Errors](./window-funnel.md#errors--null-handling)):
unknown modes, month-based/negative/overflowing windows, `allow_reentry` without
`strict_order`, conflicting per-group `window` or `mode`, coarse timestamp
overflow, OOM (`window_funnel_events: out of memory while collecting events for one group`),
and the `2^28`-element chunk list output limit all raise descriptive SQL errors.

- Empty groups, all-`NULL`-timestamp groups, and all-`NULL`-window groups return `[]`.
- Non-`NULL` `window` or `mode` arguments on `NULL`-timestamp / `NULL`-window
  rows are still validated and recorded for the group.
- `NULL` boolean conditions count as `false`.

## Timestamp Types

`TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `DATE`, `TIMESTAMP_S`,
`TIMESTAMP_MS` (all DuckDB 1.3.2+ releases), and `TIMESTAMPTZ_NS` (DuckDB 2.0+,
probed dynamically at load time) are all accepted via native overloads:

- `TIMESTAMP` and `TIMESTAMPTZ` are read as microseconds since the epoch and
  return `TIMESTAMP[]` and `TIMESTAMPTZ[]`, respectively.
- `TIMESTAMP_NS` and `TIMESTAMPTZ_NS` are read as nanoseconds since the epoch,
  preserving exact sub-microsecond precision and returning `TIMESTAMP_NS[]` and
  `TIMESTAMPTZ_NS[]`.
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

Shares `WindowFunnelState` (64 B, inline `FfiState` = 72 B) and the core Rust
`update_impl` / `combine_impl` helpers with `window_funnel` (registering its own
FFI callbacks so SQL errors carry the `window_funnel_events:` prefix). The scan
is generic over `PathStore` and specialized over `StepPath<N>` (`N ∈ {4, 8, 16, 32}`)
so 1–4 step funnels allocate only 320 B on the stack, reusing one `Vec<i64>`
output buffer across groups in finalize.

| Operation | Complexity |
|---|---|
| Update | O(1) amortized (read-only on non-matching rows) |
| Combine | O(m) where m = stored events in other state |
| Finalize | O(1) when entry never fires (or single 1-step event); otherwise O(n log n) sort (O(n) if presorted) + O(n · k) scan (+ bounded O(k²) matching per same-timestamp group under `strict_once`) |
| Space | O(n) stored matching events (72 B inline `FfiState` for `<= 2` events) |

Measured throughput is on the [Performance](../internals/performance.md) page.

This function is an extension beyond ClickHouse: `windowFunnel` has no
timestamp-returning companion there.

## See Also

- [`window_funnel`](./window-funnel.md) -- step counts and mode semantics
- [`sequence_match_events`](./sequence-match-events.md) -- matched timestamps for sequence patterns
