<p align="center">
  <img class="logo-light" src="images/banner.svg" alt="duckdb-behavioral — Behavioral Analytics for DuckDB" width="560">
  <img class="logo-dark" src="images/banner-dark.svg" alt="duckdb-behavioral — Behavioral Analytics for DuckDB" width="560">
</p>

<div class="badges">
<a href="https://github.com/tomtom215/duckdb-behavioral/actions/workflows/ci.yml"><img src="https://github.com/tomtom215/duckdb-behavioral/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
<a href="https://github.com/tomtom215/duckdb-behavioral/releases/latest"><img src="https://img.shields.io/github/v/release/tomtom215/duckdb-behavioral?label=release&color=blue" alt="Latest Release"></a>
<a href="https://duckdb.org/community_extensions/extensions/behavioral.html"><img src="https://img.shields.io/badge/DuckDB-Community%20Extension-FFF000?logo=duckdb&logoColor=000" alt="DuckDB Community Extension"></a>
<a href="https://github.com/tomtom215/duckdb-behavioral/blob/main/LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="License: MIT"></a>
<a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/MSRV-1.88-blue.svg" alt="MSRV: 1.88"></a>
</div>

# duckdb-behavioral

**ClickHouse-compatible behavioral analytics for DuckDB — sessionization,
conversion funnels, retention cohorts, event sequence pattern matching, and
user-journey flow analysis in pure SQL over tables, Parquet, and JSON.**

`duckdb-behavioral` is a native loadable DuckDB extension written in Rust that
brings [ClickHouse-style behavioral analytics functions](https://clickhouse.com/docs/en/sql-reference/aggregate-functions/parametric-functions)
to DuckDB `1.3.2` through `2.0.1 LTS`. It ships **eight aggregate functions
plus the `behavioral_version()` diagnostic scalar** — all six ClickHouse
behavioral functions differentially tested against ClickHouse `26.10` (with
five documented deliberate differences) plus `sessionize` and
`window_funnel_events` — backed by an inline-arena Rust core benchmarked up to
100 million real ClickBench rows in SQL and 1 billion events in Criterion.rs.

No external cluster, no ETL pipeline, no extra services. Install from DuckDB
Community Extensions, query Parquet or local tables directly, and get answers
in milliseconds.

---

## What Can You Do With This?

### Session Analysis

Break a continuous stream of events into logical sessions based on inactivity
gaps. Measure session count per user, session duration, bounce rate, and
session-level attribution.

```sql
SELECT user_id, event_time,
  sessionize(event_time, INTERVAL '30 minutes') OVER (
    PARTITION BY user_id ORDER BY event_time
  ) AS session_id
FROM events;
```

### Conversion Funnels

Track how far users progress through a multi-step conversion funnel (page view,
add to cart, checkout, purchase) within a time window — or extract the exact
step timestamps with `window_funnel_events` to measure step-to-step latency.

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'checkout',
    event_type = 'purchase'
  ) AS furthest_step
FROM events
GROUP BY user_id;
```

### Retention Cohorts

Measure whether users active in an anchor cohort period returned in subsequent
periods. Build cohort retention triangles directly in SQL with O(1) memory per
group.

```sql
-- activity_month and cohort_month are month-truncated DATE values (e.g. DATE_TRUNC('month', ...))
SELECT user_id, cohort_month,
  retention(
    activity_month = cohort_month,
    activity_month = cohort_month + INTERVAL '1 month',
    activity_month = cohort_month + INTERVAL '2 months',
    activity_month = cohort_month + INTERVAL '3 months'
  ) AS retained
FROM user_activity
GROUP BY user_id, cohort_month;
```

### Event Sequence Pattern Matching

Detect complex behavioral patterns using a mini-regex over event conditions
with arbitrary wildcards and time constraints. Find users who viewed a product
and purchased within one hour — with any number of intervening events.

```sql
SELECT user_id,
  sequence_match('(?1).*(?t<=3600)(?2)', event_time,
    event_type = 'view',
    event_type = 'purchase'
  ) AS converted_within_hour
