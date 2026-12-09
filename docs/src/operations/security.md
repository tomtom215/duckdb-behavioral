# Security & Supply Chain

This page documents the versioning contract, dependency policy, build integrity
controls, memory-safety/DoS hardening, and vulnerability reporting process for
`duckdb-behavioral`.

## Versioning

This project follows [Semantic Versioning](https://semver.org/) (SemVer).

**Version format:** `MAJOR.MINOR.PATCH` (e.g., `0.12.0`, `1.0.0`)

| Component | Bumped when |
|---|---|
| MAJOR | Breaking changes to SQL function signatures, return types, or behavior |
| MINOR | New functions, new modes, new pattern syntax operators, new timestamp types |
| PATCH | Bug fixes, performance improvements, documentation updates |

**Pre-1.0 policy:** While the version is `0.x.y`, MINOR bumps may include
breaking changes per [SemVer §4](https://semver.org/#spec-item-4).

**Version sources:** Four locations stay synchronized and are validated by
`release.yml` and `scripts/check-docs.py`:
- `Cargo.toml` (`version = "X.Y.Z"`) — plus matching pin in `fuzz/Cargo.lock`
- `description.yml` (`version: X.Y.Z`)
- `CHANGELOG.md` (a matching `[X.Y.Z]` release section)
- Git tag (`vX.Y.Z`)

## Dependency Audit

### Runtime Dependencies

The compiled `.duckdb_extension` binary has exactly **three** runtime
dependencies:

| Crate | Version | Purpose |
|---|---|---|
| `quack-rs` | `0.21.0` | Rust SDK for DuckDB loadable extensions — `entry_point_v2!` (`AbiPolicy::Strict` + `RegistrationPolicy::Transactional`), aggregate/scalar builders, inline `FfiState<T>`, vector I/O, panic-guard callback macros |
| `libduckdb-sys` | `1.20001.0` | DuckDB C API bindings (`default-features = false`, `loadable-extension`) |
| `smallvec` | `1.16.6` | Inline storage (`union` feature) for 1–2 event groups and stack-inline scratch buffers |

All dependency versions are locked in `Cargo.lock` and CI builds with
`--locked`.

### Dev-Only Dependencies

Used solely in tests and benchmarks — never compiled into the release extension
binary:

| Crate | Purpose |
|---|---|
| `quack-rs-tools` (`0.21.0`, `bundled-test-prebuilt` via feature `e2e`) | `AggregateTestHarness`, `MockRegistrar`, metadata stamping, `description.yml` validation, and `InMemoryDb` for `tests/extension_load.rs` (off by default so `cargo test --lib` links no C++ library) |
| `criterion` | Statistical microbenchmarking with 95% CIs |
| `proptest` | Property-based & differential oracle testing |

### License, Advisory & Source Policy (`deny.toml` + `fuzz/deny.toml`)

Both the root crate and the detached `fuzz/` crate are audited on every PR and
weekly via `cargo-deny` (`advisories`, `bans`, `licenses`, `sources`):

- **Allowed licenses (`unused-allowed-license = "deny"`):** `MIT`,
  `Apache-2.0`, `BSD-3-Clause`, `CDLA-Permissive-2.0`, `ISC`, `Unicode-3.0`,
  `Zlib` (plus one crate-scoped exception allowing `CC0-1.0` for `tiny-keccak`,
  a lockfile-only transitive entry under `ahash`'s never-enabled
  `compile-time-rng` feature).
- **Advisories:** `unmaintained = "all"`, `unsound = "all"`, `yanked = "deny"`.
  One scoped, dev-only ignore exists in `deny.toml` for `RUSTSEC-2026-0543`
  (reachable solely via `e2e → duckdb → arrow → chrono 0.4.45`, completely
  unreachable from the release `cdylib`).
- **Sources & bans:** `wildcards = "deny"` (except `allow-wildcard-paths = true`
  in `fuzz/deny.toml` for the local `path = ".."` crate), `unknown-registry = "deny"`,
  `unknown-git = "deny"`, allowing only `crates.io`.

## Build Integrity & Supply Chain Controls

### Reproducible Release Profile

```toml
[profile.release]
opt-level = 3
lto = true             # Full link-time optimization
codegen-units = 1      # Single codegen unit
overflow-checks = true # Catch integer overflow even in release builds
panic = "unwind"       # Required: quack-rs converts callback panics to SQL errors
strip = true           # Strip debug symbols
```

### Supply Chain Hardening

- **Stable C API enforcement:** `QUACK_RS_REQUIRE_STRICT_ABI=1` at compile time
  plus `scripts/check-stable-api.py` on the built binary verify every called C
  API slot remains inside DuckDB's 357-slot stable prefix (`v1.2.0`).
- **Transactional registration:** `RegistrationPolicy::Transactional` ensures
  a load failure rolls back partially registered functions.
- **Uncached, gated release builds:** Stable releases must be commits on `main`
  with a passing `CI Gate` check run, built with Cargo caching disabled so no
  pull-request cache can influence an attested binary, and verified to leave
  `Cargo.lock` unmodified.
- **Workflow hardening:** Every GitHub Action `uses:` is commit-SHA-pinned,
  Dependabot enforces a 7-day release cooldown, `actionlint` and `zizmor
  --offline --min-severity medium .github` run in CI, and inputs reach shell
  steps exclusively via `env:`.
- **Provenance & checksums:** Every release archive ships with `SHA256SUMS.txt`
  and a GitHub build provenance attestation (`actions/attest-build-provenance`
  v4.2.2, SHA-pinned).

### Verification

```bash
# Verify downloaded archive checksum (ignores platforms you did not download)
sha256sum -c --ignore-missing SHA256SUMS.txt

# Verify GitHub build provenance attestation (requires gh CLI)
gh attestation verify behavioral-v0.12.0-linux_amd64.tar.gz \
  --repo tomtom215/duckdb-behavioral
```

## Code Safety & DoS Hardening

### Unsafe Code Confinement & Sanitizers

All hand-written `unsafe` code is confined to the 10 files in `src/ffi/` (plus
`quack_rs::entry_point_v2!` in `src/lib.rs`). All business logic modules run
under `unsafe_code = "deny"`. Crate-wide lints deny
`clippy::undocumented_unsafe_blocks` and
`clippy::multiple_unsafe_ops_per_block`, requiring a single operation and a
`// SAFETY:` justification on every block.

- Raw handles enter checked wrappers in `src/ffi/view.rs` (`Chunk`, `States<T>`,
  `Output<K>`); `read_string_slot` avoids reading uninitialized inline tail
  bytes, `try_read_str` validates UTF-8 safely without panicking, and
  `ListOutput::push` enforces DuckDB's `2^28` element limit while writing child
  slots individually.
- Every PR runs **Miri** (Stacked Borrows & uninit-byte checks on core + FFI
  layout tests), **ASan/LSan** (`detect_leaks=1`), **4 libFuzzer targets**
  (`parse`, `sequence`, `funnel`, `next_node`), and **CodeQL**
  (`security-and-quality`).

### Algorithmic DoS & Resource-Exhaustion Hardening

- **Pattern engine bounds:** Patterns are capped at **1,024 steps** and
  **64 KiB** raw UTF-8 input, and evaluated by a non-backtracking **O(s · n)**
  matcher (no exponential backtracking or ReDoS).
- **Fallible allocation & non-allocating OOM errors:** Large event/scratch
  allocations use `try_reserve` and return static, non-allocating `out of
  memory` SQL errors rather than aborting the host DuckDB process.
- **Bounded error formatting:** Invalid mode strings, patterns, and
  direction/base arguments are truncated safely via `quote_truncated` (60-char
  cap) so giant untrusted strings cannot blow up error buffers.
- **No network or filesystem access:** The extension performs zero network I/O
  and zero filesystem I/O at runtime, operating purely on DuckDB columnar
  vectors in memory.

## Extension Loading Security

Community installs (`INSTALL behavioral FROM community; LOAD behavioral;`) are
signed and verified automatically by DuckDB's extension signing infrastructure.
Locally built or GitHub Release binaries are unsigned and require enabling
unsigned extensions **at database open time** (`duckdb -unsigned` or
`config={"allow_unsigned_extensions": "true"}`; `SET allow_unsigned_extensions`
cannot be toggled mid-session). DuckDB refuses raw shared libraries and loads
only `.duckdb_extension` files carrying a valid metadata footer.

## Reporting Vulnerabilities

Report a suspected security vulnerability privately through a
[GitHub Security Advisory](https://github.com/tomtom215/duckdb-behavioral/security/advisories/new)
— do not open a public issue. Ordinary bugs (wrong results, crashes on valid
SQL) belong in a regular
[GitHub Issue](https://github.com/tomtom215/duckdb-behavioral/issues).
