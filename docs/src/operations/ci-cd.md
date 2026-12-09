# CI/CD

The repository uses GitHub Actions for continuous integration, multi-version
DuckDB end-to-end testing, security scanning, documentation deployment, and
provenance-attested releases. All workflows live in `.github/workflows/`;
shared toolchain, caching, and prebuilt-`libduckdb` setup lives in the
composite action `.github/actions/setup-rust`.

## Workflows

### CI (`ci.yml`)

Triggered on every push to `main`, every pull request targeting `main`, and
manually via `workflow_dispatch`. Fourteen jobs enforce correctness, memory
safety, ABI stability, and hygiene. **CI Gate** is the single required status
check — it succeeds only when every job in its `needs` list succeeds (the
informational `coverage` job is intentionally outside `CI Gate` so required
merges do not wait for coverage instrumentation).

Every job sets `QUACK_RS_REQUIRE_STRICT_ABI=1` and passes `--locked` to
`cargo` (the only exception is `fuzz-smoke`, where `cargo fuzz` manages its
detached `fuzz/` manifest, whose lockfile consistency is verified by
`scripts/check-docs.py`). Jobs passing `--all-features` (`clippy`, `test`,
`msrv`, `coverage`) set `DUCKDB_DOWNLOAD_LIB=1` so the `e2e` feature links a
prebuilt `libduckdb`; jobs building `--lib` or `--doc` explicitly set
`DUCKDB_DOWNLOAD_LIB=0` so `libduckdb-sys` stays header-only. Pushes to `main`
are never cancelled; superseded pull-request runs are cancelled automatically.

| Job | Purpose | Command / Tool |
|---|---|---|
| **fmt** | Formatting check | `cargo fmt --all -- --check` |
| **clippy** | Zero-warning pedantic/nursery/cargo lints + type-checking every target (including benches) | `DUCKDB_DOWNLOAD_LIB=1 cargo clippy --all-targets --all-features --locked -- -D warnings` |
| **test** | 610 unit tests + 44 in-process integration tests + 1 doc-test on **Linux, macOS, and Windows** | `cargo nextest run --lib --tests --all-features --locked --profile ci`, then `DUCKDB_DOWNLOAD_LIB=0 cargo test --doc --locked` |
| **doc** | Zero-warning rustdoc check | `DUCKDB_DOWNLOAD_LIB=0 RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps --document-private-items --locked` |
| **msrv** | Minimum Supported Rust Version (`1.88`) | `setup-rust` (`toolchain: "1.88"`) + `DUCKDB_DOWNLOAD_LIB=1 cargo check --all-targets --all-features --locked` |
| **cross-check** | Verifies `--lib` compiles for targets without native E2E runners here (`wasm32-unknown-emscripten` not shipped; `osx_amd64` cross-built in `release.yml`; plus `x86_64-pc-windows-msvc` and `aarch64-unknown-linux-gnu`) | `DUCKDB_DOWNLOAD_LIB=0 cargo check --target <target> --lib --locked` |
| **miri** | Undefined behavior, uninitialized bytes, and Stacked Borrows on core + `MockRegistrar` + FFI string-slot & `validity_words` layout tests | `MIRIFLAGS="-Zmiri-disable-isolation" cargo miri test --lib --locked -- <module filters>` (nightly) |
| **asan** | Memory-safety and leak detection across the pure-Rust unit + property suite | `RUSTFLAGS="-Z sanitizer=address" ASAN_OPTIONS="allocator_may_return_null=1:detect_leaks=1" cargo test --target x86_64-unknown-linux-gnu --lib --locked` (nightly) |
| **fuzz-smoke** | 10-second per-target libFuzzer smoke on all 4 targets (`parse`, `sequence`, `funnel`, `next_node`) | `cargo fuzz run "$TARGET" -- -max_total_time=10 -timeout=5 -dict=fuzz/dict.txt` (nightly) |
| **deny** | Advisories, licenses, bans, and sources for **both** root crate and `fuzz/` (`--config fuzz/deny.toml`) | `EmbarkStudios/cargo-deny-action` |
| **hygiene** | Unused deps, spelling, workflow lint/security, shell scripts, SPDX headers, doc consistency | `cargo machete --with-metadata`, `typos`, `actionlint` (SHA-256 verified), `zizmor --offline --min-severity medium .github`, `shellcheck scripts/*.sh`, `scripts/add-spdx-headers.sh --check`, `python3 -I scripts/check-docs.py` |
| **coverage** | LCOV code coverage uploaded to Codecov (informational, `continue-on-error: true`) | `cargo llvm-cov nextest --all-features --locked --lcov` |
| **e2e** | Reusable `e2e.yml` workflow below | |
| **ci-gate** | Required status check gate | `jq -e 'all(.[]; .result == "success")'` over `toJSON(needs)` |

