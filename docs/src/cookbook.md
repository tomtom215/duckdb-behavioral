# SQL Cookbook

25+ practical, copy-paste SQL recipes for common behavioral analytics patterns
in DuckDB. Every query below runs verbatim against the two tables declared here
(adapt column names to your own schema); for self-contained examples with sample
data and expected output tables, see [Use Cases](./use-cases.md). For parameter
rules and edge cases, see the [Quick Reference](./quick-reference.md),
[Function Reference](./functions/sessionize.md), and [FAQ](./faq.md).

```sql
-- events: one row per user action
CREATE TABLE events (
  user_id INTEGER, event_time TIMESTAMP, event_type VARCHAR,
  page VARCHAR, page_url VARCHAR, referrer VARCHAR,
  device_type VARCHAR, test_group VARCHAR, plan VARCHAR
);

-- activity: one row per user per active day (used by the retention recipes)
CREATE TABLE activity (
  user_id INTEGER, activity_date DATE, signup_date DATE,
  cohort_week DATE, plan VARCHAR
);
```

---

## Funnel Recipes

### Basic Conversion Funnel

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'purchase'
  ) AS furthest_step
FROM events
GROUP BY user_id;
```

### Funnel Drop-off Report

Aggregate per-user funnel results into a conversion report showing where users
abandon:

```sql
WITH funnels AS (
  SELECT user_id,
    window_funnel(INTERVAL '1 hour', event_time,
      event_type = 'page_view',
      event_type = 'add_to_cart',
      event_type = 'checkout',
      event_type = 'purchase'
    ) AS step
  FROM events
  GROUP BY user_id
)
SELECT
  step AS reached_step,
  COUNT(*) AS users,
  ROUND(100.0 * COUNT(*) / SUM(COUNT(*)) OVER (), 1) AS pct
FROM funnels
GROUP BY step
ORDER BY step;
```

### Funnel by First-Seen Cohort Date

Group users by the date of their first event and evaluate each user's lifetime
funnel (to compute an independent funnel *per calendar day* instead, move
`event_time::DATE` into the inner `GROUP BY user_id, event_time::DATE`):

```sql
SELECT
  first_seen::DATE AS cohort_day,
  COUNT(*) AS total_users,
  SUM(CASE WHEN step >= 1 THEN 1 ELSE 0 END) AS viewed,
  SUM(CASE WHEN step >= 2 THEN 1 ELSE 0 END) AS carted,
  SUM(CASE WHEN step >= 3 THEN 1 ELSE 0 END) AS purchased,
  ROUND(100.0 * SUM(CASE WHEN step >= 3 THEN 1 ELSE 0 END) /
    NULLIF(SUM(CASE WHEN step >= 1 THEN 1 ELSE 0 END), 0), 1) AS conversion_pct
FROM (
  SELECT user_id, MIN(event_time) AS first_seen,
    window_funnel(INTERVAL '1 hour', event_time,
      event_type = 'page_view',
      event_type = 'add_to_cart',
      event_type = 'purchase'
    ) AS step
  FROM events
  GROUP BY user_id
)
GROUP BY cohort_day
ORDER BY cohort_day;
```

### Step-to-Step Funnel Latency (`window_funnel_events`)

Compute median and p95 seconds between funnel steps for converting users
(DuckDB lists are 1-indexed):

```sql
WITH funnel_times AS (
  SELECT user_id,
    window_funnel_events(INTERVAL '1 hour', event_time,
      event_type = 'page_view',
      event_type = 'add_to_cart',
      event_type = 'purchase'
    ) AS ts
  FROM events
  GROUP BY user_id
)
SELECT
  COUNT(*) AS converters,
  ROUND(PERCENTILE_CONT(0.5) WITHIN GROUP (
    ORDER BY EXTRACT(EPOCH FROM ts[2] - ts[1])
  ), 1) AS median_view_to_cart_sec,
  ROUND(PERCENTILE_CONT(0.5) WITHIN GROUP (
    ORDER BY EXTRACT(EPOCH FROM ts[3] - ts[2])
  ), 1) AS median_cart_to_purchase_sec,
  ROUND(PERCENTILE_CONT(0.95) WITHIN GROUP (
    ORDER BY EXTRACT(EPOCH FROM ts[3] - ts[1])
  ), 1) AS p95_total_sec
FROM funnel_times
WHERE len(ts) = 3;
```

### Strictly Increasing & Single-Step-Per-Event Funnels

Combine `strict_increase` (strictly later timestamps between steps) and
`strict_once` (a single event can advance at most one step):

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', 'strict_increase, strict_once', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'purchase'
  ) AS step
FROM events
GROUP BY user_id;
```