FROM events
GROUP BY user_id;
```

### User Journey / Flow Analysis

Discover what users do *after* (or *before*) a specific behavioral sequence.
The inner query computes one next page per user; the outer query counts users
per destination (without the inner `GROUP BY user_id`, all users' events would
form one sequence).

```sql
SELECT next_page, COUNT(*) AS user_count
FROM (
  SELECT user_id,
    sequence_next_node('forward', 'first_match', event_time, page,
      page = 'Home', page = 'Home', page = 'Product') AS next_page
  FROM events
  GROUP BY user_id
)
GROUP BY next_page
ORDER BY user_count DESC;
```

---

## Quick Installation

### Community Extension (Recommended)

Available in the [DuckDB Community Extensions](https://github.com/duckdb/community-extensions)
repository for DuckDB 1.4.4+ on Linux, macOS, and Windows x86_64:

```sql
INSTALL behavioral FROM community;
LOAD behavioral;
```

No build tools, compilation, or `-unsigned` flag required. Prebuilt,
provenance-attested archives are also published on
[GitHub Releases](https://github.com/tomtom215/duckdb-behavioral/releases)
(Linux builds target glibc 2.34+).

### From Source

```bash
git clone --recurse-submodules https://github.com/tomtom215/duckdb-behavioral.git
cd duckdb-behavioral
make configure release   # cargo build --release + metadata footer
```

This produces `build/release/behavioral.duckdb_extension`. DuckDB only loads
files ending in `.duckdb_extension` that carry its metadata footer, so the raw
`target/release/libbehavioral.so` (`.dylib` on macOS, `behavioral.dll` on
Windows) cannot be loaded directly. Locally built extensions are unsigned, so
start DuckDB with `-unsigned`:

```bash
duckdb -unsigned -c "LOAD 'build/release/behavioral.duckdb_extension'; SELECT behavioral_version();"
```

For platform details, client library snippets (Python, Node.js, dbt),
troubleshooting, and a complete worked example, see
[Installation & Quick Start](./getting-started.md).

---

## Functions

### Choosing the Right Function

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'primaryColor': '#ffffff', 'primaryTextColor': '#1a1a1a', 'primaryBorderColor': '#333333', 'lineColor': '#333333', 'secondaryColor': '#f5f5f5', 'tertiaryColor': '#e0e0e0', 'textColor': '#1a1a1a'}}}%%
flowchart TD
    Q{What do you want<br/>to analyze?}
    Q -->|"Break events<br/>into sessions"| S["sessionize"]
    Q -->|"Did users come<br/>back over time?"| R["retention"]
    Q -->|"How far through<br/>a multi-step flow?"| WF["window_funnel"]
    WF -->|"When did each<br/>step happen?"| WFE["window_funnel_events"]
    Q -->|"Did a specific<br/>event pattern occur?"| SM{Need details?}
    SM -->|"Yes/No answer"| SEQ["sequence_match"]
    SM -->|"How many times?"| SC["sequence_count"]
    SM -->|"When did each<br/>step happen?"| SME["sequence_match_events"]
    Q -->|"What happened<br/>next/before?"| SNN["sequence_next_node"]

    style Q fill:#ffffff,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style S fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style R fill:#d9d9d9,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style WF fill:#f0f0f0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style WFE fill:#f0f0f0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SM fill:#ffffff,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SEQ fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SC fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SME fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SNN fill:#d9d9d9,stroke:#333333,stroke-width:2px,color:#1a1a1a
```

Eight aggregate functions plus one diagnostic scalar:

| Function | Type | Returns | Description |
|---|---|---|---|
| [`sessionize`](./functions/sessionize.md) | Aggregate (used with `OVER (ORDER BY ...)`) | `BIGINT` | Assigns 1-based session IDs based on inactivity gaps |
| [`retention`](./functions/retention.md) | Aggregate | `BOOLEAN[]` | Cohort retention analysis |
| [`window_funnel`](./functions/window-funnel.md) | Aggregate | `INTEGER` | Conversion funnel step tracking (6 combinable modes) |
| [`window_funnel_events`](./functions/window-funnel-events.md) | Aggregate | `TIMESTAMP[]`\* | Timestamps of the best funnel chain |
| [`sequence_match`](./functions/sequence-match.md) | Aggregate | `BOOLEAN` | Regex-like pattern matching over event sequences |
| [`sequence_count`](./functions/sequence-count.md) | Aggregate | `BIGINT` | Count non-overlapping pattern matches |
| [`sequence_match_events`](./functions/sequence-match-events.md) | Aggregate | `TIMESTAMP[]`\* | Return matched condition timestamps |
| [`sequence_next_node`](./functions/sequence-next-node.md) | Aggregate | `VARCHAR` | Next or previous event value after a pattern match |
| [`behavioral_version`](./functions/behavioral-version.md) | Scalar | `VARCHAR` | Version of the loaded extension (e.g. `'0.12.0'`) |

