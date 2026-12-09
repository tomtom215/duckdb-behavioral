# behavioral_version

Diagnostic scalar function that returns the semantic version string of the
loaded `behavioral` extension.

## Signature

```
behavioral_version() -> VARCHAR
```

**Parameters:** None.

**Returns:** `VARCHAR` -- the loaded extension crate version (for example, `'0.12.0'`).

## Usage

```sql
LOAD behavioral;
SELECT behavioral_version() AS version;
```

```text
┌─────────┐
│ version │
│ varchar │
├─────────┤
│ 0.12.0  │
└─────────┘
```

Useful for confirming that the expected extension build is loaded in notebooks,
CI checks, dbt runs, and bug reports:

```sql
SELECT version() AS duckdb_version,
       behavioral_version() AS behavioral_version;
```

## Behavior

- Pure zero-argument scalar function returning the compile-time
  `CARGO_PKG_VERSION` string embedded in the binary.
- Safe to call in any SQL expression, view, or health check; never returns `NULL`.

## Errors & NULL Handling

Takes no arguments and never fails. Passing any argument raises a DuckDB binder
error.

## Implementation

Registered as a single 0-argument `ScalarFunction` overload (`src/ffi/version.rs`),
bringing the extension's total registered SQL overload count to **1,556** on
DuckDB 1.x and **1,810** on DuckDB 2.0+.

## See Also

- [Installation & Quick Start](../getting-started.md) -- installing and verifying the extension
- [Quick Reference](../quick-reference.md) -- all 9 functions at a glance