### Funnel with Re-entry

Keep a strict-order funnel running when a step arrives before its predecessor
has been reached (it is skipped instead of stopping the scan). `allow_reentry`
requires `strict_order`:

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', 'strict_order, allow_reentry', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'purchase'
  ) AS step
FROM events
GROUP BY user_id;
```

### Funnel by Segment

Compare funnel performance across user segments (`device_type`, `plan`, etc.):

```sql
SELECT
  device_type,
  COUNT(*) AS users,
  ROUND(AVG(step), 2) AS avg_step,
  SUM(CASE WHEN step = 4 THEN 1 ELSE 0 END) AS completed,
  ROUND(100.0 * SUM(CASE WHEN step = 4 THEN 1 ELSE 0 END) / COUNT(*), 1) AS pct
FROM (
  SELECT user_id, device_type,
    window_funnel(INTERVAL '1 hour', event_time,
      event_type = 'page_view',
      event_type = 'add_to_cart',
      event_type = 'checkout',
      event_type = 'purchase'
    ) AS step
  FROM events
  GROUP BY user_id, device_type
)
GROUP BY device_type
ORDER BY pct DESC;
```

---

## Session Recipes

### Basic Session Assignment

```sql
SELECT user_id, event_time,
  sessionize(event_time, INTERVAL '30 minutes') OVER (
    PARTITION BY user_id ORDER BY event_time
  ) AS session_id
FROM events;
```

### Session Metrics (Duration, Page Count, Bounce Rate)

```sql
WITH sessionized AS (
  SELECT user_id, event_time, page_url,
    sessionize(event_time, INTERVAL '30 minutes') OVER (
      PARTITION BY user_id ORDER BY event_time
    ) AS session_id
  FROM events
)
SELECT
  user_id,
  session_id,
  COUNT(*) AS page_views,
  MIN(event_time) AS started_at,
  MAX(event_time) AS ended_at,
  EXTRACT(EPOCH FROM MAX(event_time) - MIN(event_time)) AS duration_sec,
  COUNT(*) = 1 AS is_bounce
FROM sessionized
GROUP BY user_id, session_id;
```

### Sessions Per User Per Day

A session that spans midnight is counted on both calendar days here (attribute
by session start day instead using `MIN(event_time)::DATE` as in the next
recipe):

```sql
WITH sessionized AS (
  SELECT user_id, event_time,
    sessionize(event_time, INTERVAL '30 minutes') OVER (
      PARTITION BY user_id ORDER BY event_time
    ) AS session_id
  FROM events
)
SELECT
  user_id,
  event_time::DATE AS day,
  COUNT(DISTINCT session_id) AS sessions
FROM sessionized
GROUP BY user_id, day
ORDER BY user_id, day;
```

### Average Session Duration by Day

```sql
WITH sessionized AS (
  SELECT user_id, event_time,
    sessionize(event_time, INTERVAL '30 minutes') OVER (
      PARTITION BY user_id ORDER BY event_time
    ) AS session_id
  FROM events
),
session_stats AS (
  SELECT
    user_id, session_id,
    MIN(event_time)::DATE AS day,
    EXTRACT(EPOCH FROM MAX(event_time) - MIN(event_time)) AS duration_sec
  FROM sessionized
  GROUP BY user_id, session_id
)
SELECT
  day,
  COUNT(*) AS sessions,
  ROUND(AVG(duration_sec), 0) AS avg_duration_sec,
  ROUND(AVG(duration_sec) / 60.0, 1) AS avg_duration_min
FROM session_stats
GROUP BY day
ORDER BY day;
```

### Entry Page Analysis

Identify the first page of each session for landing-page attribution:

```sql
WITH sessionized AS (
  SELECT user_id, event_time, page_url,
    sessionize(event_time, INTERVAL '30 minutes') OVER (
      PARTITION BY user_id ORDER BY event_time
    ) AS session_id
  FROM events
)
SELECT
  page_url AS entry_page,
  COUNT(*) AS sessions,
  ROUND(100.0 * COUNT(*) / SUM(COUNT(*)) OVER (), 1) AS pct