\* **`*_events` return types & supported timestamps:** Every timestamp-bearing
function registers native overloads for `DATE`, `TIMESTAMP_S`, `TIMESTAMP_MS`,
`TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS` (all DuckDB 1.3.2+ releases), and
dynamically probed `TIMESTAMPTZ_NS` on DuckDB 2.0+. `window_funnel_events` and
`sequence_match_events` preserve the exact list element type for `TIMESTAMP[]`,
`TIMESTAMPTZ[]`, `TIMESTAMP_NS[]`, and `TIMESTAMPTZ_NS[]` (`DATE`,
`TIMESTAMP_S`, and `TIMESTAMP_MS` return `TIMESTAMP[]` to preserve the full
±290,000-year microsecond range).

**Condition limits:** `window_funnel` and `window_funnel_events` accept 1 to 32
conditions; `retention`, `sequence_match`, `sequence_count`, and
`sequence_match_events` accept 2 to 32; `sequence_next_node` accepts a base
condition plus 1 to 32 event conditions (ClickHouse allows up to 64 for
`sequenceNextNode`). See [ClickHouse Compatibility](./internals/clickhouse-compatibility.md)
for the full parity matrix.

---

## Performance & Architecture

Measured numbers — Criterion.rs microbenchmarks (with 95% confidence intervals),
end-to-end 10M-row SQL timings from `scripts/bench-sql.sh`, and real-data
[ClickBench `hits`](./internals/hits-benchmark.md) comparisons against plain
SQL and ClickHouse `26.12.1` — are published with full machine, build, and
methodology notes on the [Performance](./internals/performance.md) and
[ClickBench `hits` Benchmark](./internals/hits-benchmark.md) pages.

Key systems-level design choices that drive throughput and low memory footprint:

- **Inline aggregate states (`24–104 B` `FfiState<T>`)** — all five aggregate
  states fit directly inside DuckDB's aggregate state arena with no outer
  `Box<T>` pointer chase, and event-collecting functions keep 1–2 event groups
  entirely off the Rust heap via `SmallVec<[T; 2]>`.
- **Cache-dense event layouts** — 16-byte `Copy` `Event` (`i64` timestamp +
  `u32` bitmask, four per cache line) for funnels and sequences; 24-byte `Copy`
  `StoredEvent` packing UTF-8 values `<= 10 B` directly inline for
  `sequence_next_node`.
- **O(1) combine & bitmask short-circuits** — `sessionize` (56 B inline) and
  `retention` (24 B inline) combine in O(1); `window_funnel`, `sequence_*`, and
  `sequence_next_node` track `seen_conditions` / `has_anchor` in existing
  struct padding to reject impossible groups in O(1) without sorting.
- **Lock-free pattern interning & O(s · n) sequence matcher** — short SQL
  patterns (`<= 128 B`) resolve to a 2-byte `pattern_slot: u16` with zero
  cross-core atomic RMWs; common shapes dispatch to bit-parallel Shift-And or
  linear scans; general patterns run in worst-case O(s · n) time via gap
  normalization and monotonic two-pointer gate cursors (no iteration cap).
- **O(n) `sequence_next_node` selection & presorted skip** — `sequence_next_node`
  finds its anchor and top-K chain in O(n) without sorting the full group;
  event-collecting functions verify `(timestamp, conditions)` order in O(n) and
  skip `pdqsort` whenever input is already ordered.

