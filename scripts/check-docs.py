#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)
"""Check that the documentation agrees with the repository. Offline, stdlib only.

Usage:
    python3 -I scripts/check-docs.py

The same facts are written in many files (test counts, the DuckDB releases CI
loads the build into, the demo page's results), and every release used to leave
some of them stale. This reads the facts from their source and fails on a
disagreement:

  * test counts: `#[test]` attributes in src/ and tests/extension_load.rs
    against every "N unit" / "N integration" mention, and the SQL logic test
    directive counts in test/sql;
  * the DuckDB releases in .github/workflows/e2e.yml against every doc line
    that lists the releases CI checks;
  * the `quack-rs` and `libduckdb-sys` versions pinned in Cargo.toml against
    every place the documentation names them as the current dependency;
  * that fuzz/Cargo.lock records the same crate version and pins;
  * relative links and #anchors in the Markdown files, and that every mdBook
    page is in SUMMARY.md;
  * demo/index.html's result tables against test/sql/git_mining.test.

CHANGELOG.md, PERF.md and LESSONS.md describe the past and are not checked for
counts. External URLs are not fetched.
"""

import collections
import pathlib
import re
import sys
import urllib.parse

ROOT = pathlib.Path(__file__).resolve().parent.parent
SITE = "https://duckdb-behavioral.com/"
LEGACY_SITE = "https://tomtom215.github.io/duckdb-behavioral"
problems: list[str] = []


def problem(message: str) -> None:
    problems.append(message)


def read(path: pathlib.Path) -> str:
    return path.read_text(encoding="utf-8")


def rel(path: pathlib.Path) -> str:
    return str(path.relative_to(ROOT))


# Files whose current claims are checked.
CURRENT_DOCS = [
    ROOT / name
    for name in (
        "README.md",
        "CLAUDE.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "RELEASING.md",
        "description.yml",
        ".github/PULL_REQUEST_TEMPLATE.md",
        "examples/README.md",
    )
] + sorted((ROOT / "docs/src").rglob("*.md"))


def numbered_lines(path: pathlib.Path):
    yield from enumerate(read(path).split("\n"), 1)


# ── Test counts ──────────────────────────────────────────────────────────

TEST_ATTRIBUTE = re.compile(r"^\s*#\[test\]", re.M)
unit = sum(len(TEST_ATTRIBUTE.findall(read(p))) for p in (ROOT / "src").rglob("*.rs"))
integration = len(TEST_ATTRIBUTE.findall(read(ROOT / "tests/extension_load.rs")))


def proptest_count(text: str) -> int:
    """`#[test]` attributes inside `proptest! { ... }` blocks."""
    total = 0
    for block in re.finditer(r"proptest!\s*\{", text):
        depth, end = 1, block.end()
        while depth and end < len(text):
            depth += {"{": 1, "}": -1}.get(text[end], 0)
            end += 1
        total += len(TEST_ATTRIBUTE.findall(text[block.end():end]))
    return total


property_tests = sum(proptest_count(read(p)) for p in (ROOT / "src").rglob("*.rs"))
queries = statements = 0
for test_file in (ROOT / "test/sql").glob("*.test"):
    text = read(test_file)
    queries += len(re.findall(r"^query", text, re.M))
    statements += len(re.findall(r"^statement", text, re.M))
directives = queries + statements