FROM (
  SELECT DISTINCT ON (user_id, session_id) user_id, session_id, page_url
  FROM sessionized
  ORDER BY user_id, session_id, event_time
)
GROUP BY page_url
ORDER BY sessions DESC;
```

---

## Retention Recipes

### Weekly Cohort Retention

```sql
SELECT
  cohort_week,
  COUNT(*) AS cohort_size,
  SUM(CASE WHEN r[1] THEN 1 ELSE 0 END) AS week_0,
  SUM(CASE WHEN r[2] THEN 1 ELSE 0 END) AS week_1,
  SUM(CASE WHEN r[3] THEN 1 ELSE 0 END) AS week_2,
  SUM(CASE WHEN r[4] THEN 1 ELSE 0 END) AS week_3,
  ROUND(100.0 * SUM(CASE WHEN r[2] THEN 1 ELSE 0 END) /
    NULLIF(SUM(CASE WHEN r[1] THEN 1 ELSE 0 END), 0), 1) AS w1_pct,
  ROUND(100.0 * SUM(CASE WHEN r[3] THEN 1 ELSE 0 END) /
    NULLIF(SUM(CASE WHEN r[1] THEN 1 ELSE 0 END), 0), 1) AS w2_pct,
  ROUND(100.0 * SUM(CASE WHEN r[4] THEN 1 ELSE 0 END) /
    NULLIF(SUM(CASE WHEN r[1] THEN 1 ELSE 0 END), 0), 1) AS w3_pct
FROM (
  SELECT user_id, cohort_week,
    retention(
      activity_date >= cohort_week AND activity_date < cohort_week + INTERVAL '7 days',
      activity_date >= cohort_week + INTERVAL '7 days' AND activity_date < cohort_week + INTERVAL '14 days',
      activity_date >= cohort_week + INTERVAL '14 days' AND activity_date < cohort_week + INTERVAL '21 days',
      activity_date >= cohort_week + INTERVAL '21 days' AND activity_date < cohort_week + INTERVAL '28 days'
    ) AS r
  FROM activity
  GROUP BY user_id, cohort_week
)
GROUP BY cohort_week
ORDER BY cohort_week;
```

### Day-1 / Day-7 / Day-30 Retention

Divide by `SUM(CASE WHEN r[1] THEN 1 ELSE 0 END)` (users who satisfied the
Day-0 anchor condition) so users missing Day-0 activity do not distort rates:

```sql
SELECT
  signup_date,
  COUNT(*) AS users_in_cohort,
  SUM(CASE WHEN r[1] THEN 1 ELSE 0 END) AS day_0,
  ROUND(100.0 * SUM(CASE WHEN r[2] THEN 1 ELSE 0 END) /
    NULLIF(SUM(CASE WHEN r[1] THEN 1 ELSE 0 END), 0), 1) AS d1_pct,
  ROUND(100.0 * SUM(CASE WHEN r[3] THEN 1 ELSE 0 END) /
    NULLIF(SUM(CASE WHEN r[1] THEN 1 ELSE 0 END), 0), 1) AS d7_pct,
  ROUND(100.0 * SUM(CASE WHEN r[4] THEN 1 ELSE 0 END) /
    NULLIF(SUM(CASE WHEN r[1] THEN 1 ELSE 0 END), 0), 1) AS d30_pct
FROM (
  SELECT user_id, signup_date,
    retention(
      activity_date = signup_date,
      activity_date = signup_date + INTERVAL '1 day',
      activity_date = signup_date + INTERVAL '7 days',
      activity_date = signup_date + INTERVAL '30 days'
    ) AS r
  FROM activity
  GROUP BY user_id, signup_date
)
GROUP BY signup_date
ORDER BY signup_date;
```

### Retention by Segment

Compare retention across user segments (`plan`, acquisition channel, etc.):

```sql
SELECT
  plan,
  COUNT(*) AS users,
  ROUND(100.0 * SUM(CASE WHEN r[2] THEN 1 ELSE 0 END) /
    NULLIF(SUM(CASE WHEN r[1] THEN 1 ELSE 0 END), 0), 1) AS w1_retention,
  ROUND(100.0 * SUM(CASE WHEN r[3] THEN 1 ELSE 0 END) /
    NULLIF(SUM(CASE WHEN r[1] THEN 1 ELSE 0 END), 0), 1) AS w2_retention
FROM (
  SELECT user_id, plan,
    retention(
      activity_date >= cohort_week AND activity_date < cohort_week + INTERVAL '7 days',
      activity_date >= cohort_week + INTERVAL '7 days' AND activity_date < cohort_week + INTERVAL '14 days',
      activity_date >= cohort_week + INTERVAL '14 days' AND activity_date < cohort_week + INTERVAL '21 days'
    ) AS r
  FROM activity
  GROUP BY user_id, plan
)
GROUP BY plan
ORDER BY w1_retention DESC;
```

---

## Sequence Pattern Recipes

### Detect a Specific Event Sequence

Did the user view a product and later add it to cart (with any events in
between)?

```sql
SELECT user_id,
  sequence_match('(?1).*(?2)', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart'
  ) AS viewed_then_carted
