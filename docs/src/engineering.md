# Engineering Overview

This page provides a technical summary of the engineering decisions, quality
standards, and design trade-offs that underpin `duckdb-behavioral`. It is
intended for technical evaluators, contributors, and anyone seeking to
understand the depth and rigor of this project.

---

## Project Scope

`duckdb-behavioral` is a loadable extension for [DuckDB](https://duckdb.org/)
that implements the complete set of behavioral analytics functions found in
[ClickHouse](https://clickhouse.com/), plus `sessionize`, `window_funnel_events`,
and `behavioral_version()`. The extension is written entirely in Rust, compiles
to a shared library (`.so` / `.dylib` / `.dll`) stamped with DuckDB's metadata
footer as a `.duckdb_extension` file, and integrates with DuckDB via the stable
C extension API (C API `v1.2.0` — 76 of 548 slots used, highest is 306, stable
prefix is 357 — loadable into DuckDB 1.3.2 through 2.0.1 LTS and later).

The project spans several distinct engineering disciplines:

| Discipline | Scope |
|---|---|
| **Systems programming** | Rust FFI, raw C API callbacks, inline-arena aggregate state management (`FfiState<T>`, 24–104 B), `unsafe` code confinement, Miri + ASan/LSan verification |
| **Database internals** | DuckDB's parallel hash aggregation and `WindowSegmentTree` windowing, 6-callback aggregate lifecycle (`state_size`, `init`, `update`, `combine`, `finalize`, `destroy`), columnar `DataChunk` and validity bitmap decoding |
| **Algorithm design** | Recursive descent parsing, O(s · n) feasibility-then-greedy pattern matching, Kuhn maximum matching for `strict_once` ties, O(n) anchor + top-K `sequence_next_node` selection, bitmask retention, lock-free pattern interning |
| **Performance engineering** | Cache-aware data structures (`16 B` `Event`, `24 B` `StoredEvent` w/ 10 B inline values), Criterion.rs benchmarking with 95% CIs, real-data ClickBench `hits` profiling vs ClickHouse `26.12.1`, six documented negative results |
| **Software quality** | 610 unit tests, 44 in-process integration tests (real extension load), 1 doc-test, 8 sqllogictest files (102 directives: 68 result-checked queries + 34 statements) on the DuckDB CLI, 45 property tests (proptest), exhaustive differential oracles (`oracle_tests.rs` + ClickHouse `26.10`), Miri + ASan/LSan + 4-target PR fuzz smoke, 93.9% mutation detection rate (`cargo-mutants`, 0.10.0 audit), zero pedantic clippy warnings |
| **CI/CD and release engineering** | 14 CI jobs across Linux/macOS/Windows, 4-platform provenance-attested release builds gated on CI-green `main`, SemVer validation, uncached release builds, `cargo-deny` + `zizmor` + `actionlint` |
| **Technical writing** | mdBook documentation site with SEO/OpenGraph/sitemap, interactive demo, function reference pages, optimization history with measured data, and ClickHouse compatibility matrix |

---

## Architecture

### Separation of Concerns

The codebase enforces a strict separation between business logic and FFI
integration:

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'primaryColor': '#ffffff', 'primaryTextColor': '#1a1a1a', 'primaryBorderColor': '#333333', 'lineColor': '#333333', 'secondaryColor': '#f5f5f5', 'tertiaryColor': '#e0e0e0', 'textColor': '#1a1a1a', 'mainBkg': '#ffffff', 'clusterBkg': '#f5f5f5', 'clusterBorder': '#333333'}}}%%
graph TB
    subgraph "DuckDB Process"
        DDB[DuckDB Engine]
        EXEC["Parallel Hash Agg /<br/>WindowSegmentTree"]
    end

    subgraph "Extension Entry Point"
        EP["entry_point_v2! (Strict + Transactional)<br/>src/lib.rs"]
    end

    subgraph "FFI Bridge — src/ffi/ (10 files)"
        REG[mod.rs: register_all]
        VW[view.rs: safe views]
        FS[sessionize.rs]
        FR[retention.rs]
        FW[window_funnel.rs]
        FWE[window_funnel_events.rs]
        FQ[sequence.rs]
        FE[sequence_match_events.rs]
        FN[sequence_next_node.rs]
        FV[version.rs]
    end

    subgraph "Business Logic — Pure Safe Rust"
        SS[sessionize.rs]
        SR[retention.rs]
        SW[window_funnel.rs]
        SQ[sequence.rs]
        SN[sequence_next_node.rs]
        subgraph "Pattern Engine"
            PP[parser.rs]
            PE[executor.rs]
        end
        subgraph "Common"
            EV[event.rs — 16-byte Copy]
            TS[timestamp.rs]
            CF[config.rs]
        end
    end

    DDB -->|LOAD extension| EP
    EP --> REG
    REG --> FS & FR & FW & FWE & FQ & FE & FN & FV
    EXEC -->|6 lifecycle callbacks| FS & FR & FW & FWE & FQ & FE & FN
    FS & FR & FW & FWE & FQ & FE & FN --> VW
    FS --> SS
    FR --> SR
    FW --> SW
    FWE --> SW
    FQ --> SQ
    FE --> SQ
    FN --> SN
    SQ --> PP & PE
    SW & SQ --> EV
    SS & SW & SQ & SN --> TS
    SS & SW & SQ & SN --> CF

    style EP fill:#d9d9d9,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style DDB fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style EXEC fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style REG fill:#f0f0f0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style VW fill:#f0f0f0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style FS fill:#e0e0e0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style FR fill:#e0e0e0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style FW fill:#e0e0e0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style FWE fill:#e0e0e0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style FQ fill:#e0e0e0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style FE fill:#e0e0e0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style FN fill:#e0e0e0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style FV fill:#e0e0e0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SS fill:#f5f5f5,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SR fill:#f5f5f5,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SW fill:#f5f5f5,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SQ fill:#f5f5f5,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SN fill:#f5f5f5,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style PP fill:#ffffff,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style PE fill:#ffffff,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style EV fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style TS fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style CF fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
