# Contributing

The complete contributor guide lives in
[`CONTRIBUTING.md`](https://github.com/tomtom215/duckdb-behavioral/blob/main/CONTRIBUTING.md)
in the repository root (development setup, quality checks, adding a function,
testing and benchmark expectations, and the pull request checklist). Keeping it
in one canonical file ensures it never drifts out of sync.

## Quick Start for Contributors

```bash
git clone --recurse-submodules https://github.com/tomtom215/duckdb-behavioral.git
cd duckdb-behavioral

# Fast inner loop (unit tests + proptests, no libduckdb required)
cargo test --lib
./scripts/check.sh --quick

# Full local test suite (unit + 44 in-process DuckDB LOAD integration tests)
DUCKDB_DOWNLOAD_LIB=1 cargo test --all-features

# Full local CI quality suite (tools not installed are skipped; CI runs all)
./scripts/check.sh
```

## Related Pages

- [Architecture](./internals/architecture.md) — module layout, inline arena states, pattern engine, and safe FFI views
- [CI/CD](./operations/ci-cd.md) — exact workflow jobs, multi-version E2E matrix, and release pipeline
- [Benchmarking Methodology](./operations/benchmarking.md) — Criterion, `bench-sql.sh`, and ClickBench `hits` protocols
- [Performance](./internals/performance.md) — current baselines and 26-session optimization history
- [Security & Supply Chain](./operations/security.md) — `unsafe` confinement, dependency policy, and ABI checks