For trade-offs, operational caveats (such as DuckDB's `GROUP BY ... LIMIT`
early-stop behavior and running window frames), see the
[FAQ](./faq.md#scaling-and-memory).

---

## Engineering Highlights

This project demonstrates systems programming, database internals, algorithm
design, empirical performance engineering, and release hardening. See the
[Engineering Overview](./engineering.md) for the full technical deep dive.

| Area | Highlights |
|---|---|
| **Language & Safety** | Pure Rust core with `unsafe` confined to the FFI boundary (`src/ffi/`, 10 files). Aggregate callbacks wrapped by `quack-rs` `aggregate_*_callback!` macros that convert panics to SQL errors; overflow checks enabled even in release builds (`overflow-checks = true`). Zero warnings under `clippy::pedantic`, `nursery`, and `cargo`. |
| **Testing Rigor** | 610 unit tests (including 45 property tests via `proptest`), 44 in-process integration tests that `LOAD` the built extension, 1 doc-test, 102 directives (68 result-checked queries + 34 statements) across 8 sqllogictest files, Miri + ASan/LSan + 4-target PR fuzz smoke, differential testing against ClickHouse `26.10`, and 93.9% mutation detection rate (`cargo-mutants`, v0.10.0 audit). |
| **Performance** | 26 documented optimization sessions in [PERF.md](https://github.com/tomtom215/duckdb-behavioral/blob/main/PERF.md) with Criterion.rs 95% confidence intervals, interleaved SQL A/B benchmarks up to 100M real ClickBench rows, a 1-billion-event `sessionize_update` benchmark, and six documented negative results. |
| **Algorithm Design** | Recursive descent pattern parser, parse-time `PreparedPattern` fast-path classification, O(s · n) feasibility-then-greedy matcher differentially verified against a backtracking oracle, O(n) anchor + top-K `sequence_next_node` selection, and Kuhn maximum matching for `strict_once` timestamp ties. |
| **Database Internals** | Stable DuckDB C API (`v1.2.0`, 76 of 357 stable slots) via [quack-rs](https://crates.io/crates/quack-rs) with `EntryPointOptions` (Strict ABI + Transactional registration). Variadic function sets register 31 overloads for `retention`, 186/217 each for `sequence_match`/`sequence_count`/`sequence_match_events`, 384/448 each for `window_funnel`/`window_funnel_events`, 192/224 for `sequence_next_node`, 6/7 for `sessionize`, and 1 for `behavioral_version` — **1,556 overloads on DuckDB 1.x / 1,810 on DuckDB 2.0+**. One binary loads across DuckDB `1.3.2` through `2.0.1 LTS`. |
| **CI/CD & Supply Chain** | 14 CI jobs (Linux/macOS/Windows tests, Miri, ASan/LSan, fuzz smoke, 4 cross-compile checks, `cargo-deny`, `zizmor`, `actionlint`, `check-docs.py`), 4-platform provenance-attested release builds gated on CI-green `main` commits, SemVer tag validation, and MSRV `1.88` verification. |
| **Feature Completeness** | All six ClickHouse behavioral functions (differentially tested against ClickHouse `26.10`) plus `sessionize` and `window_funnel_events`: 6 combinable funnel modes, 32-condition bitmasks, 7 native timestamp types, and time-constrained pattern syntax. |

---

## Documentation

| Section | Contents |
|---|---|
| [Installation & Quick Start](./getting-started.md) | Community install, source builds, client snippets, worked e-commerce analysis |
| [Function Reference](./functions/sessionize.md) | Complete reference for all 8 aggregate functions + `behavioral_version()` |
| [Use Cases](./use-cases.md) | Five end-to-end real-world workflows with verified SQL and expected tables |
| [SQL Cookbook](./cookbook.md) | 25+ copy-paste SQL recipes for funnels, sessions, cohorts, patterns, and Parquet |
| [Quick Reference](./quick-reference.md) | One-page cheat sheet for signatures, modes, pattern syntax, NULLs, and limits |
| [FAQ](./faq.md) | Installation, NULLs, timestamps, memory/scaling, known limitations, and integrations |
| [Interactive Demo](https://tomtom215.github.io/duckdb-behavioral/demo.html) | Browser showcase of git-mining & product analytics queries with verified output |
| [Engineering Overview](./engineering.md) | Systems design, testing pyramid, optimization methodology, and FFI architecture |
| [Architecture](./internals/architecture.md) | Module layout, inline state sizing, pattern engine, and safe FFI views |
| [Performance](./internals/performance.md) | Criterion baselines, end-to-end SQL benchmarks, complexity, and optimization log |
| [ClickBench `hits` Benchmark](./internals/hits-benchmark.md) | Real-data 10M & 100M web-analytics benchmarks vs plain SQL and ClickHouse `26.12` |
| [ClickHouse Compatibility](./internals/clickhouse-compatibility.md) | Syntax translation, semantic parity matrix, and five documented differences |
| [CI/CD & Release Pipeline](./operations/ci-cd.md) | Workflow architecture, multi-version E2E matrix, and release automation |
| [Security & Supply Chain](./operations/security.md) | Dependency policy, ABI enforcement, DoS hardening, and attestation verification |
| [Benchmarking Methodology](./operations/benchmarking.md) | Reproducing Criterion, `bench-sql.sh`, and ClickBench `hits` measurements |
| [Contributing](./contributing.md) | Local development setup, quality gates, and pull request checklist |

---

## Requirements

- **DuckDB 1.3.2 or later** (built against 2.0.1 LTS; stable C API, so one binary serves every release CI checks: 1.3.2, 1.4.4, 1.4.5, 1.5.0, 1.5.6, 2.0.0, 2.0.1)
- **Rust 1.88+** (MSRV; `rust-toolchain.toml` pins `1.100.1`) and a C toolchain/linker (`gcc`, `clang`, or MSVC) for building from source
- Python 3 and `make` for `make configure release` (stamps the metadata footer)

## Source Code

The source code is available at
[github.com/tomtom215/duckdb-behavioral](https://github.com/tomtom215/duckdb-behavioral).

## License

MIT
