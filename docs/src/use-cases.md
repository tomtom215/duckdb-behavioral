# Use Cases & Examples

Five complete, real-world behavioral analytics workflows for DuckDB — covering
e-commerce conversion funnels, SaaS cohort retention, web session analytics,
forward/backward user journey flows, and multi-dimensional A/B test evaluation.
Every section defines its own sample data and every query and expected output
table is verified against DuckDB with `duckdb-behavioral` loaded, so you can
copy and paste any section directly into a session.

For concise single-query templates see the [SQL Cookbook](./cookbook.md); for
parameter tables and edge cases see the [Quick Reference](./quick-reference.md)
and [Function Reference](./functions/sessionize.md).

---

## E-Commerce Conversion Funnel Analysis

### Problem

An e-commerce team wants to measure how far users progress through the purchase
funnel — product page view, add to cart, begin checkout, and complete purchase —
within a 1-hour conversion window, identify where users drop off, and extract
the exact timestamps of each reached step.

### Sample Data

```sql
CREATE TABLE ecommerce_events (
    user_id    VARCHAR NOT NULL,
    event_time TIMESTAMP NOT NULL,
    event_type VARCHAR NOT NULL,
    product_id VARCHAR,
    revenue    DECIMAL(10,2)
);

INSERT INTO ecommerce_events VALUES
    -- User A: completes full funnel
    ('user_a', '2024-01-15 10:00:00', 'page_view',    'prod_1', NULL),
    ('user_a', '2024-01-15 10:05:00', 'add_to_cart',  'prod_1', NULL),
    ('user_a', '2024-01-15 10:12:00', 'checkout',     'prod_1', NULL),
    ('user_a', '2024-01-15 10:15:00', 'purchase',     'prod_1', 49.99),

    -- User B: views and adds to cart, then browses again and abandons
    ('user_b', '2024-01-15 11:00:00', 'page_view',    'prod_2', NULL),
    ('user_b', '2024-01-15 11:03:00', 'add_to_cart',  'prod_2', NULL),
    ('user_b', '2024-01-15 11:30:00', 'page_view',    'prod_3', NULL),

    -- User C: views only, never adds to cart
    ('user_c', '2024-01-15 14:00:00', 'page_view',    'prod_1', NULL),
    ('user_c', '2024-01-15 14:10:00', 'page_view',    'prod_4', NULL),

    -- User D: completes checkout & purchase, but outside the 1-hour window
    ('user_d', '2024-01-15 09:00:00', 'page_view',    'prod_5', NULL),
    ('user_d', '2024-01-15 09:10:00', 'add_to_cart',  'prod_5', NULL),
    ('user_d', '2024-01-15 10:30:00', 'checkout',     'prod_5', NULL),
    ('user_d', '2024-01-15 10:35:00', 'purchase',     'prod_5', 29.99);
```

### Analytical Query: Drop-off Report

```sql
-- Step 1: Per-user funnel progress
WITH user_funnels AS (
    SELECT
        user_id,
        window_funnel(
            INTERVAL '1 hour',
            event_time,
            event_type = 'page_view',
            event_type = 'add_to_cart',
            event_type = 'checkout',
            event_type = 'purchase'
        ) AS furthest_step
    FROM ecommerce_events
    GROUP BY user_id
)
-- Step 2: Aggregate into a drop-off report
SELECT
    furthest_step,
    COUNT(*) AS user_count,
    ROUND(100.0 * COUNT(*) / SUM(COUNT(*)) OVER (), 1) AS pct
FROM user_funnels
GROUP BY furthest_step
ORDER BY furthest_step;
```

### Expected Results

| furthest_step | user_count | pct |
|---|---|---|
| 1 | 1 | 25.0 |
| 2 | 2 | 50.0 |
| 4 | 1 | 25.0 |

### Extracting Step Timestamps with `strict_increase`

Use [`window_funnel_events`](./functions/window-funnel-events.md) alongside
`'strict_increase'` mode when you also need the exact timestamp of each step
(with strictly later timestamps required between steps):