```

- **Business logic** (`src/*.rs`, `src/common/`, `src/pattern/`): Pure safe
  Rust. No FFI types, no `unsafe` blocks (`unsafe_code = "deny"`). All
  algorithmic work — pattern parsing, pattern matching, funnel search, retention
  bitmask logic, O(n) next-node selection — lives here. Its unit tests exercise
  Rust structs directly without linking `libduckdb`.

- **FFI bridge** (`src/ffi/`, 10 files): Confines all `unsafe` code. Raw DuckDB
  pointers enter safe checked views in `src/ffi/view.rs` (`Chunk`, `States<T>`,
  `Output<K>`), while each aggregate module wires the six lifecycle callbacks
  (`state_size`, `init`, `update`, `combine`, `finalize`, `destroy`);
  `version.rs` registers `behavioral_version()`. Update, combine, and finalize
  callbacks use `quack-rs`'s `aggregate_{update,combine,finalize}_callback!`
  macros to catch panics and surface them as SQL errors (`panic = "unwind"` in
  release). Every `unsafe` block is a single operation with a `// SAFETY:`
  comment enforced by clippy.

- **Entry point** (`src/lib.rs`): Uses `quack_rs::entry_point_v2!` configured
  with `EntryPointOptions` (`AbiPolicy::Strict` and `RegistrationPolicy::Transactional`)
  over the `Connection`/`Registrar` trait pattern. All 8 aggregate function
  sets register via `con.register_aggregate_set(builder)` and
  `behavioral_version` via `con.register_scalar(builder)` — testable in pure
  Rust via `MockRegistrar` under Miri.

### Why This Matters

- **Fast, isolated unit testing**: The 610 unit tests run in ~2 seconds with
  zero DuckDB linkage and execute under both Miri and ASan/LSan.
- **Safe DuckDB evolution**: Upgrading DuckDB releases requires updating
  `libduckdb-sys` and running E2E/compat verification while leaving core
  algorithms untouched.
- **Auditable unsafe scope**: Reviewers auditing memory safety only need to
  inspect `src/ffi/` (10 files).

---

## Testing Philosophy

### The Test Pyramid

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'primaryColor': '#ffffff', 'primaryTextColor': '#1a1a1a', 'primaryBorderColor': '#333333', 'lineColor': '#333333', 'secondaryColor': '#f5f5f5', 'tertiaryColor': '#e0e0e0', 'textColor': '#1a1a1a', 'clusterBkg': '#f5f5f5', 'clusterBorder': '#333333'}}}%%
graph TB
    subgraph "Complementary Test Levels"
        L4["Sanitizers, Fuzzing & Differential Oracles<br/>Miri + ASan/LSan + 4 libFuzzer targets<br/>ClickHouse 26.10 differential suite (57.6M seq results)"]
        L3["Mutation Testing<br/>93.9% detected (570/607, 0.10.0 audit)<br/>cargo-mutants"]
        L2["Integration + Multi-Version E2E<br/>44 in-process LOAD tests + 8 sqllogictest files<br/>7 DuckDB versions (1.3.2 through 2.0.1 LTS)"]
        L1["Unit Tests (610)<br/>State lifecycle, edge cases, combine correctness<br/>45 property tests (proptest), 67 mutation-guided, oracle_tests.rs"]
    end

    style L1 fill:#f5f5f5,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style L2 fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style L3 fill:#dcdcdc,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style L4 fill:#d0d0d0,stroke:#333333,stroke-width:2px,color:#1a1a1a
```

**Level 1: Unit Tests (610 tests + 1 doc-test)**

- **State lifecycle & edge cases** — empty state, single/batch update,
  `±infinity` boundaries, `i64::MIN`/`u32::MAX` overflow checks, invalid UTF-8
  and OOM paths, `MockRegistrar` registration counts.
- **Combine correctness** — empty/populated combinations, associativity, config
  propagation, non-mutation of shared `WindowSegmentTree` source states.
- **Property-based & oracle tests (45 property tests via `proptest` + `src/oracle_tests.rs`)** —
  order invariance, split/combine-tree invariance across every aggregate,
  exhaustive reference comparison for `window_funnel` (all 24 mode combinations,
  microseconds and nanoseconds), and differential verification of the O(s · n)
  sequence matcher against the backtracking oracle (`reference_nfa.rs`).
- **Mutation-testing-guided tests (67)** — targeted tests written to kill
  surviving mutants (51 from v0.4.x, 16 from v0.10.0).

**Level 2: In-Process Integration & Multi-Version E2E**

- **44 in-process integration tests (`tests/extension_load.rs`)** build the real
  release `cdylib`, stamp the metadata footer via `quack-rs-tools`, and `LOAD`
  it into `InMemoryDb::open_unsigned()` — verifying SQL execution, error
  messages, all 7 native timestamp types, `±infinity`, and parallel determinism.
- **8 sqllogictest files (102 directives — 68 result-checked queries + 34
  statements)** run via `make test_release`, plus `scripts/compat-check.sh`
  (25 asserted queries on every release, 33 on DuckDB 2.x) across DuckDB
  `1.3.2`, `1.4.4`, `1.4.5`, `1.5.0`, `1.5.6`, `2.0.0`, and `2.0.1`. Historically,
  E2E tests caught three FFI bugs that the entire unit suite missed (entry-point
  pointer arithmetic segfault, missing `duckdb_aggregate_function_set_name`,
  and missing config propagation in `combine`).

**Level 3: Mutation Testing (93.9% detected, 0.10.0 audit)**

`cargo-mutants` audited the 9 non-FFI modules and detected 570 of 607 viable
mutants (547 caught, 23 timed out); after adding targeted tests, re-running
`window_funnel.rs`, `sequence_next_node.rs`, and `pattern/parser.rs` caught 320
of 342 viable mutants, with the remaining 22 manually confirmed equivalent.

**Level 4: Sanitizers, Fuzzing & ClickHouse Differential Suite**

Every PR runs **Miri** (Stacked Borrows & uninit-byte checks including FFI
string-slot layout and `validity_words`), **ASan/LSan**, and a 4-target
**libFuzzer** smoke test (`parse`, `sequence`, `funnel`, `next_node`),
complemented by weekly 2-minute fuzz runs and 57.6M-cell differential testing
against ClickHouse `26.10.2.103`.

---

## Performance Engineering

### Methodology

Every performance claim in this repository is backed by either a Criterion.rs
microbenchmark (95% CI, 3+ runs), a fresh-process `scripts/bench-sql.sh` timing,
or a real-data ClickBench `hits` comparison (`scripts/bench-hits.py`), with
hardware and shared-host caveats stated explicitly and **six negative results**
reverted and documented honestly.

### Scale

| Function Class | Max Benchmark Scale | Constraint |
|---|---|---|
| O(1) state (`sessionize_update`) | **1 billion elements** | Compute-bound; 56 B inline `FfiState` |
| O(1) state (`retention_combine`) | **100 million states** | Current bench caps at 100M (1B measured once in Session 4); 24 B inline `FfiState` |
| Event-collecting (`window_funnel`, `sequence_*`) | **100 million elements** | 1.6 GB working set at 16 B/event |
| String-carrying (`sequence_next_node`) | **10 million elements** | 24 B `StoredEvent` (`<= 10 B` inline) + external bytes for `> 10 B` |

### Optimization History

26 optimization sessions recorded in `PERF.md` (Sessions 1 through 26), each
following a strict before/after measurement protocol. Selected highlights:

| Optimization | Improvement | Scale |
|---|---|---|
| Event bitmask (`Vec<bool>` → `u8` → `u32`) | 5–13× | All event functions |
| In-place combine (`O(N²)` → `O(N)`) | Up to **2,436×** | Combine chains at 10K states |
| Lazy matching & O(s · n) feasibility-then-greedy matcher | **1,961×** (and eliminated quadratic hangs) | `sequence_*` up to 10M+ events |
| `Arc<str>` → single byte buffer → **24 B `StoredEvent` (`<= 10 B` inline) + `SmallVec<[StoredEvent; 2]>`** | **1.64×–1.83×** (`3.42×` on 2-row groups) | `sequence_next_node` SQL (10M rows, Session 24) |
| Thread-local pattern cache, `PreparedPattern`, O(n) `sequence_next_node` selection, first-spill jump | **1.13×–1.29×** | `sequence_*` & `sequence_next_node` SQL (Session 25) |
| Lock-free `pattern_slot: u16` interning, zero-byte `seen_conditions` / `has_anchor` O(1) exits, read-only non-matching rows | **1.21×–1.59×** (`sequence_*` on 1.53M ClickBench users; **1.86×–3.02×** cumulative on `sequence_next_node` vs v0.11.0) | ClickBench `hits` 10M & `bench-sql.sh` (Session 26) |

**Six attempted optimizations were documented negative results:**

1. **LSD radix sort** (Session 7): 4.3× slower than `pdqsort` for 16-byte embedded-key structs due to scatter cache misses.
2. **Branchless `sessionize`** (Session 7): 5–10% slower; branch predictor hits ~99% on typical gap patterns.
3. **Separate `Vec<String>` string pool** (Session 9): 10–55% slower than `Arc<str>` due to dual-vector indirection (later superseded by contiguous byte buffer in v0.10.1 and inline `<= 10 B` `StoredEvent` in v0.12.0).
4. **Compiled pattern preservation on single-group combine** (Session 3): overlapping CIs in single-group Criterion (whereas across 1.53M parallel partial states in SQL, thread-local caching + lock-free `pattern_slot: u16` interning in Sessions 25–26 eliminated 12M–24M atomic RMWs for a 1.21×–1.59× real-world speedup).
5. **First-condition pre-check inside the NFA loop** (Session 11): 0–8% regression from extra branch overhead.
6. **`SmallVec<[Event; 4]>` inline widening** (Session 25): `+72.9 MB` (+19.5%) MaxRSS and `-9%` to `-13%` slowdown on 1M tiny groups and single-thread `strict_order` from `+32 B` hash-table slot bloat.

Full data and confidence intervals: [Performance](./internals/performance.md)
and [ClickBench `hits` Benchmark](./internals/hits-benchmark.md).

---

## Domain Significance

Behavioral analytics answers temporal sequence questions that standard SQL
aggregates cannot express cleanly or reliably:

- **Sessionization**: Partition event streams by inactivity gaps (web, mobile,
  IoT, developer commit histories).
- **Retention cohorts**: Measure N-period user return rates in O(1) memory per
  cohort member.
- **Conversion funnels**: Track ordered multi-step progress within sliding time
  windows across all possible start points (unlike naive `MIN(ts)` SQL queries
  that miss later valid attempts).
- **Event sequence patterns & next-node journeys**: Detect complex temporal
  motifs, count non-overlapping cycles, extract step latencies, and trace
  forward/backward user transitions in fraud detection, clinical trajectories,
  SRE incident analysis, and product analytics.

---

## Implementation Challenges

### DuckDB Aggregate Function Registration & Lifecycle

`duckdb-behavioral` builds on [quack-rs](https://crates.io/crates/quack-rs)
v0.21.0 (`AggregateFunctionSetBuilder`, `FfiState<T>`, `DataChunk`,
`VectorReader`/`VectorWriter`, `ListBuilder`, `LogicalType::try_new`, and
panic-guard callback macros). Each aggregate implements six lifecycle
callbacks:

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'primaryColor': '#f5f5f5', 'primaryTextColor': '#1a1a1a', 'primaryBorderColor': '#333333', 'lineColor': '#333333', 'secondaryColor': '#e8e8e8', 'tertiaryColor': '#e0e0e0', 'textColor': '#1a1a1a', 'noteBkgColor': '#e8e8e8', 'noteTextColor': '#1a1a1a', 'noteBorderColor': '#333333', 'labelTextColor': '#1a1a1a', 'transitionColor': '#333333'}}}%%
stateDiagram-v2
    [*] --> state_size: Query inline FfiState size
    state_size --> init: Initialize state in arena
    init --> update: Process DataChunk (up to 2,048 rows)
    update --> update: Next chunk
    update --> combine: Hash agg merge or WindowSegmentTree
    note right of combine
        Target may be zero-initialized.
        Source is read-only (shared in WindowSegmentTree).
        Must propagate ALL config fields.
    end note
    combine --> finalize: Produce output vector
    finalize --> destroy: Drop spilled buffers
    destroy --> [*]
```

```
state_size  -- Returns byte size of inline FfiState<T> (24–104 B)
init        -- Initializes a fresh T inline in DuckDB's aggregate state arena
update      -- Processes a DataChunk of up to 2,048 rows into target states
combine     -- Merges read-only source states into target states (hash agg / segment tree)
finalize    -- Writes final SQL results into the output vector
destroy     -- Drops each inline state in place, freeing any spilled Rust heap buffers
```

Because DuckDB's C API has no variadic aggregate registration, each function
registers one overload per `(arity, timestamp_type)` combination (6 native
timestamp types on DuckDB 1.x; 7 with dynamically probed `TIMESTAMPTZ_NS` on
DuckDB 2.0+):

| Function | Conditions | Overloads (DuckDB 1.x / 2.0+) |
|---|---|---|
| `retention` (no timestamp) | 2–32 | 31 |
| `sequence_match`, `sequence_count`, `sequence_match_events` | 2–32 | 186 / 217 each |
| `window_funnel`, `window_funnel_events` | 1–32, with and without mode `VARCHAR` | 384 / 448 each |
| `sequence_next_node` | base + 1–32 event conditions | 192 / 224 |
| `sessionize` | fixed 2 args | 6 / 7 |
| `behavioral_version` | scalar, 0 args | 1 |
| **Total** | | **1,556 / 1,810** |

### Pattern Engine

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'primaryColor': '#ffffff', 'primaryTextColor': '#1a1a1a', 'primaryBorderColor': '#333333', 'lineColor': '#333333', 'secondaryColor': '#f5f5f5', 'tertiaryColor': '#e0e0e0', 'textColor': '#1a1a1a'}}}%%
flowchart LR
    SQL["SQL Pattern<br/>'(?1).*(?t<=3600)(?2)'"] --> CACHE["TLS Cache /<br/>256-slot Intern Table<br/>(pattern_slot: u16)"]
    CACHE --> PARSE["Recursive Descent Parser<br/>(max 1,024 steps / 64 KiB)"]
    PARSE --> PREP["PreparedPattern<br/>Condition(0), AnyEvents,<br/>TimeConstraint(<=, 3600), Condition(1)<br/>+ required_mask"]
    PREP --> SEEN{"seen_conditions<br/>O(1) pre-check"}
    SEEN -->|Impossible| EARLY["O(1) Return<br/>false / 0 / []"]
    SEEN -->|Possible| CLASS{Pre-classified Plan}
    CLASS -->|"All adjacent"| FAST1["O(n) Shift-And<br/>Bit-Parallel"]
    CLASS -->|"Wildcard-separated"| FAST2["O(n) Linear<br/>Scan"]
    CLASS -->|"Time constraints<br/>or mixed"| GEN["O(s · n) Feasibility +<br/>two-pointer cursors<br/>(i32 DeltaBuf)"]

    style SQL fill:#e8e8e8,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style CACHE fill:#f0f0f0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style PARSE fill:#f5f5f5,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style PREP fill:#e0e0e0,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style SEEN fill:#ffffff,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style EARLY fill:#f5f5f5,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style CLASS fill:#ffffff,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style FAST1 fill:#f5f5f5,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style FAST2 fill:#f5f5f5,stroke:#333333,stroke-width:2px,color:#1a1a1a
    style GEN fill:#d9d9d9,stroke:#333333,stroke-width:2px,color:#1a1a1a
```

- **Parse-time `PreparedPattern` & lock-free interning**: Short patterns
  (`<= 128 B`, up to 256 per process) intern into a static `[OnceLock<InternedPattern>; 256]`
  table so every partial `SequenceState` stores only a 2-byte `pattern_slot: u16`
  (zero atomic refcount RMWs). Patterns are capped at 1,024 steps and 64 KiB
  raw UTF-8 input.
- **O(1) `seen_conditions` short-circuit**: Before sorting or scanning,
  `SequenceState` checks `seen_conditions` against `PreparedPattern::required_mask`
  (or `first_cond_bit` for `sequence_match_events`), rejecting impossible groups
  in O(1).
- **Pre-classified fast paths & O(s · n) general matcher**: Adjacent conditions
  dispatch to bit-parallel Shift-And; wildcard-separated conditions dispatch to
  a linear scan; all other patterns run gap normalization + backward feasibility
  with monotonic two-pointer gate cursors + greedy forward walk in worst-case
  O(s · n) time (using `Vec<i32>` `DeltaBuf` below `i32::MAX` events and two
  rolling bitsets for `sequence_match`).

### Combine Semantics in Parallel Aggregation & Windowing

Both DuckDB's parallel hash aggregator and its `WindowSegmentTree` combine
partial states into freshly zero-initialized targets — and `WindowSegmentTree`
may reuse the same `source` state across multiple frames/threads. Therefore
`combine` must (a) propagate every configuration field and (b) **never mutate
or swap `source`**.

---

## Quality Standards

| Metric | Value |
|---|---|
| Unit tests | 610 |
| Doc-tests | 1 |
| In-process integration tests | 44 (`tests/extension_load.rs`) |
| SQL logic tests | 8 files: 102 directives (68 result-checked queries + 34 statements) |
| Property tests | 45 property tests (proptest) |
| Mutation-guided tests | 67 |
| Mutation kill rate | 93.9% detected (570/607 viable, 0.10.0 audit of the non-FFI modules) |
| Clippy warnings | 0 (pedantic + nursery + cargo) |
| Unsafe code | Confined to `src/ffi/` (10 files); `unsafe_code = "deny"` everywhere else, clippy-enforced single-op + `// SAFETY:` |
| MSRV / pinned toolchain | MSRV Rust 1.88 (`rust-toolchain.toml` pins `1.100.1`) |
| Criterion benchmark files | 7 |
| Max benchmark scale | 1 billion elements (`sessionize_update`), 100M real ClickBench SQL rows |
| CI jobs | 14 (fmt, clippy, test on Linux/macOS/Windows, doc, MSRV, cross-check, miri, asan, fuzz-smoke, deny, hygiene, coverage, e2e, ci-gate) |
| Documented negative results | 6 (radix sort, branchless, string pool, single-group pattern preservation, first-condition pre-check, `SmallVec<[Event; 4]>`) |
| ClickHouse parity | Complete (all 6 ClickHouse behavioral functions, all modes, 32 conditions) + 2 extension aggregates + 1 diagnostic scalar (`behavioral_version`) |

---

## Technology Stack

| Layer | Technology | Purpose |
|---|---|---|
| Language | Rust (`1.100.1` pinned, MSRV `1.88`) | Memory safety, zero-cost abstractions, `unsafe` confinement |
| Database | DuckDB `2.0.1 LTS` (stable C API; loads into `1.3.2`+) | Analytical SQL engine, parallel hash agg & segment tree windowing |
| FFI | `quack-rs` `0.21.0` + `quack-rs-tools` `0.21.0` over `libduckdb-sys` `1.20001.0` | Aggregate registration, inline `FfiState`, callback macros, vector I/O, test/validation tooling |
| Inline collections | `smallvec` `1.16.6` (`union`) | Zero-heap storage for 1–2 event groups and stack-inline scratch buffers |
| Benchmarking | Criterion.rs `0.8`, `bench-sql.sh`, `bench-hits.py` | Microbenchmarks with 95% CIs + synthetic & ClickBench real-data SQL benchmarks |
| Verification | `proptest`, `cargo-mutants`, Miri, ASan/LSan, `cargo-fuzz`, ClickHouse `26.10` | Property, mutation, UB, sanitizer, fuzz, and differential testing |
| Documentation | mdBook + `mdbook-mermaid` + `generate-seo.py` | Static site with SEO, OpenGraph, sitemap, and `check-docs.py` consistency gate |
| CI/CD & Supply Chain | GitHub Actions, `cargo-deny`, `zizmor`, `actionlint`, `check-stable-api.py` | Multi-platform build, test, release, attestation, and 357-slot stable C API verification |