FROM events
GROUP BY user_id;
```

### Time-Constrained Pattern

User signed up and completed onboarding within 10 minutes (600 seconds):

```sql
SELECT user_id,
  sequence_match('(?1).*(?t<=600)(?2)', event_time,
    event_type = 'signup',
    event_type = 'onboarding_complete'
  ) AS fast_onboarder
FROM events
GROUP BY user_id;
```

### True Row-Level Adjacency (Catch-All `true` Condition)

By default, rows satisfying **none** of the passed conditions are dropped before
pattern matching — so `(?1)(?2)` ignores unrelated events in between. Pass a
trailing `true` condition to keep every row in the sequence stream:

```sql
SELECT user_id,
  sequence_match('(?1)(?2)', event_time,
    event_type = 'page_view',
    event_type = 'purchase',
    true  -- keeps every other event so (?1)(?2) requires immediate adjacency
  ) AS bought_immediately_after_view
FROM events
GROUP BY user_id;
```

### Count Repeated Patterns

How many non-overlapping times does each user repeat the browse → cart cycle?

```sql
SELECT user_id,
  sequence_count('(?1).*(?2)', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart'
  ) AS browse_cart_cycles
FROM events
GROUP BY user_id
ORDER BY browse_cart_cycles DESC;
```

### Multi-Step Pattern with Wildcards

Detect users who viewed, added to cart, then purchased — with **exactly one**
matching event between cart and purchase (`.` consumes one stored event; `..*`
allows one or more):

```sql
SELECT user_id,
  sequence_match('(?1).*(?2).(?3)', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'purchase'
  ) AS indirect_purchase
FROM events
GROUP BY user_id;
```

### Matched Timestamps & Time Between Pattern Steps

`sequence_match_events` returns the **longest partial chain** if the full
pattern does not match, so filter with `WHERE len(ts) = 3` when computing
step-to-step deltas over complete matches:

```sql
WITH matched AS (
  SELECT user_id,
    sequence_match_events('(?1).*(?2).*(?3)', event_time,
      event_type = 'signup',
      event_type = 'first_purchase',
      event_type = 'review'
    ) AS ts
  FROM events
  GROUP BY user_id
)
SELECT user_id,
  ts[1] AS signup_time,
  ts[2] AS purchase_time,
  ts[3] AS review_time,
  EXTRACT(EPOCH FROM ts[2] - ts[1]) / 3600.0 AS hours_to_purchase,
  EXTRACT(EPOCH FROM ts[3] - ts[2]) / 3600.0 AS hours_to_review
FROM matched
WHERE len(ts) = 3;
```

---

## User Flow Recipes

### Forward Flow — What Happens Next?

After `Home` → `Product`, what page do users visit next?

```sql
SELECT
  COALESCE(next_page, '(end of session)') AS destination_page,
  COUNT(*) AS users,
  ROUND(100.0 * COUNT(*) / SUM(COUNT(*)) OVER (), 1) AS pct
FROM (
  SELECT user_id,
    sequence_next_node('forward', 'first_match', event_time, page,
      page = 'Home', page = 'Home', page = 'Product'
    ) AS next_page
  FROM events
  GROUP BY user_id
)
GROUP BY destination_page
ORDER BY users DESC;
```

### Backward Flow — What Led Here?

What page do users visit immediately before reaching `Checkout`?

```sql
SELECT
  COALESCE(prev_page, '(start of session)') AS previous_page,
  COUNT(*) AS users,
  ROUND(100.0 * COUNT(*) / SUM(COUNT(*)) OVER (), 1) AS pct
FROM (
  SELECT user_id,
    sequence_next_node('backward', 'first_match', event_time, page,
      page = 'Checkout', page = 'Checkout'
    ) AS prev_page
  FROM events
  GROUP BY user_id
)
GROUP BY previous_page
ORDER BY users DESC;
```

### Last-Match Flow

With `'last_match'`, the anchor is the *last* event satisfying both
`base_condition` and `event1` (the user's last `Home` view). If the event
immediately after that last `Home` view is not `Product`, the result is `NULL`
(an earlier `Home` → `Product` occurrence is not retried):

```sql
SELECT user_id,
  sequence_next_node('forward', 'last_match', event_time, page,
    page = 'Home', page = 'Home', page = 'Product'
  ) AS next_page_after_last