There is no `cargo-semver-checks` job because the crate is `publish = false`:
the SQL surface is the public API, enforced by exact overload-count assertions
in `tests/extension_load.rs`, `MockRegistrar` tests, and `scripts/compat-check.sh`.

**Pinned toolchain everywhere:** `rust-toolchain.toml` pins `1.100.1`. The
`setup-rust` composite action exports `RUSTUP_TOOLCHAIN` explicitly so MSRV
(`1.88`) and canary runs (`nightly`/`stable`/`beta`) genuinely override
`rust-toolchain.toml`. Only pushes to `main` save the Cargo cache; pull
requests restore read-only caches.

### E2E (`e2e.yml`)

A reusable workflow (`workflow_call` + `workflow_dispatch`) invoked by `ci.yml`.
Builds the extension through DuckDB's community Makefile and asserts behavior
across seven DuckDB releases:

| Step | What it verifies |
|---|---|
| `make configure release` + `git diff --exit-code -- Cargo.lock` | Builds and stamps the stable C API binary (`C_STRUCT`, C API `v1.2.0`) and confirms `make` did not silently alter `Cargo.lock` |
| `make test_release` | Passes all 8 SQL logic test files (102 directives: 68 result-checked queries + 34 statements) in DuckDB `2.0.1` |
| `scripts/check-stable-api.py` (Linux) | Confirms every called C API slot lies inside the 357-slot stable prefix of `duckdb_ext_api_v1` (76 of 548 used; highest 306) |
| `scripts/compat-check.sh` | Runs 25 asserted queries on every release (33 on DuckDB 2.x, adding `duckdb/duckdb#26109` crash shapes and `TIMESTAMPTZ_NS`), checking all 8 aggregates, `behavioral_version()`, error messages, exact overload counts (1,556 on 1.x / 1,810 on 2.0+), and 1-thread vs 4-thread determinism |

The `build` job executes on **Linux x86_64** and **macOS ARM64**; the `compat`
job then loads that exact Linux binary into DuckDB `v1.3.2`, `v1.4.4`, `v1.4.5`,
`v1.5.0`, `v1.5.6`, and `v2.0.0` (`v2.0.1` runs in `build`) to prove
single-binary compatibility.

### Scheduled (`scheduled.yml`)

Runs weekly (Mondays 04:23 UTC) and on demand (`workflow_dispatch`) to detect
upstream drift early:

| Job | What it checks |
|---|---|
| **advisories** | `cargo-deny check advisories` on both root `Cargo.toml` and `fuzz/Cargo.toml` (`--config fuzz/deny.toml`) |
| **toolchain** (`stable`, `beta`) | `cargo clippy --all-targets --all-features --locked -- -D warnings` + `cargo test --all-features --locked` on upcoming Rust releases |
| **latest-deps** | `cargo update` + `cargo test --all-features` (catches regressions for users building without `--locked`) |
| **duckdb-nightly** | Loads the stamped binary into `pip install --pre duckdb` via `scripts/nightly-smoke.py` |
| **fuzz** (`parse`, `sequence`, `funnel`, `next_node`) | 2 minutes per target (`-max_total_time=120 -timeout=5 -dict=fuzz/dict.txt`); uploads crashing artifacts on failure |

### CodeQL (`codeql.yml`)

Runs GitHub CodeQL (`security-and-quality` query suite for Rust) on pushes to
`main`, pull requests, and Mondays at 06:00 UTC (`security-events: write`).
Includes a pre-flight guard detecting conflicts with GitHub's Default Setup.

### Release (`release.yml`)