```sql
SELECT
    user_id,
    window_funnel(
        INTERVAL '1 hour', 'strict_increase', event_time,
        event_type = 'page_view',
        event_type = 'add_to_cart',
        event_type = 'checkout',
        event_type = 'purchase'
    ) AS furthest_step,
    window_funnel_events(
        INTERVAL '1 hour', 'strict_increase', event_time,
        event_type = 'page_view',
        event_type = 'add_to_cart',
        event_type = 'checkout',
        event_type = 'purchase'
    ) AS step_timestamps
FROM ecommerce_events
GROUP BY user_id
ORDER BY user_id;
```

| user_id | furthest_step | step_timestamps |
|---|---|---|
| user_a | 4 | `[2024-01-15 10:00:00, 2024-01-15 10:05:00, 2024-01-15 10:12:00, 2024-01-15 10:15:00]` |
| user_b | 2 | `[2024-01-15 11:00:00, 2024-01-15 11:03:00]` |
| user_c | 1 | `[2024-01-15 14:10:00]` |
| user_d | 2 | `[2024-01-15 09:00:00, 2024-01-15 09:10:00]` |

### Interpretation

- **User A** reached step 4 (`purchase`) — full funnel completed in 15 minutes.
- **User B** reached step 2 (`add_to_cart`). The second page view matched step 1
  again, not step 3.
- **User C** reached step 1 (`page_view` only).
- **User D** reached step 2 (`add_to_cart`). Checkout at 10:30 occurred 90
  minutes after the 09:00 page view, outside the 1-hour window.

50% of users stall at `add_to_cart`, pointing directly to checkout friction.
Context columns like `product_id` and `revenue` stay on the same flat event
table so you can slice by product or attribute order value without changing the
schema.

---

## SaaS User Retention Cohort Analysis

### Problem

A SaaS product team wants to measure weekly retention: of users active in week
0, what fraction returned in week 1, week 2, and week 3?

### Sample Data

```sql
CREATE TABLE saas_activity (
    user_id       VARCHAR NOT NULL,
    activity_date DATE NOT NULL,
    cohort_week   DATE NOT NULL  -- the Monday of the user's signup week
);

INSERT INTO saas_activity VALUES
    -- User A: active in weeks 0, 1, and 3
    ('user_a', '2024-01-01', '2024-01-01'),
    ('user_a', '2024-01-09', '2024-01-01'),
    ('user_a', '2024-01-22', '2024-01-01'),

    -- User B: active in weeks 0 and 1 only
    ('user_b', '2024-01-02', '2024-01-01'),
    ('user_b', '2024-01-08', '2024-01-01'),

    -- User C: active in week 0 only
    ('user_c', '2024-01-03', '2024-01-01'),

    -- User D: active in weeks 0, 1, 2, and 3
    ('user_d', '2024-01-01', '2024-01-01'),
    ('user_d', '2024-01-10', '2024-01-01'),
    ('user_d', '2024-01-15', '2024-01-01'),
    ('user_d', '2024-01-23', '2024-01-01'),

    -- User E: different cohort (week of Jan 8), active in weeks 0 and 2
    ('user_e', '2024-01-08', '2024-01-08'),
    ('user_e', '2024-01-22', '2024-01-08');
```

### Analytical Query

DuckDB lists are **1-indexed**, so `retained[1]` is the week-0 anchor condition
and `retained[2]`..`retained[4]` are weeks 1 through 3:

```sql
-- Per-user retention array
WITH user_retention AS (
    SELECT
        user_id,
        cohort_week,
        retention(
            activity_date >= cohort_week
                AND activity_date < cohort_week + INTERVAL '7 days',
            activity_date >= cohort_week + INTERVAL '7 days'
                AND activity_date < cohort_week + INTERVAL '14 days',
            activity_date >= cohort_week + INTERVAL '14 days'
                AND activity_date < cohort_week + INTERVAL '21 days',
            activity_date >= cohort_week + INTERVAL '21 days'
                AND activity_date < cohort_week + INTERVAL '28 days'
        ) AS retained
    FROM saas_activity
    GROUP BY user_id, cohort_week
)
-- Aggregate retention rates per cohort
SELECT
    cohort_week,
    COUNT(*) AS cohort_size,
    SUM(CASE WHEN retained[1] THEN 1 ELSE 0 END) AS week_0,
    SUM(CASE WHEN retained[2] THEN 1 ELSE 0 END) AS week_1,
    SUM(CASE WHEN retained[3] THEN 1 ELSE 0 END) AS week_2,
    SUM(CASE WHEN retained[4] THEN 1 ELSE 0 END) AS week_3,
    ROUND(100.0 * SUM(CASE WHEN retained[2] THEN 1 ELSE 0 END) /
        NULLIF(SUM(CASE WHEN retained[1] THEN 1 ELSE 0 END), 0), 1)
        AS week_1_pct,
    ROUND(100.0 * SUM(CASE WHEN retained[3] THEN 1 ELSE 0 END) /
        NULLIF(SUM(CASE WHEN retained[1] THEN 1 ELSE 0 END), 0), 1)
        AS week_2_pct,
    ROUND(100.0 * SUM(CASE WHEN retained[4] THEN 1 ELSE 0 END) /
        NULLIF(SUM(CASE WHEN retained[1] THEN 1 ELSE 0 END), 0), 1)
        AS week_3_pct
FROM user_retention
GROUP BY cohort_week
ORDER BY cohort_week;
```

### Expected Results

| cohort_week | cohort_size | week_0 | week_1 | week_2 | week_3 | week_1_pct | week_2_pct | week_3_pct |
|---|---|---|---|---|---|---|---|---|
| 2024-01-01 | 4 | 4 | 3 | 1 | 2 | 75.0 | 25.0 | 50.0 |
| 2024-01-08 | 1 | 1 | 0 | 1 | 0 | 0.0 | 100.0 | 0.0 |

### Interpretation

For the January 1 cohort (4 users):
- All 4 users were active in week 0.
- 3 of 4 (75.0%) returned in week 1 (users A, B, D).
- 1 of 4 (25.0%) was active in week 2 (user D).
- 2 of 4 (50.0%) returned in week 3 (users A, D).

[`retention`](./functions/retention.md) checks whether the anchor condition
(week 0) and each subsequent condition were both satisfied anywhere in the
user's group — in O(1) memory per user (a single `u32` bitmask).

---

## Web Analytics Session Analysis

### Problem

A web analytics team needs to segment user activity into sessions using a
30-minute inactivity threshold, then compute per-session and per-user
engagement metrics: page count, duration, bounce rate, and deterministic first
entry referrer.

### Sample Data

```sql
CREATE TABLE page_views (
    user_id    VARCHAR NOT NULL,
    event_time TIMESTAMP NOT NULL,
    page_url   VARCHAR NOT NULL,
    referrer   VARCHAR
);

INSERT INTO page_views VALUES
    -- User A: two distinct sessions
    ('user_a', '2024-01-15 10:00:00', '/home',     'google.com'),
    ('user_a', '2024-01-15 10:05:00', '/products',  NULL),
    ('user_a', '2024-01-15 10:08:00', '/product/1', NULL),
    ('user_a', '2024-01-15 10:25:00', '/cart',      NULL),
    -- 2-hour gap
    ('user_a', '2024-01-15 12:30:00', '/home',     'email-campaign'),
    ('user_a', '2024-01-15 12:35:00', '/products',  NULL),

    -- User B: single long session
    ('user_b', '2024-01-15 09:00:00', '/home',     'direct'),
    ('user_b', '2024-01-15 09:10:00', '/about',     NULL),
    ('user_b', '2024-01-15 09:15:00', '/pricing',   NULL),
    ('user_b', '2024-01-15 09:20:00', '/signup',    NULL),

    -- User C: three short bounce sessions
    ('user_c', '2024-01-15 08:00:00', '/home',     'google.com'),
    -- 45-minute gap
    ('user_c', '2024-01-15 08:45:00', '/home',     'google.com'),
    -- 1-hour gap
    ('user_c', '2024-01-15 09:45:00', '/blog/1',   'twitter.com');
```