FROM events
GROUP BY user_id;
```

### First-Event (`'head'`) & Last-Event (`'tail'`) Journey Anchors

Use `'head'` to inspect only users whose **very first** event satisfies the
base condition (e.g. landed on `Home`), or `('backward', 'tail')` to trace
backwards from users whose **very last** event was `Checkout`:

```sql
SELECT user_id,
  sequence_next_node('forward', 'head', event_time, page,
    page = 'Home', page = 'Home'
  ) AS second_page_if_landed_on_home,
  sequence_next_node('backward', 'tail', event_time, page,
    page = 'Checkout', page = 'Checkout'
  ) AS penultimate_page_if_ended_at_checkout
FROM events
GROUP BY user_id;
```

---

## Combined Analysis, Telemetry & Parquet Recipes

### A/B Test Behavioral Comparison (Single Scan)

Compute funnel depth and per-step momentum in one `GROUP BY user_id, test_group`
scan (avoiding redundant table scans and joins):

```sql
WITH per_user AS (
  SELECT user_id, test_group,
    window_funnel(INTERVAL '2 hours', event_time,
      event_type = 'signup',
      event_type = 'profile_setup',
      event_type = 'first_action'
    ) AS step,
    sequence_match('(?1).*(?t<=1800)(?2).*(?t<=1800)(?3)', event_time,
      event_type = 'signup',
      event_type = 'profile_setup',
      event_type = 'first_action'
    ) AS fast_step_pace
  FROM events
  GROUP BY user_id, test_group
)
SELECT
  test_group,
  COUNT(*) AS users,
  ROUND(AVG(step), 2) AS avg_depth,
  SUM(CASE WHEN step = 3 THEN 1 ELSE 0 END) AS completed,
  ROUND(100.0 * SUM(CASE WHEN step = 3 THEN 1 ELSE 0 END) / COUNT(*), 1) AS complete_pct,
  SUM(CASE WHEN fast_step_pace THEN 1 ELSE 0 END) AS fast_pace_completers
FROM per_user
GROUP BY test_group
ORDER BY test_group;
```

### Session + Funnel Combined

Analyze funnel performance independently within each user session:

```sql
WITH sessionized AS (
  SELECT *, sessionize(event_time, INTERVAL '30 minutes') OVER (
    PARTITION BY user_id ORDER BY event_time
  ) AS session_id
  FROM events
)
SELECT user_id, session_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'purchase'
  ) AS step
FROM sessionized
GROUP BY user_id, session_id
ORDER BY user_id, session_id;
```

### Power Users Detection

Find users with the most repeated behavioral cycles alongside funnel depth:

```sql
SELECT user_id,
  sequence_count('(?1).*(?2)', event_time,
    event_type = 'search',
    event_type = 'page_view'
  ) AS search_browse_cycles,
  sequence_count('(?1).*(?2)', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart'
  ) AS browse_cart_cycles,
  window_funnel(INTERVAL '24 hours', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'purchase'
  ) AS funnel_depth
FROM events
GROUP BY user_id
ORDER BY browse_cart_cycles DESC
LIMIT 20;
```

### Time-Zone-Aware and Nanosecond Telemetry

All timestamp-bearing functions natively accept `TIMESTAMPTZ` (UTC epoch, safe
across daylight-saving shifts) and `TIMESTAMP_NS` (plus `TIMESTAMPTZ_NS` on
DuckDB 2.0+), returning matching typed timestamp lists (`TIMESTAMP_NS[]` below)
with zero precision loss:

```sql
SELECT user_id,
  window_funnel_events(
    INTERVAL '10 milliseconds',
    event_time::TIMESTAMP_NS,
    event_type = 'request_start',
    event_type = 'cache_miss',
    event_type = 'response_sent'
  ) AS trace_ns
FROM events
GROUP BY user_id;
```

### Querying Parquet Files Directly

All recipes run directly over local or cloud Parquet, CSV, or JSON files with
column projection and filter pushdown:

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'view', event_type = 'cart', event_type = 'purchase'
  ) AS step
FROM read_parquet('s3://my-bucket/events/*.parquet')
WHERE event_time >= TIMESTAMP '2024-01-01'
GROUP BY user_id;
```

---

## Pattern Syntax Summary

For the full table of operators, time-constraint flooring rules, and limits,
see [Quick Reference: Pattern Syntax](./quick-reference.md#pattern-syntax) and
[`sequence_match`](./functions/sequence-match.md#pattern-syntax).

```
(?1).*(?2)              -- cond1 then cond2, any gap
(?1)(?2)                -- cond1 immediately followed by cond2 (among stored events; add `true` to count all rows)
(?1).*(?t<=3600)(?2)    -- cond1 then cond2 within 1 hour (3,600 seconds)
(?1).(?2)               -- cond1, exactly one stored event, then cond2
(?1).*(?2).*(?3)        -- three-step sequence
```