Triggered on `vX.Y.Z` tag pushes (or `workflow_dispatch` for an existing tag).
Full release steps and the community-extensions follow-up PR are in
[`RELEASING.md`](https://github.com/tomtom215/duckdb-behavioral/blob/main/RELEASING.md):

1. **validate**: Enforces SemVer format, confirms `Cargo.toml`,
   `description.yml`, and `CHANGELOG.md` agree on the version, and verifies
   stable tags (no `-` pre-release suffix) are ancestors of `main` with a
   passing `CI Gate` check run.
2. **build** (4 platforms, **no Cargo cache**): Runs `make configure release`,
   asserts `Cargo.lock` was unchanged, verifies architecture via `file`, runs
   `make test_release` + `scripts/compat-check.sh` on all three native runners
   (**Linux x86_64**, **Linux ARM64** natively on `ubuntu-24.04-arm`, and
   **macOS ARM64**; only `osx_amd64` is cross-compiled without running),
   packages `.tar.gz` + `SHA256SUMS.txt`, and generates a GitHub build
   provenance attestation (`actions/attest-build-provenance` v4.2.2,
   SHA-pinned).
3. **release**: Creates the GitHub Release with `CHANGELOG.md` notes, combined
   `SHA256SUMS.txt`, and all 4 platform archives.
4. **update-description-ref** *(stable tag pushes only — skipped on pre-releases
   and `workflow_dispatch`)*: Opens a pull request updating `description.yml`'s
   `repo.ref` on `main` to the tagged commit SHA without bypassing branch
   protection.

| Platform | Runner | Target | Native E2E? |
|---|---|---|---|
| Linux x86_64 | `ubuntu-latest` | `x86_64-unknown-linux-gnu` | Yes |
| Linux ARM64 | `ubuntu-24.04-arm` | `aarch64-unknown-linux-gnu` | Yes |
| macOS x86_64 | `macos-latest` | `x86_64-apple-darwin` | Cross-compiled |
| macOS ARM64 | `macos-latest` | `aarch64-apple-darwin` | Yes |

### Documentation Site (`pages.yml`)

Triggered on pushes to `main` and pull requests touching `docs/`, `demo/`,
`scripts/generate-seo.py`, or `.github/workflows/pages.yml` (plus
`workflow_dispatch`). Builds the mdBook (`mdbook 0.4.40` + `mdbook-mermaid
0.14.0`), copies `demo/index.html` → `docs/book/demo.html`, runs
`python3 -I scripts/generate-seo.py docs/book` (injecting canonical URLs,
`og:url`, `noindex` on `print.html`/`404.html`, `sitemap.xml`, and
`robots.txt`), and deploys to GitHub Pages on pushes to `main`.

### Dependabot (`.github/dependabot.yml`)

Weekly Monday updates with a **7-day cooldown** across four ecosystems:
- `github-actions` in `/` and `/.github/actions/setup-rust` (every `uses:` is
  commit-SHA-pinned)
- `cargo` in `/` (grouped dev dependencies; `libduckdb-sys` minor/major ignored
  until `quack-rs` widens its version range)
- `cargo` in `/fuzz` (root path dependencies `libduckdb-sys`, `quack-rs`,
  `smallvec` ignored to avoid lockfile drift)

## Reproducing CI Locally

```bash
# Run local CI quality checks in one command (tools not installed are skipped;
# CI enforces all of them)
./scripts/check.sh

# Or run individual gates directly
cargo test --lib --locked                                       # 610 unit tests, no libduckdb
DUCKDB_DOWNLOAD_LIB=1 cargo test --all-features --locked        # + 44 integration tests
DUCKDB_DOWNLOAD_LIB=0 cargo test --doc --locked                 # 1 doc-test
DUCKDB_DOWNLOAD_LIB=1 cargo clippy --all-targets --all-features --locked -- -D warnings
cargo fmt --all -- --check
DUCKDB_DOWNLOAD_LIB=0 RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps --document-private-items --locked
cargo deny --all-features check advisories bans licenses sources
cargo deny --manifest-path fuzz/Cargo.toml --all-features --config fuzz/deny.toml check advisories bans licenses sources
python3 -I scripts/check-docs.py

# Build & verify the stamped extension (requires extension-ci-tools submodule)
git submodule update --init --recursive
QUACK_RS_REQUIRE_STRICT_ABI=1 make configure release
make test_release
scripts/compat-check.sh "$(command -v duckdb)" build/release/behavioral.duckdb_extension
```