### Analytical Query

Notice `arg_min(referrer, event_time)` rather than bare `FIRST(referrer)`: in
DuckDB, `FIRST()` without an explicit ordering depends on parallel scan order,
whereas `arg_min` deterministically picks the earliest event's referrer:

```sql
-- Step 1: Assign session IDs
WITH sessionized AS (
    SELECT
        user_id,
        event_time,
        page_url,
        referrer,
        sessionize(event_time, INTERVAL '30 minutes') OVER (
            PARTITION BY user_id ORDER BY event_time
        ) AS session_id
    FROM page_views
),
-- Step 2: Session-level metrics
session_metrics AS (
    SELECT
        user_id,
        session_id,
        COUNT(*) AS pages_viewed,
        MIN(event_time) AS session_start,
        MAX(event_time) AS session_end,
        EXTRACT(EPOCH FROM MAX(event_time) - MIN(event_time)) AS duration_seconds,
        arg_min(referrer, event_time) AS entry_referrer
    FROM sessionized
    GROUP BY user_id, session_id
)
-- Step 3: User-level summary
SELECT
    user_id,
    COUNT(*) AS total_sessions,
    ROUND(AVG(pages_viewed), 1) AS avg_pages_per_session,
    ROUND(AVG(duration_seconds), 0) AS avg_duration_seconds,
    SUM(CASE WHEN pages_viewed = 1 THEN 1 ELSE 0 END) AS bounce_sessions,
    arg_min(entry_referrer, session_start) AS first_referrer
FROM session_metrics
GROUP BY user_id
ORDER BY user_id;
```

### Expected Results

| user_id | total_sessions | avg_pages_per_session | avg_duration_seconds | bounce_sessions | first_referrer |
|---|---|---|---|---|---|
| user_a | 2 | 3.0 | 900 | 0 | google.com |
| user_b | 1 | 4.0 | 1200 | 0 | direct |
| user_c | 3 | 1.0 | 0 | 3 | google.com |

### Interpretation

- **User A** had 2 sessions: an engaged 25-minute browse (4 pages from
  `google.com`), followed after a 2-hour gap by a 5-minute return session from
  `email-campaign`.
- **User B** had 1 focused 20-minute session across 4 pages ending at
  `/signup`.
- **User C** had 3 single-page bounce sessions (0-second duration each),
  separated by 45-minute and 60-minute gaps.

---

## User Journey and Flow Analysis

### Problem

A product analytics team wants to discover what users do immediately after
navigating `Home` → `Product` (forward flow), and what page immediately
precedes `Checkout` (backward flow).

### Sample Data

```sql
CREATE TABLE navigation_events (
    user_id    VARCHAR NOT NULL,
    event_time TIMESTAMP NOT NULL,
    page       VARCHAR NOT NULL
);

INSERT INTO navigation_events VALUES
    -- User A: Home -> Product -> Cart -> Checkout -> Confirmation
    ('user_a', '2024-01-15 10:00:00', 'Home'),
    ('user_a', '2024-01-15 10:02:00', 'Product'),
    ('user_a', '2024-01-15 10:05:00', 'Cart'),
    ('user_a', '2024-01-15 10:08:00', 'Checkout'),
    ('user_a', '2024-01-15 10:10:00', 'Confirmation'),

    -- User B: Home -> Product -> Product -> Home (comparison browsing)
    ('user_b', '2024-01-15 11:00:00', 'Home'),
    ('user_b', '2024-01-15 11:03:00', 'Product'),
    ('user_b', '2024-01-15 11:07:00', 'Product'),
    ('user_b', '2024-01-15 11:10:00', 'Home'),

    -- User C: Home -> Product -> Cart -> Home (cart abandonment)
    ('user_c', '2024-01-15 14:00:00', 'Home'),
    ('user_c', '2024-01-15 14:05:00', 'Product'),
    ('user_c', '2024-01-15 14:08:00', 'Cart'),
    ('user_c', '2024-01-15 14:15:00', 'Home'),

    -- User D: Home -> Product -> Checkout (skipped cart)
    ('user_d', '2024-01-15 15:00:00', 'Home'),
    ('user_d', '2024-01-15 15:02:00', 'Product'),
    ('user_d', '2024-01-15 15:05:00', 'Checkout');
```