for doc in CURRENT_DOCS:
    for number, line in numbered_lines(doc):
        where = f"{rel(doc)}:{number}"
        for m in re.finditer(r"\b(\d{3})\s+unit", line):
            if int(m.group(1)) != unit:
                problem(f"{where}: says {m.group(1)} unit tests, the source has {unit}")
        for m in re.finditer(r"Unit Tests\s*\((\d{3})\)|\(now\s+(\d{3})\)", line):
            shown = int(m.group(1) or m.group(2))
            if shown != unit:
                problem(f"{where}: says {shown} unit tests, the source has {unit}")
        for m in re.finditer(r"\b(\d+)\s+(?:in-process )?integration", line):
            if int(m.group(1)) != integration:
                problem(
                    f"{where}: says {m.group(1)} integration tests, "
                    f"the source has {integration}"
                )
        # Table rows: "| Unit tests | 544, ..." and "| Integration tests | 33, ...".
        for label, expected, kind in (("Unit tests", unit, "unit"), ("Integration tests", integration, "integration")):
            m = re.search(rf"\|\s*{label}\s*\|\s*(\d+)", line)
            if m and int(m.group(1)) != expected:
                problem(f"{where}: says {m.group(1)} {kind} tests, the source has {expected}")
        for m in re.finditer(r"\b(\d+)\s+(?:property|proptest)\s+tests|\((\d+)\s+proptest\)", line):
            shown = int(m.group(1) or m.group(2))
            if shown != property_tests:
                problem(
                    f"{where}: says {shown} property tests, "
                    f"the source has {property_tests}"
                )
        for m in re.finditer(r"\b(\d+)\s+directives", line):
            if int(m.group(1)) != directives:
                problem(f"{where}: says {m.group(1)} directives, test/sql has {directives}")
        for m in re.finditer(r"\b(\d+)\s+result-checked queries", line):
            if int(m.group(1)) != queries:
                problem(
                    f"{where}: says {m.group(1)} result-checked queries, "
                    f"test/sql has {queries}"
                )

# compat-check.sh: the checks that run on every DuckDB release come before the
# block that runs only on 2.x (the crash shapes).
compat = read(ROOT / "scripts/compat-check.sh")
compat_pattern = re.compile(r"^\s*(?:check|check_error) [A-Za-z_-]+ ", re.M)
compat_all = len(compat_pattern.findall(compat))
compat_every_release = len(compat_pattern.findall(compat.split("# Query shapes that crash", 1)[0]))
for doc in CURRENT_DOCS:
    for number, line in numbered_lines(doc):
        for m in re.finditer(r"\b(\d+)\s+asserted queries", line):
            if int(m.group(1)) != compat_every_release:
                problem(
                    f"{rel(doc)}:{number}: says {m.group(1)} asserted queries, "
                    f"compat-check.sh runs {compat_every_release} on every release "
                    f"({compat_all} on 2.x)"
                )

# The release version appears in command-line examples; after a version bump
# they must follow it (RELEASING.md runs this script).
cargo_version = re.search(r'^version\s*=\s*"([^"]+)"', read(ROOT / "Cargo.toml"), re.M).group(1)
VERSIONED_EXAMPLE = re.compile(r"-ev v?(\d+\.\d+\.\d+)|behavioral-v(\d+\.\d+\.\d+)-|e\.g\. '(\d+\.\d+\.\d+)'")
for doc in CURRENT_DOCS:
    for number, line in numbered_lines(doc):
        for m in VERSIONED_EXAMPLE.finditer(line):
            shown = next(group for group in m.groups() if group)
            if shown != cargo_version:
                problem(f"{rel(doc)}:{number}: example uses version {shown}, Cargo.toml has {cargo_version}")

# The dependency versions are repeated in prose and tables (SECURITY.md, the
# engineering and architecture pages, CLAUDE.md). A mention of an older release
# as history ("since quack-rs 0.14.0") is allowed; every other mention must be
# the current requirement in Cargo.toml.
cargo_toml = read(ROOT / "Cargo.toml")


def cargo_dep_version(dep: str) -> str:
    m = re.search(
        rf'^{re.escape(dep)}\s*=\s*(?:"=?(\d+\.\d+\.\d+)"|\{{[^}}]*?version\s*=\s*"=?(\d+\.\d+\.\d+)")',
        cargo_toml,
        re.M,
    )
    if m is None:
        sys.exit(f"{dep} version not found in Cargo.toml")
    return m.group(1) or m.group(2)


PINS = {
    "quack-rs": cargo_dep_version("quack-rs"),
    "quack-rs-tools": cargo_dep_version("quack-rs-tools"),
    "libduckdb-sys": cargo_dep_version("libduckdb-sys"),
}
PIN_MENTION = {
    name: re.compile(
        rf"(?<!since )(?:\[{re.escape(name)}\]\([^)]*\)|{re.escape(name)})"
        r"`?\s*(?:\|\s*)?(?:=\s*)?`?\"?=?v?(\d+\.\d+\.\d+)"
    )
    for name in PINS
}
for doc in CURRENT_DOCS + [ROOT / "src/ffi/mod.rs"]:
    for number, line in numbered_lines(doc):
        for name, pattern in PIN_MENTION.items():
            for m in pattern.finditer(line):
                if m.group(1) != PINS[name]:
                    problem(f"{rel(doc)}:{number}: says {name} {m.group(1)}, Cargo.toml has {PINS[name]}")

