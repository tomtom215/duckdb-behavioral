# Installation & Quick Start

This guide walks you through installing `duckdb-behavioral`, loading it into
DuckDB across CLI and client libraries, verifying the installation, and running
a complete five-step behavioral analysis from scratch.

---

## Installation

### Option 1: Community Extension (Recommended)

`duckdb-behavioral` is published in the
[DuckDB Community Extensions](https://github.com/duckdb/community-extensions)
repository for DuckDB **1.4.4+** on Linux (`linux_amd64`, `linux_arm64`),
macOS (`osx_amd64`, `osx_arm64`), and Windows (`windows_amd64`):

```sql
INSTALL behavioral FROM community;
LOAD behavioral;
```

No build tools, compilation, or `-unsigned` flag required. This works from any
native DuckDB client (CLI, Python, Node.js, Java, Go, R, dbt).

> **Platform scope:** WebAssembly (`wasm_*`), musl Linux, and Windows MinGW are
> not distributed through the community channel; see [FAQ: WASM](./faq.md#can-i-use-the-extension-in-duckdbs-wasm-or-http-client).

### Option 2: Prebuilt GitHub Release Archives

Every tagged release publishes prebuilt `.duckdb_extension` archives with
SHA-256 checksums and GitHub build provenance attestations on the
[Releases](https://github.com/tomtom215/duckdb-behavioral/releases) page
(`linux_amd64`, `linux_arm64`, `osx_amd64`, `osx_arm64`). Linux binaries
target **glibc 2.34+** (Ubuntu 22.04+, Debian 12+, RHEL 9+); Windows users
should install via the Community Extension above or build from source. Because
release archives are not community-signed by DuckDB Labs, load them with
`-unsigned` (see [Security & Supply Chain](./operations/security.md#verification)
to verify checksums and attestations).

### Option 3: Build from Source

Building from source works on any supported platform (including DuckDB 1.3.2+)
and gives you the latest commit from `main`.

**Prerequisites:**

- Rust 1.88 or later (`rustup` recommended; `rust-toolchain.toml` pins `1.100.1` for repository development)
- A C toolchain/linker (`gcc`, `clang`, or MSVC) for linking the `cdylib`
- Python 3 and `make` (for `make configure release`, which stamps the metadata footer)
- DuckDB CLI v1.3.2 or later (CI checks v1.3.2, v1.4.4, v1.4.5, v1.5.0, v1.5.6, v2.0.0 and v2.0.1)

**Build steps:**

```bash
# Clone the repository (with the extension-ci-tools submodule)
git clone --recurse-submodules https://github.com/tomtom215/duckdb-behavioral.git
cd duckdb-behavioral

# Build in release mode and append the DuckDB metadata footer
make configure release
```

This produces `build/release/behavioral.duckdb_extension`, ready to `LOAD`.

`cargo build --release --lib` alone produces `target/release/libbehavioral.so`
(`.dylib` on macOS, `behavioral.dll` on Windows), which DuckDB refuses to load:
it only accepts files ending in `.duckdb_extension` that carry the metadata
footer. To build and stamp the footer by hand instead of using `make`:

```bash
# Initialize the submodule (first time only)
git submodule update --init --recursive

# Build the release cdylib (keep DUCKDB_DOWNLOAD_LIB=0 so libduckdb-sys stays header-only)
DUCKDB_DOWNLOAD_LIB=0 cargo build --release --lib --locked

# Stamp the DuckDB C API metadata footer into behavioral.duckdb_extension
python3 extension-ci-tools/scripts/append_extension_metadata.py \
  -l target/release/libbehavioral.so -n behavioral \
  -p linux_amd64 -dv v1.2.0 -ev v0.12.0 \
  -o /tmp/behavioral.duckdb_extension
```

> **Platform note:** Replace `linux_amd64` with your platform identifier
> (`linux_arm64`, `osx_amd64`, `osx_arm64`, `windows_amd64`), and replace
> `libbehavioral.so` with `libbehavioral.dylib` on macOS or `behavioral.dll` on
> Windows.
>
> **Version note:** `-dv v1.2.0` is the DuckDB *C API* version, not a DuckDB
> release. The extension uses only the stable C API (`C_STRUCT`), so one build
> loads into any DuckDB release whose C API is v1.2.0 or newer (`1.3.2`–`2.0.1 LTS`+).
> Do not pass `--abi-type C_STRUCT_UNSTABLE`: that pins the binary to the
> single release named by `-dv`.

---

## Loading the Extension

### From the Community Extension (Recommended)

**DuckDB CLI:**

```sql
INSTALL behavioral FROM community;
LOAD behavioral;
```

**Python (`duckdb`):**

```python
import duckdb

conn = duckdb.connect()
conn.execute("INSTALL behavioral FROM community")
conn.execute("LOAD behavioral")
```

**Node.js (`@duckdb/node-api`):**

```javascript
import { DuckDBInstance } from '@duckdb/node-api';

const instance = await DuckDBInstance.create(':memory:');
const connection = await instance.connect();
await connection.run('INSTALL behavioral FROM community');
await connection.run('LOAD behavioral');
```

**dbt (`profiles.yml` with `dbt-duckdb`):**

```yaml
my_project:
  target: dev
  outputs:
    dev:
      type: duckdb
      path: ':memory:'
      extensions:
        - name: behavioral
          repo: community
```

### From a Local Build

```bash
# The -unsigned flag is required for locally-built extensions
duckdb -unsigned
```

Then inside the DuckDB prompt:

```sql
LOAD 'build/release/behavioral.duckdb_extension';  -- from `make configure release`
-- or, if you stamped the footer by hand:
LOAD '/tmp/behavioral.duckdb_extension';
```

#### One-liner

```bash
duckdb -unsigned -c "LOAD 'build/release/behavioral.duckdb_extension'; SELECT behavioral_version();"
```

#### From a DuckDB Client Library

```python
import duckdb

conn = duckdb.connect(config={"allow_unsigned_extensions": "true"})
conn.execute("LOAD 'build/release/behavioral.duckdb_extension'")
```

Once loaded, all eight aggregate functions are available in the current
session: `sessionize`, `retention`, `window_funnel`, `window_funnel_events`,
`sequence_match`, `sequence_count`, `sequence_match_events`, and
`sequence_next_node`, plus the `behavioral_version()` diagnostic scalar.

---

## Verifying the Installation

Run these minimal queries to confirm every function family is working:

```sql
-- Loaded extension version (e.g. '0.12.0')
SELECT behavioral_version();

-- Sessionize: returns session IDs 1, 1, 2 (50-minute gap starts session 2)
SELECT ts, sessionize(ts, INTERVAL '30 minutes') OVER (ORDER BY ts) AS session_id
FROM (VALUES (TIMESTAMP '2024-01-01 10:00:00'),
             (TIMESTAMP '2024-01-01 10:10:00'),
             (TIMESTAMP '2024-01-01 11:00:00')) AS t(ts);

-- Retention: returns [true, false]
SELECT retention(true, false);

-- Window funnel & window_funnel_events: returns 1 and ['2024-01-01 00:00:00']
SELECT window_funnel(INTERVAL '1 hour', TIMESTAMP '2024-01-01', true, false) AS step,
       window_funnel_events(INTERVAL '1 hour', TIMESTAMP '2024-01-01', true, false) AS step_ts;

-- Sequence match / count / next node over two events: returns true, 1, 'checkout'
SELECT sequence_match('(?1).*(?2)', ts, a, b) AS matched,
       sequence_count('(?1).*(?2)', ts, a, b) AS cnt,
       sequence_next_node('forward', 'first_match', ts, page, a, a) AS next_page
FROM (VALUES (TIMESTAMP '2024-01-01 10:00:00', 'cart',     true,  false),
             (TIMESTAMP '2024-01-01 10:05:00', 'checkout', false, true)) AS t(ts, page, a, b);
```

A single event cannot fill two pattern steps, so
`sequence_match('(?1).*(?2)', TIMESTAMP '2024-01-01', true, true)` returns
`false` (and `sequence_count` returns `0`).

You can also verify all nine functions registered cleanly by querying DuckDB's
function catalog:

```sql
SELECT function_name FROM duckdb_functions()
WHERE function_name IN (
  'sessionize', 'retention', 'window_funnel', 'window_funnel_events',
  'sequence_match', 'sequence_count',
  'sequence_match_events', 'sequence_next_node', 'behavioral_version'
)
GROUP BY function_name
ORDER BY function_name;
```

This returns all nine function names (eight aggregate functions plus
`behavioral_version()`).

---

## Your First Analysis

This walkthrough creates a small e-commerce dataset and demonstrates all five
core capabilities: sessions, funnels, retention, pattern matching, and
next-node user flow.

### Step 1: Create Sample Data

```sql
-- Create an events table with typical e-commerce data
CREATE TABLE events AS SELECT * FROM (VALUES
  (1, TIMESTAMP '2024-01-15 09:00:00', 'page_view',    'Home'),
  (1, TIMESTAMP '2024-01-15 09:05:00', 'page_view',    'Product'),
  (1, TIMESTAMP '2024-01-15 09:08:00', 'add_to_cart',  'Product'),
  (1, TIMESTAMP '2024-01-15 09:12:00', 'checkout',     'Cart'),
  (1, TIMESTAMP '2024-01-15 09:15:00', 'purchase',     'Checkout'),
  (2, TIMESTAMP '2024-01-15 10:00:00', 'page_view',    'Home'),
  (2, TIMESTAMP '2024-01-15 10:10:00', 'page_view',    'Product'),
  (2, TIMESTAMP '2024-01-15 10:20:00', 'add_to_cart',  'Product'),
  (2, TIMESTAMP '2024-01-15 14:00:00', 'page_view',    'Home'),
  (2, TIMESTAMP '2024-01-15 14:05:00', 'page_view',    'Product'),
  (3, TIMESTAMP '2024-01-15 11:00:00', 'page_view',    'Home'),
  (3, TIMESTAMP '2024-01-15 11:30:00', 'page_view',    'Blog'),
  (3, TIMESTAMP '2024-01-15 12:00:00', 'page_view',    'Home'),
  (3, TIMESTAMP '2024-01-16 09:00:00', 'page_view',    'Home'),
  (3, TIMESTAMP '2024-01-16 09:10:00', 'page_view',    'Product'),
  (3, TIMESTAMP '2024-01-16 09:15:00', 'add_to_cart',  'Product'),
  (3, TIMESTAMP '2024-01-16 09:20:00', 'checkout',     'Cart'),
  (3, TIMESTAMP '2024-01-16 09:25:00', 'purchase',     'Checkout')
) AS t(user_id, event_time, event_type, page);
```

### Step 2: Identify User Sessions

Break events into sessions using a 30-minute inactivity threshold:

```sql
SELECT user_id, event_time, event_type,
  sessionize(event_time, INTERVAL '30 minutes') OVER (
    PARTITION BY user_id ORDER BY event_time
  ) AS session_id
FROM events
ORDER BY user_id, event_time;
```

**What to expect:** User 1 has a single session (all events within 30 minutes).
User 2 has two sessions (the 3h 40m gap between 10:20 and 14:00 starts session
2). User 3 has two sessions: the three events on Jan 15 are exactly 30 minutes
apart (which does not exceed the threshold), and the overnight gap before
Jan 16 09:00 starts session 2.

### Step 3: Analyze the Conversion Funnel

Track how far each user progresses through the purchase funnel within a 1-hour
window:

```sql
SELECT user_id,
  window_funnel(INTERVAL '1 hour', event_time,
    event_type = 'page_view',
    event_type = 'add_to_cart',
    event_type = 'checkout',
    event_type = 'purchase'
  ) AS furthest_step
FROM events
GROUP BY user_id
ORDER BY user_id;
```

**What to expect:**

| user_id | furthest_step | Interpretation |
|---|---|---|
| 1 | 4 | Completed all steps (`page_view` → `add_to_cart` → `checkout` → `purchase`) |
| 2 | 2 | Reached `add_to_cart` but never checked out |
| 3 | 4 | Completed all steps (on the second day's session) |

### Step 4: Measure Day-Over-Day Retention

Check which users who visited on January 15 returned on January 16:

```sql
SELECT user_id,
  retention(
    event_time::DATE = DATE '2024-01-15',
    event_time::DATE = DATE '2024-01-16'
  ) AS retained_d0_d1
FROM events
GROUP BY user_id
ORDER BY user_id;
```

**What to expect:**

| user_id | retained_d0_d1 | Interpretation |
|---|---|---|
| 1 | `[true, false]` | Active Jan 15 only |
| 2 | `[true, false]` | Active Jan 15 only |
| 3 | `[true, true]` | Active Jan 15 and returned Jan 16 |

### Step 5: Detect Purchase Patterns & User Flow

Combine `sequence_match` (did they view and later purchase?) with
`sequence_next_node` (what page follows `Home` → `Product`?) in a single
`GROUP BY user_id` scan:

```sql
SELECT user_id,
  sequence_match('(?1).*(?2)', event_time,
    event_type = 'page_view',
    event_type = 'purchase'
  ) AS viewed_then_purchased,
  sequence_next_node('forward', 'first_match', event_time, page,
    page = 'Home',
    page = 'Home',
    page = 'Product'
  ) AS next_page_after_product
FROM events
GROUP BY user_id
ORDER BY user_id;
```

**What to expect:**

| user_id | viewed_then_purchased | next_page_after_product |
|---|---|---|
| 1 | `true` | `Product` |
| 2 | `false` | `Product` |
| 3 | `true` | `NULL` |

Users 1 and 3 both viewed a page and later purchased (`true`); User 2 never
purchased (`false`). For `sequence_next_node`, the function returns the `page`
value of the event immediately following the matched `Home` → `Product` chain.
For Users 1 and 2, that is the `add_to_cart` event on the `Product` page. With
`'first_match'`, the anchor is the first event satisfying `base_condition` and
`event1` (the first `Home` view), and the chain must match consecutive events.
User 3's first `Home` view is followed by `Blog`, so the chain fails and is not
retried at a later `Home` view — returning `NULL`.

---

## Troubleshooting

### Extension fails to load

**"file was built for DuckDB C API version '...' but we can only load extensions built for DuckDB C API '...'"**

The extension declares the minimum DuckDB C API version it needs (`v1.2.0`);
your DuckDB is older than that. Check your version with:

```bash
duckdb --version
```

**"The file was built specifically for DuckDB version '...'"**

The binary was stamped `C_STRUCT_UNSTABLE`, which pins it to one DuckDB
release. Re-append the metadata as shown above, without `--abi-type`.

**"... did not contain function "behavioral_init_c_api_v2" ..."**

The same stamp, seen by DuckDB 2.0+ (`v2.0.1 LTS`): there `C_STRUCT_UNSTABLE`
means the V2 C API, whose entry point this extension does not have. Re-append
the metadata without `--abi-type`.

**"... did not contain function "xyz_init_c_api" ... undefined symbol"**

DuckDB derives the entry point from the file name up to the first dot, so the
stamped file must be named `behavioral.duckdb_extension`.

**"... could not be loaded because its signature is either missing or invalid and unsigned extensions are disabled by configuration."**

This only applies to locally-built or GitHub Release binaries. If you installed
via `INSTALL behavioral FROM community`, the extension is already signed by
DuckDB Labs and this error should not occur.

For unsigned binaries, DuckDB requires enabling unsigned extensions **when
opening the database** (`SET allow_unsigned_extensions = true` cannot be
changed after startup on either DuckDB 1.x or 2.x):

```bash
# CLI flag
duckdb -unsigned
```

```python
# Python client
conn = duckdb.connect(config={"allow_unsigned_extensions": "true"})
```

**"IO Error: Extension ... not found."**

The path to the extension must be an absolute path or a path relative to the
DuckDB working directory. Verify the file exists:

```bash
ls -la build/release/behavioral.duckdb_extension
```

**"DuckDB extensions are files ending with '.duckdb_extension', loading different files is not possible"**

You pointed `LOAD` at the raw `libbehavioral.so` / `libbehavioral.dylib` /
`behavioral.dll`. Load the stamped `build/release/behavioral.duckdb_extension`
from `make configure release`, or run `append_extension_metadata.py` as shown
above.

**Platform mismatch**

An extension built for Linux cannot be loaded on macOS or Windows, and vice
versa. The extension must match the OS and CPU architecture of the DuckDB
process.

### Functions not found after loading

If `LOAD` succeeds but functions are not available, verify registration by
querying DuckDB's function catalog:

```sql
SELECT DISTINCT function_name
FROM duckdb_functions()
WHERE function_name IN ('sessionize', 'retention', 'window_funnel',
  'window_funnel_events', 'sequence_match', 'sequence_count',
  'sequence_match_events', 'sequence_next_node', 'behavioral_version')
ORDER BY function_name;
```

All eight aggregate functions and `behavioral_version` should appear (`1,556`
overloads on DuckDB 1.x or `1,810` on DuckDB 2.0+ with `TIMESTAMPTZ_NS`;
`SELECT count(*)` without `DISTINCT` returns that count). If some are missing,
check `SELECT behavioral_version();` and verify DuckDB is `v1.3.2` or newer.

### Query errors

**"Binder Error: No function matches the given name and argument types"**

This usually means the argument types do not match any registered overload.
Common causes:

- **Wrong argument order:** Each function has a specific parameter order. See
  the [Quick Reference](./quick-reference.md) or [Function Reference](./functions/sessionize.md).
- **Using `INTEGER` instead of `INTERVAL`:** The window/gap parameter for
  `sessionize`, `window_funnel`, and `window_funnel_events` must be a DuckDB
  `INTERVAL`, not an integer. Use `INTERVAL '1 hour'`, not `3600`.
- **Unsupported timestamp type:** Timestamp arguments accept `DATE`,
  `TIMESTAMP_S`, `TIMESTAMP_MS`, `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`,
  and (on DuckDB 2.0+) `TIMESTAMPTZ_NS`. Cast `VARCHAR` timestamps explicitly
  (`event_time::TIMESTAMP`).
- **Too few or too many boolean conditions:** `retention`, `sequence_match`,
  `sequence_count`, and `sequence_match_events` require 2–32 conditions;
  `window_funnel` and `window_funnel_events` require 1–32; `sequence_next_node`
  takes a base condition plus 1–32 event conditions.

**"NULL results when expecting values"**

- Rows with `NULL` timestamps are ignored by event-collecting functions (though
  configuration arguments on those rows are still validated for invalid or
  conflicting values); in `sessionize`, a `NULL` timestamp or gap emits `NULL`
  for that row without resetting the running session chain.
- Groups where every row has a `NULL` timestamp (or empty groups) return `NULL`
  for `sequence_match` / `sequence_count`, `[]` for `sequence_match_events` /
  `window_funnel_events` / `retention`, `0` for `window_funnel`, and `NULL` for
  `sequence_next_node`.
- `NULL` boolean conditions are treated as `false`.
- `sequence_next_node` returns `NULL` when no anchor matches, when the
  consecutive chain fails, when no adjacent event exists after the match, or
  when the adjacent event's value column is itself `NULL`.

### Build errors

**"error: linker 'cc' not found"**

Install a C compiler. On Ubuntu/Debian: `sudo apt install build-essential`.
On macOS: `xcode-select --install`. On Windows: Visual Studio Build Tools with
the C++ workload.

**Test build fails to link against `libduckdb`**

The unit tests (`cargo test --lib`) link nothing. The in-process extension-load
tests (feature `e2e`) load the built extension into a real DuckDB, so a bare
`cargo test --all-features` has no DuckDB library to link. Set
`DUCKDB_DOWNLOAD_LIB=1` to have `libduckdb-sys` download a prebuilt `libduckdb`
(cached in `target/duckdb-download/`), or point `DUCKDB_LIB_DIR` (plus
`LD_LIBRARY_PATH` on Linux) at an existing one. Conversely, do **not** set
`DUCKDB_DOWNLOAD_LIB=1` when running `--lib` or `--doc` builds without
`--all-features`.

---

## Running Tests

The extension includes 610 unit tests, 44 in-process integration tests
(`tests/extension_load.rs`), and 1 doc-test:

```bash
cargo test --lib                                  # unit tests alone (no libduckdb link)
DUCKDB_DOWNLOAD_LIB=1 cargo test --all-features   # unit + integration tests
```

The integration tests build the release `cdylib`, stamp it, and `LOAD` it into
an in-memory DuckDB, so a cold run takes about 20 seconds. Zero clippy
warnings are enforced:

```bash
DUCKDB_DOWNLOAD_LIB=1 cargo clippy --all-targets --all-features --locked -- -D warnings
```

## Running Benchmarks

Criterion.rs benchmarks cover the Rust state of every aggregate function, at
scales from 100 elements up to 1 billion (`sessionize_update`), 100 million
(most others), or 10 million (`sequence_next_node`):

```bash
# Run all benchmarks
cargo bench

# Run a specific benchmark group
cargo bench -- sessionize
cargo bench -- window_funnel
cargo bench -- sequence_match
```

For end-to-end SQL benchmarks (`scripts/bench-sql.sh` and ClickBench `hits`),
see [Benchmarking Methodology](./operations/benchmarking.md).

## Project Structure

```
src/
  lib.rs                  # Entry point via quack_rs::entry_point_v2! (Strict + Transactional)
  common/
    mod.rs
    config.rs             # Error messages for per-group constant arguments and out-of-memory
    event.rs              # Shared Event type (16-byte Copy bitmask)
    timestamp.rs          # Interval conversion + TimestampUnit (Micros / Nanos)
  pattern/
    mod.rs
    parser.rs             # Recursive descent pattern parser
    executor.rs           # PreparedPattern, lock-free interning, fast paths + O(s·n) matcher
    reference_nfa.rs      # Test-only: original backtracking search (oracle)
  sessionize.rs           # Session boundary tracking (48 B Copy state)
  retention.rs            # Bitmask-based cohort retention (u32 bitmask)
  window_funnel.rs        # Port of ClickHouse windowFunnel + mode flags + Kuhn strict_once
  sequence.rs             # Pattern matching state management (pattern_slot + seen_conditions)
  sequence_next_node.rs   # Next event value (24 B StoredEvent w/ <= 10 B inline + O(N) select)
  oracle_tests.rs         # Test-only: reference and invariance checks for every state
  ffi/
    mod.rs                # register_all() dispatcher + dynamic TIMESTAMPTZ_NS probe
    view.rs               # Safe views over DuckDB's raw handles (the only unsafe constructors)
    sessionize.rs         # Sessionize FFI callbacks
    retention.rs          # Retention FFI callbacks
    window_funnel.rs      # Window funnel FFI callbacks
    window_funnel_events.rs   # Window funnel events FFI callbacks
    sequence.rs           # Sequence match/count FFI callbacks
    sequence_match_events.rs  # Sequence match events FFI callbacks
    sequence_next_node.rs     # Sequence next node FFI callbacks
    version.rs            # behavioral_version() scalar
```

For a detailed discussion of the architecture, see
[Architecture](./internals/architecture.md).

---

## Next Steps

- **[Function Reference](./functions/sessionize.md)** — detailed documentation
  for all nine functions, including every mode, edge case, and error message
- **[Use Cases](./use-cases.md)** — five complete real-world workflows with
  sample data and verified expected results
- **[SQL Cookbook](./cookbook.md)** — 25+ copy-paste SQL recipes for common
  analytics tasks and Parquet queries
- **[Quick Reference](./quick-reference.md)** — one-page cheat sheet for
  signatures, pattern syntax, NULL behavior, and limits
- **[Interactive Demo](https://tomtom215.github.io/duckdb-behavioral/demo.html)** —
  git-mining and product analytics showcase with verified results
- **[FAQ](./faq.md)** — answers on loading, timestamps, NULLs, scaling, and
  known limitations
- **[ClickHouse Compatibility](./internals/clickhouse-compatibility.md)** — syntax
  mapping and exact semantic parity matrix
- **[Contributing](./contributing.md)** — development setup, quality gates, and
  pull request workflow