### Analytical Query: Forward Flow

```sql
-- What page do users visit after Home -> Product?
SELECT
    user_id,
    sequence_next_node(
        'forward',
        'first_match',
        event_time,
        page,
        page = 'Home',      -- base_condition: anchor on Home
        page = 'Home',      -- event1: match Home
        page = 'Product'    -- event2: then match Product
    ) AS next_page_after_product
FROM navigation_events
GROUP BY user_id
ORDER BY user_id;
```

### Expected Results (Forward)

| user_id | next_page_after_product |
|---|---|
| user_a | Cart |
| user_b | Product |
| user_c | Cart |
| user_d | Checkout |

### Analytical Query: Backward Flow

```sql
-- What page leads users to arrive at Checkout?
SELECT
    user_id,
    sequence_next_node(
        'backward',
        'first_match',
        event_time,
        page,
        page = 'Checkout',     -- base_condition: anchor on Checkout
        page = 'Checkout'      -- event1: match Checkout
    ) AS page_before_checkout
FROM navigation_events
WHERE user_id IN ('user_a', 'user_d')
GROUP BY user_id
ORDER BY user_id;
```

### Expected Results (Backward)

| user_id | page_before_checkout |
|---|---|
| user_a | Cart |
| user_d | Product |

### Aggregate Flow Distribution

```sql
-- Distribution: what do users do after Home -> Product?
WITH next_pages AS (
    SELECT
        sequence_next_node(
            'forward',
            'first_match',
            event_time,
            page,
            page = 'Home',
            page = 'Home',
            page = 'Product'
        ) AS next_page
    FROM navigation_events
    GROUP BY user_id
)
SELECT
    COALESCE(next_page, '(end of session)') AS destination_page,
    COUNT(*) AS user_count,
    ROUND(100.0 * COUNT(*) / SUM(COUNT(*)) OVER (), 1) AS pct
FROM next_pages
GROUP BY destination_page
ORDER BY user_count DESC, destination_page;
```

### Expected Results (Aggregate Distribution)

| destination_page | user_count | pct |
|---|---|---|
| Cart | 2 | 50.0 |
| Checkout | 1 | 25.0 |
| Product | 1 | 25.0 |

### Interpretation

After visiting `Home` → `Product`:
- **50%** proceed to `Cart` (users A and C) — the intended happy path.
- **25%** stay on `Product` pages (user B) — likely comparing items.
- **25%** jump straight to `Checkout` (user D) — express checkout behavior.

Backward analysis confirms `Cart` is the main predecessor to `Checkout`, while
express-checkout users arrive directly from `Product`.

---

## A/B Test Behavioral Analysis

### Problem

A growth team is evaluating a new onboarding flow. Rather than measuring only
binary conversion, they want a single-pass behavioral comparison across control
and treatment groups covering: funnel depth (`window_funnel`), total completion
time (`window_funnel_events`), per-step momentum (`sequence_match`), and
repeated tutorial completions (`sequence_count`).

### Sample Data