# The fuzz crate depends on the root crate by path, so its detached lockfile
# records this crate's version and the pinned quack-rs and libduckdb-sys. CI runs
# `cargo fuzz` without --locked, which re-resolves silently and hides the drift.
fuzz_lock = read(ROOT / "fuzz/Cargo.lock")
for name, wanted in (
    ("duckdb-behavioral", cargo_version),
    ("quack-rs", PINS["quack-rs"]),
    ("libduckdb-sys", PINS["libduckdb-sys"]),
):
    entry = re.search(rf'^name = "{re.escape(name)}"\nversion = "([^"]+)"', fuzz_lock, re.M)
    if entry is None or entry.group(1) != wanted:
        problem(
            f"fuzz/Cargo.lock: records {name} {entry.group(1) if entry else 'nothing'}, "
            f"Cargo.toml says {wanted} (run `cargo update -p {name}` in fuzz/)"
        )

# ── DuckDB releases CI loads the build into ──────────────────────────────

e2e = read(ROOT / ".github/workflows/e2e.yml")
matrix = re.findall(r"v(\d+\.\d+\.\d+)", re.search(r"duckdb:\s*\[(.*?)\]", e2e, re.S).group(1))
primary = re.search(r'DUCKDB_VERSION:\s*"v(\d+\.\d+\.\d+)"', e2e).group(1)


def version_key(version: str):
    return tuple(int(part) for part in version.split("."))


ci_versions = sorted(set(matrix + [primary]), key=version_key)
for doc in CURRENT_DOCS:
    # A sentence, not a line: prose wraps, and a list can break after any
    # release. Tables are skipped (the crash matrix lists releases for a
    # different reason).
    line_number = 1
    for paragraph in read(doc).split("\n\n"):
        if "|" not in paragraph:
            flat = " ".join(paragraph.split())
            for sentence in re.split(r"(?<=[.;:])\s+(?=[A-Z(`*])", flat):
                lists_ci_releases = (
                    "1.3.2" in sentence
                    and "1.5.6" in sentence
                    and any(word in sentence for word in ("CI", "checks", "loads"))
                )
                missing = [v for v in ci_versions if v not in sentence]
                if lists_ci_releases and missing:
                    problem(
                        f"{rel(doc)}:{line_number}: lists the DuckDB releases CI checks "
                        f"but omits {missing} (e2e.yml: {ci_versions})"
                    )
        line_number += paragraph.count("\n") + 2

# ── Links, anchors, mdBook coverage ──────────────────────────────────────


def slug_github(heading: str) -> str:
    heading = re.sub(r"`", "", heading)
    # `\<str\>` is escaped text, not an HTML tag: keep its letters.
    heading = heading.replace("\\<", "\x00").replace("\\>", "\x01")
    heading = re.sub(r"<[^>]+>", "", heading)
    heading = heading.replace("\x00", "<").replace("\x01", ">")
    heading = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", heading)
    return "".join(
        "-" if ch == " " else ch
        for ch in heading.strip().lower()
        if ch.isalnum() or ch in "_- "
    )


def slug_mdbook(heading: str) -> str:
    heading = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", heading)
    heading = re.sub(r"<[^>]+>", "", heading.replace("`", ""))
    return "".join(
        "-" if ch.isspace() else ch.lower()
        for ch in heading.strip()
        if ch.isalnum() or ch in "_-" or ch.isspace()
    )


def heading_ids(path: pathlib.Path, mdbook: bool) -> set[str]:
    ids: set[str] = set()
    seen: collections.Counter = collections.Counter()
    in_fence = False
    for line in read(path).split("\n"):
        if line.lstrip().startswith("```"):
            in_fence = not in_fence
        if in_fence:
            continue
        m = re.match(r"^#{1,6}\s+(.*?)\s*#*\s*$", line)
        if m:
            slug = (slug_mdbook if mdbook else slug_github)(m.group(1))
            ids.add(slug if seen[slug] == 0 else f"{slug}-{seen[slug]}")
            seen[slug] += 1
        ids.update(re.findall(r'<a\s+(?:name|id)="([^"]+)"', line))
    return ids


