# Quick Reference

One-page cheat sheet for all nine `duckdb-behavioral` functions, modes,
pattern syntax, timestamp types, NULL handling, and limits.

---

## Installation

```sql
INSTALL behavioral FROM community;
LOAD behavioral;
```

---

## Functions at a Glance

### [`sessionize`](./functions/sessionize.md) — Session IDs from inactivity gaps

```sql
sessionize(timestamp_col, INTERVAL 'gap') OVER (
  PARTITION BY user_id ORDER BY timestamp_col
) → BIGINT (nullable)
```

**Key facts:** Aggregate designed for `OVER (... ORDER BY ... ASC)`, returning
1-indexed session IDs per row. Out-of-order inputs (such as `ORDER BY ts DESC`
or an unordered plain `GROUP BY` whose thread chunks arrive out of order) raise
an error. On DuckDB before 2.0.0, never use `OVER ()`,
`BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING`, or (before 1.5.0)
`OVER (PARTITION BY ...)` without `ORDER BY`
([duckdb/duckdb#26109](https://github.com/duckdb/duckdb/issues/26109);
[affected releases](./faq.md#which-query-shapes-crash-duckdb)).

---

### [`retention`](./functions/retention.md) — Cohort retention analysis

```sql
retention(cond1, cond2, ..., condN) → BOOLEAN[]
```

**Key facts:** Aggregate returning a 1-indexed `BOOLEAN[]` where `result[1]` is
whether `cond1` matched at least once in the group, and `result[i]` is whether
**both** `cond1` AND `cond[i]` matched somewhere in the group. Supports 2–32
conditions. Returns `[]` on 0-row input.

---

### [`window_funnel`](./functions/window-funnel.md) — Conversion funnel steps

```sql
window_funnel(INTERVAL 'window', timestamp_col, cond1, ..., condN) → INTEGER
window_funnel(INTERVAL 'window', 'mode_str', timestamp_col, cond1, ...) → INTEGER
```

**Key facts:** Returns furthest step reached (`0` = entry condition never
matched). Optional comma-separated mode string before the timestamp. Supports
1–32 conditions. One event satisfying several consecutive conditions fills
several steps unless `strict_once` or `strict_increase` is set.

**Modes:**

| Mode | Effect |
|---|---|
| `strict_deduplication` | A condition firing again for a step already reached stops the scan (`'strict'` is an alias) |
| `strict_order` | Once a chain has been entered, an event matching no condition or a step arriving before its predecessor stops the scan |
| `strict_increase` | Strictly increasing timestamps between steps |
| `strict_once` | An event fills at most one step (uses exact Kuhn matching on same-timestamp ties) |
| `allow_reentry` | Requires `strict_order`; a too-early step is skipped instead of stopping the scan |
| `timestamp_dedup` | *Extension:* same semantics as `strict_increase` |

Combine modes: `'strict_increase, strict_once'`

---

### [`window_funnel_events`](./functions/window-funnel-events.md) — When did each funnel step happen?

```sql
window_funnel_events(INTERVAL 'window', timestamp_col, cond1, ..., condN) → TIMESTAMP[]
window_funnel_events(INTERVAL 'window', 'mode_str', timestamp_col, cond1, ...) → TIMESTAMP[]
```

**Key facts:** Returns one timestamp per matched step of the best funnel chain
(`len(result)` equals `window_funnel(...)`). Empty list `[]` when the entry
condition never matched. List element type matches the input timestamp type
(`TIMESTAMP[]`, `TIMESTAMPTZ[]`, `TIMESTAMP_NS[]`, `TIMESTAMPTZ_NS[]`;
`DATE`/`TIMESTAMP_S`/`TIMESTAMP_MS` return `TIMESTAMP[]`). Same modes and 1–32
condition limit as `window_funnel`.

---

### [`sequence_match`](./functions/sequence-match.md) — Did pattern occur?

```sql
sequence_match('pattern', timestamp_col, cond1, cond2, ...) → BOOLEAN (nullable)
```

Takes 2–32 conditions. One event cannot fill two pattern steps.

---

### [`sequence_count`](./functions/sequence-count.md) — How many times?

```sql
sequence_count('pattern', timestamp_col, cond1, cond2, ...) → BIGINT (nullable)
```

Takes 2–32 conditions. Counts **non-overlapping** matches.

---

### [`sequence_match_events`](./functions/sequence-match-events.md) — When did each step match?

```sql
sequence_match_events('pattern', timestamp_col, cond1, cond2, ...) → TIMESTAMP[]
```

Takes 2–32 conditions. Returns timestamps for the matched `(?N)` condition
steps — or, if no complete match exists, the **longest partial chain** matching
a prefix of the pattern (ClickHouse semantics). Empty list `[]` when no `(?N)`
step matches, on `NULL` pattern, or on empty/all-`NULL` groups. Output element
type matches input (`TIMESTAMP[]`, `TIMESTAMPTZ[]`, `TIMESTAMP_NS[]`,
`TIMESTAMPTZ_NS[]`; coarse types return `TIMESTAMP[]`).

---

### [`sequence_next_node`](./functions/sequence-next-node.md) — What happened next or before?

```sql
sequence_next_node('direction', 'base', timestamp_col, value_col,
  base_condition, event1_cond, event2_cond, ...) → VARCHAR (nullable)
```

**Directions:** `'forward'`, `'backward'`

**Bases** (each selects a single anchor):

| Base | Anchor |
|---|---|
| `'head'` | The literal first sorted event; must satisfy `base_condition`, else `NULL` |
| `'tail'` | The literal last sorted event; must satisfy `base_condition`, else `NULL` |
| `'first_match'` | The first event satisfying `base_condition` AND `event1` |
| `'last_match'` | The last event satisfying `base_condition` AND `event1` |

The chain `event1, event2, ...` must match **consecutive** events from the
anchor (ascending for `forward`, descending for `backward`); a failed chain is
not retried at another anchor. `'forward'` with `'tail'` and `'backward'` with
`'head'` raise an error, leaving 6 valid direction × base combinations. Accepts
a base condition plus 1–32 event conditions.

---

### [`behavioral_version`](./functions/behavioral-version.md) — Which build is loaded?

```sql
behavioral_version() → VARCHAR   -- e.g. '0.12.0'
```

**Key facts:** Diagnostic scalar useful when verifying whether the community
channel, a pinned install, or a local build is loaded.

---

## Pattern Syntax

| Element | Syntax | Meaning |
|---|---|---|
| Condition match | `(?N)` | Event where condition `N` is true (1-indexed, `1..=32`) |
| Any one event | `.` | Exactly one stored event (rows matching no condition are dropped first) |
| Any events | `.*` | Zero or more stored events |
| Time ≤ | `(?t<=N)` | At most `N` seconds since previous matched condition |
| Time ≥ | `(?t>=N)` | At least `N` seconds since previous matched condition |
| Time < | `(?t<N)` | Less than `N` seconds |
| Time > | `(?t>N)` | More than `N` seconds |
| Time = | `(?t==N)` | Exactly `N` seconds |
| Time ≠ | `(?t!=N)` | *Extension:* not exactly `N` seconds (rejected by ClickHouse) |

**Important rules:**
- Time constraints compare elapsed whole seconds (floored towards zero — e.g.
  `5.9 s` has elapsed seconds `5`) from the previous matched `(?N)` step to the
  next matched `(?N)` step, and cannot appear at the start of a pattern before
  any condition.
- Whitespace inside pattern strings is ignored.
- Rows matching **none** of the passed boolean conditions are dropped before
  pattern matching; pass a trailing `true` condition if you want `.` or
  adjacency `(?1)(?2)` to count non-matching events.

### Common Patterns

| Pattern | Description |
|---|---|
| `(?1).*(?2)` | Condition 1 then 2, any gap |
| `(?1)(?2)` | Condition 1 immediately followed by 2, with no stored event between |
| `(?1).*(?t<=3600)(?2)` | Condition 1 then 2 within 1 hour |
| `(?1).(?2)` | Condition 1, exactly one stored event, then 2 |
| `(?1).*(?2).*(?3)` | Three-step sequence, any gaps |
| `(?1).*(?t<=300)(?2).*(?t<=300)(?3)` | Three steps, each within 5 minutes of the previous step |

---

## Supported Timestamp Types

| Input Type | Internal Precision | `*_events` Return Type | Availability |
|---|---|---|---|
| `DATE` | Microseconds (lossless) | `TIMESTAMP[]` | DuckDB 1.3.2+ |
| `TIMESTAMP_S` | Microseconds (lossless) | `TIMESTAMP[]` | DuckDB 1.3.2+ |
| `TIMESTAMP_MS` | Microseconds (lossless) | `TIMESTAMP[]` | DuckDB 1.3.2+ |
| `TIMESTAMP` | Microseconds | `TIMESTAMP[]` | DuckDB 1.3.2+ |
| `TIMESTAMPTZ` | Microseconds (UTC epoch) | `TIMESTAMPTZ[]` | DuckDB 1.3.2+ |
| `TIMESTAMP_NS` | Nanoseconds | `TIMESTAMP_NS[]` | DuckDB 1.3.2+ |
| `TIMESTAMPTZ_NS` | Nanoseconds (UTC epoch) | `TIMESTAMPTZ_NS[]` | DuckDB 2.0+ (probed dynamically) |

---

## NULL Handling

| Input | Behavior |
|---|---|
| `NULL` timestamp | Ignored by event-collecting functions (config args on that row are still validated); emits `NULL` in `sessionize` without breaking the chain |
| All-`NULL`-timestamp or empty group | `sequence_match` / `sequence_count` / `sequence_next_node` → `NULL`; `window_funnel` → `0`; `*_events` / `retention` → `[]` |
| `NULL` `sessionize` gap | Emits `NULL` for that row without breaking the session chain |
| `NULL` boolean condition | Treated as `false` |
| `NULL` pattern string | `sequence_match` / `sequence_count` → `NULL`; `sequence_match_events` → `[]`; mixing `NULL` and non-`NULL` patterns in one group raises a conflict error |
| Empty pattern string `''` | Error (malformed pattern) |
| `NULL` `window_funnel` window | Row ignored (mode string on that row is still validated) |
| `NULL` `window_funnel` mode | Equivalent to `''` (default mode, no flags) |
| `NULL` `sequence_next_node` direction / base | Treated as `'forward'` / `'first_match'` — so `(NULL, 'tail')` resolves to `('forward', 'tail')` and raises an error |
| `NULL` value in `sequence_next_node` | Stored as an event and can be returned as `NULL` |

---

## Limits

| Limit | Value |
|---|---|
| Boolean conditions | `window_funnel`, `window_funnel_events`: 1–32; `retention`, `sequence_match`, `sequence_count`, `sequence_match_events`: 2–32; `sequence_next_node`: base + 1–32 |
| Interval arguments | No month-based intervals (`days`, `hours`, `minutes`, `seconds`, sub-second only); negative or overflowing intervals raise an error |
| Pattern size | At most 1,024 steps and 64 KiB raw UTF-8 pattern input |
| `sequence_next_node` value buffer | Up to 4 GiB (`u32::MAX` bytes) of spilled (`> 10 B`) value strings per group |
| List output size | Up to `2^28` elements per output list (DuckDB C API `LIST` limit) |
| Configuration uniformity | Pattern, window, mode, direction, and base must be constant across all rows of a group |
| Usage mode | `sessionize`: `OVER (... ORDER BY ts ASC)`; all other aggregates: typically `GROUP BY` |

---

## ClickHouse Translation

See [ClickHouse Compatibility](./internals/clickhouse-compatibility.md) for
semantic nuances and the five documented differences.

| ClickHouse | DuckDB behavioral |
|---|---|
| `windowFunnel(3600)(ts, c1, c2)` | `window_funnel(INTERVAL '1 hour', ts, c1, c2)` |
| `sequenceMatch('pat')(ts, c1, c2)` | `sequence_match('pat', ts, c1, c2)` |
| `sequenceCount('pat')(ts, c1, c2)` | `sequence_count('pat', ts, c1, c2)` |
| `sequenceMatchEvents('pat')(ts, c1, c2)` | `sequence_match_events('pat', ts, c1, c2)` |
| `sequenceNextNode('forward', 'head')(ts, v, b, e1)` | `sequence_next_node('forward', 'head', ts, v, b, e1)` |
| `retention(c1, c2, c3)` | `retention(c1, c2, c3)` |