```sql
CREATE TABLE ab_test_events (
    user_id     VARCHAR NOT NULL,
    event_time  TIMESTAMP NOT NULL,
    event_type  VARCHAR NOT NULL,
    test_group  VARCHAR NOT NULL   -- 'control' or 'treatment'
);

INSERT INTO ab_test_events VALUES
    -- Control group: User A - completes onboarding slowly (60 min total)
    ('user_a', '2024-01-15 10:00:00', 'signup',          'control'),
    ('user_a', '2024-01-15 10:05:00', 'profile_setup',   'control'),
    ('user_a', '2024-01-15 10:30:00', 'tutorial_start',  'control'),
    ('user_a', '2024-01-15 10:45:00', 'tutorial_end',    'control'),
    ('user_a', '2024-01-15 11:00:00', 'first_action',    'control'),

    -- Control group: User B - drops off after tutorial_start
    ('user_b', '2024-01-15 11:00:00', 'signup',          'control'),
    ('user_b', '2024-01-15 11:10:00', 'profile_setup',   'control'),
    ('user_b', '2024-01-15 11:15:00', 'tutorial_start',  'control'),

    -- Control group: User C - signs up only
    ('user_c', '2024-01-15 12:00:00', 'signup',          'control'),

    -- Treatment group: User D - completes onboarding quickly (10 min total)
    ('user_d', '2024-01-15 10:00:00', 'signup',          'treatment'),
    ('user_d', '2024-01-15 10:02:00', 'profile_setup',   'treatment'),
    ('user_d', '2024-01-15 10:05:00', 'tutorial_start',  'treatment'),
    ('user_d', '2024-01-15 10:08:00', 'tutorial_end',    'treatment'),
    ('user_d', '2024-01-15 10:10:00', 'first_action',    'treatment'),

    -- Treatment group: User E - completes onboarding quickly (12 min total)
    ('user_e', '2024-01-15 13:00:00', 'signup',          'treatment'),
    ('user_e', '2024-01-15 13:03:00', 'profile_setup',   'treatment'),
    ('user_e', '2024-01-15 13:06:00', 'tutorial_start',  'treatment'),
    ('user_e', '2024-01-15 13:10:00', 'tutorial_end',    'treatment'),
    ('user_e', '2024-01-15 13:12:00', 'first_action',    'treatment'),

    -- Treatment group: User F - drops off after tutorial_end
    ('user_f', '2024-01-15 14:00:00', 'signup',          'treatment'),
    ('user_f', '2024-01-15 14:02:00', 'profile_setup',   'treatment'),
    ('user_f', '2024-01-15 14:04:00', 'tutorial_start',  'treatment'),
    ('user_f', '2024-01-15 14:07:00', 'tutorial_end',    'treatment');
```

### Analytical Query: Single-Scan Multi-Dimensional Comparison

Because all four behavioral functions share the same `GROUP BY user_id,
test_group`, compute them together in **one table scan** instead of scanning
and joining separate CTEs:

```sql
WITH user_metrics AS (
    SELECT
        user_id,
        test_group,
        -- Dimension 1: Funnel depth within 2 hours
        window_funnel(
            INTERVAL '2 hours', event_time,
            event_type = 'signup',
            event_type = 'profile_setup',
            event_type = 'tutorial_start',
            event_type = 'tutorial_end',
            event_type = 'first_action'
        ) AS funnel_step,
        -- Dimension 2: Exact step timestamps (1-indexed: [1]=signup, [5]=first_action)
        window_funnel_events(
            INTERVAL '2 hours', event_time,
            event_type = 'signup',
            event_type = 'profile_setup',
            event_type = 'tutorial_start',
            event_type = 'tutorial_end',
            event_type = 'first_action'
        ) AS step_timestamps,
        -- Dimension 3: Per-step momentum (every consecutive step gap <= 30 min)
        sequence_match(
            '(?1).*(?t<=1800)(?2).*(?t<=1800)(?3).*(?t<=1800)(?4).*(?t<=1800)(?5)',
            event_time,
            event_type = 'signup',
            event_type = 'profile_setup',
            event_type = 'tutorial_start',
            event_type = 'tutorial_end',
            event_type = 'first_action'
        ) AS fast_step_pace,
        -- Dimension 4: Completed tutorial cycles per user
        sequence_count(
            '(?1).*(?2)', event_time,
            event_type = 'tutorial_start',
            event_type = 'tutorial_end'
        ) AS tutorial_completions
    FROM ab_test_events
    GROUP BY user_id, test_group
)
SELECT
    test_group,
    COUNT(*) AS users,
    ROUND(AVG(funnel_step), 2) AS avg_funnel_depth,
    SUM(CASE WHEN funnel_step = 5 THEN 1 ELSE 0 END) AS completed_onboarding,
    ROUND(100.0 * SUM(CASE WHEN funnel_step = 5 THEN 1 ELSE 0 END) / COUNT(*), 1)
        AS completion_rate_pct,
    SUM(CASE WHEN fast_step_pace THEN 1 ELSE 0 END) AS fast_pace_completers,
    SUM(tutorial_completions) AS total_tutorial_completions,
    ROUND(AVG(
        CASE WHEN len(step_timestamps) = 5
             THEN EXTRACT(EPOCH FROM step_timestamps[5] - step_timestamps[1]) / 60.0
        END
    ), 1) AS avg_completion_min
FROM user_metrics
GROUP BY test_group
ORDER BY test_group;
```

