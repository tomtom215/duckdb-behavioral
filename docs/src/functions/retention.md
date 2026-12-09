# retention

Aggregate function for cohort retention analysis. Takes N boolean conditions and
returns an array indicating which conditions co-occurred with the anchor condition.

## Signature

```
retention(cond1 BOOLEAN, cond2 BOOLEAN [, ...]) -> BOOLEAN[]
```

**Parameters:**

| Parameter | Type | Description |
|---|---|---|
| `cond1` | `BOOLEAN` | Anchor condition (e.g., user appeared in cohort) |
| `cond2..condN` | `BOOLEAN` | Retention conditions for subsequent periods |

Supports 2 to 32 boolean parameters.

**Returns:** `BOOLEAN[]` -- an array of length N where element `i` (1-indexed)
indicates whether condition `i` was satisfied alongside the anchor condition.
Over zero input rows (an empty table with no `GROUP BY`), returns an empty list
`[]` (length 0, not `NULL`).

## Usage

```sql
SELECT cohort_month,
  retention(
    activity_date = cohort_month,
    activity_date = cohort_month + INTERVAL '1 month',
    activity_date = cohort_month + INTERVAL '2 months',
    activity_date = cohort_month + INTERVAL '3 months'
  ) as retained
FROM user_activity
GROUP BY user_id, cohort_month;
```

## Behavior

- `result[1]` is `true` if the anchor condition (`cond1`) was satisfied by any
  row in the group (SQL lists are 1-based).
- `result[i]` (for `i > 1`) is `true` if **both** the anchor condition and
  condition `i` were satisfied by some row(s) in the group. The conditions do
  not need to be satisfied by the same row.
- If the anchor condition was never satisfied, **all** results are `false`.
  A user who never appeared in the cohort cannot be retained.

### Example

Given three rows for a user in a monthly cohort analysis:

| Row | cond1 (month 0) | cond2 (month 1) | cond3 (month 2) |
|---|---|---|---|
| 1 | true | false | false |
| 2 | false | true | false |
| 3 | false | false | false |

Result: `[true, true, false]`

- The anchor was met (row 1).
- Month 1 retention is confirmed (row 2 satisfies `cond2`, anchor was met by row 1).
- Month 2 was never satisfied.

## Errors & NULL Handling

- **`NULL` boolean conditions** count as `false` (never raise an error and never
  turn the output list element `NULL`).
- **Empty input (0 rows)** returns `[]` (empty `BOOLEAN[]`, not `NULL`).
- **Arity limits:** Passing fewer than 2 or more than 32 boolean arguments
  raises a DuckDB binder error (overload limit is 2..=32).
- **List output size limit:** Writing more than `2^28` (`268,435,456`) total
  boolean elements into a single output chunk is rejected cleanly via a SQL
  error rather than overflowing DuckDB's `LIST` child vector.

## Implementation

`RetentionState` (16 B, inline `FfiState` = 24 B, zero heap allocations) tracks
met conditions in a `u32` bitmask (`conditions_met`) plus `num_conditions`.
Update batches runs of equal states, short-circuits once all `N` bits are set,
uses word-level `validity_words` checks on nullable boolean columns, and keeps
already-satisfied non-matching runs read-only. Combine is a single bitwise OR.

| Operation | Complexity |
|---|---|
| Update | O(k) where k = number of conditions (early-exits when saturated) |
| Combine | O(1) |
| Finalize | O(k) |
| Space | O(1) -- 24 B inline `FfiState` (zero heap allocations; constant-size even in running windows) |

Measured throughput is on the [Performance](../internals/performance.md) page.

## See Also

- [`sessionize`](./sessionize.md) -- session assignment based on timestamp gaps
- [`window_funnel`](./window-funnel.md) -- conversion funnel step tracking within time windows