LINK_FILES = [
    ROOT / name
    for name in (
        "README.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "RELEASING.md",
        "CHANGELOG.md",
        "PERF.md",
        "examples/README.md",
    )
] + sorted((ROOT / "docs/src").rglob("*.md"))
links = 0
for doc in LINK_FILES:
    in_book = "docs/src" in str(doc)
    text = re.sub(r"```.*?```", lambda m: "\n" * m.group(0).count("\n"), read(doc), flags=re.S)
    for number, line in enumerate(text.split("\n"), 1):
        targets = re.findall(r"!?\[[^\]]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)", line)
        targets += re.findall(r'(?:href|src)="([^"]+)"', line)
        targets += re.findall(r"^\[[^\]]+\]:\s*(\S+)", line)
        for target in targets:
            links += 1
            where = f"{rel(doc)}:{number}"
            if target.startswith(LEGACY_SITE):
                problem(f"{where}: uses redirecting github.io URL {target} instead of {SITE}")
            elif target.startswith(SITE):
                page, _, fragment = target[len(SITE):].partition("#")
                page = page or "index.html"
                source = ROOT / "docs/src" / (page[:-5] + ".md" if page.endswith(".html") else page)
                if page == "demo.html":
                    source = ROOT / "demo/index.html"
                if not source.exists():
                    problem(f"{where}: site link {target} has no source page")
                elif fragment and source.suffix == ".md" and fragment not in heading_ids(source, True):
                    problem(f"{where}: site link {target}: no heading #{fragment}")
            elif target.startswith(("http://", "https://", "mailto:", "javascript:", "data:")):
                continue
            else:
                path, _, fragment = target.partition("#")
                destination = doc if path == "" else (doc.parent / urllib.parse.unquote(path)).resolve()
                if not destination.exists():
                    problem(f"{where}: broken relative link {target}")
                elif fragment and destination.suffix == ".md":
                    if fragment not in heading_ids(destination, "docs/src" in str(destination)):
                        problem(f"{where}: no heading #{fragment} in {rel(destination)}")

summary = read(ROOT / "docs/src/SUMMARY.md")
listed = set(re.findall(r"\]\(\./([^)]+\.md)\)", summary))
on_disk = {str(p.relative_to(ROOT / "docs/src")) for p in (ROOT / "docs/src").rglob("*.md")}
on_disk.discard("SUMMARY.md")
for page in sorted(on_disk - listed):
    problem(f"docs/src/SUMMARY.md: {page} is not listed")
for page in sorted(listed - on_disk):
    problem(f"docs/src/SUMMARY.md: {page} does not exist")

# ── demo/index.html against the SQL logic test it was copied from ────────

demo = read(ROOT / "demo/index.html")
git_mining = read(ROOT / "test/sql/git_mining.test")


def expected_rows(tag: str) -> list[list[str]]:
    section = git_mining.split(tag, 1)[1].split("----\n", 1)[1].split("\n\n", 1)[0]
    return [row.split("\t") for row in section.strip().split("\n")]


funnel_html = demo[demo.index('id="funnel"'):demo.index('id="sequence"')]
for author, step in expected_rows("GIT-5"):
    m = re.search(rf'<tr><td>{author}</td><td class="val-num">(\d+)</td></tr>', funnel_html)
    if m and m.group(1) != step:
        problem(
            f"demo/index.html: funnel row {author} shows {m.group(1)}, "
            f"test/sql/git_mining.test (GIT-5) expects {step}"
        )
for pr_id, timestamps in expected_rows("GIT-6"):
    m = re.search(rf"<tr><td>{pr_id}</td><td>(\[.*?\])</td></tr>", demo)
    if m:
        shown = len(re.findall(r"\d\d-\d\d \d\d:\d\d", m.group(1)))
        expected = timestamps.count("'") // 2
        if shown != expected:
            problem(
                f"demo/index.html: PR {pr_id} shows {shown} timestamps, "
                f"test/sql/git_mining.test (GIT-6) expects {expected}"
            )

print(
    f"facts: {unit} unit tests ({property_tests} property), {integration} integration tests, {queries} queries + "
    f"{statements} statements in test/sql, CI loads DuckDB {', '.join(ci_versions)}; "
    f"{links} links in {len(LINK_FILES)} files"
)
for message in problems:
    print(f"PROBLEM {message}")
print(f"{len(problems)} problem(s)")
sys.exit(1 if problems else 0)