### Expected Results

| test_group | users | avg_funnel_depth | completed_onboarding | completion_rate_pct | fast_pace_completers | total_tutorial_completions | avg_completion_min |
|---|---|---|---|---|---|---|---|
| control | 3 | 3.00 | 1 | 33.3 | 1 | 1 | 60.0 |
| treatment | 3 | 4.67 | 2 | 66.7 | 2 | 3 | 11.0 |

### Step-by-Step Funnel Comparison

```sql
-- Detailed funnel step distribution per group
WITH user_funnels AS (
    SELECT
        user_id,
        test_group,
        window_funnel(
            INTERVAL '2 hours',
            event_time,
            event_type = 'signup',
            event_type = 'profile_setup',
            event_type = 'tutorial_start',
            event_type = 'tutorial_end',
            event_type = 'first_action'
        ) AS step
    FROM ab_test_events
    GROUP BY user_id, test_group
)
SELECT
    test_group,
    step AS reached_step,
    COUNT(*) AS user_count
FROM user_funnels
GROUP BY test_group, step
ORDER BY test_group, step;
```

### Expected Results (Step Distribution)

| test_group | reached_step | user_count |
|---|---|---|
| control | 1 | 1 |
| control | 3 | 1 |
| control | 5 | 1 |
| treatment | 4 | 1 |
| treatment | 5 | 2 |

### Interpretation

The treatment group outperforms control across every behavioral dimension:

- **Funnel depth**: Average `4.67` steps vs. `3.00` — even the non-completing
  treatment user (F) finished the tutorial (`step 4`).
- **Completion rate**: `66.7%` vs. `33.3%` — twice the completion rate.
- **Total completion speed**: `window_funnel_events` exposes a **5.5× faster**
  end-to-end onboarding time (`11.0` min vs. `60.0` min). Meanwhile,
  `sequence_match` with `(?t<=1800)` measures **per-step momentum** (no gap
  between adjacent steps exceeded 30 minutes even for User A, whose longest gap
  was 25 minutes). For an end-to-end 30-minute threshold, use
  `window_funnel(INTERVAL '30 minutes', ...)`.
- **Engagement**: `sequence_count` confirms 3 tutorial completions in treatment
  versus 1 in control.

> **Time zones & nanosecond telemetry:** Every workflow above works identically
> on `DATE`, `TIMESTAMP_S`, `TIMESTAMP_MS`, `TIMESTAMPTZ` (UTC-safe across DST
> transitions), `TIMESTAMP_NS`, and (on DuckDB 2.0+) `TIMESTAMPTZ_NS` without
> casting — and `window_funnel_events` / `sequence_match_events` return the
> matching typed list (`TIMESTAMPTZ[]`, `TIMESTAMP_NS[]`, `TIMESTAMPTZ_NS[]`).
> See the [SQL Cookbook](./cookbook.md#time-zone-aware-and-nanosecond-telemetry)
> for an example.
