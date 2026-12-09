#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

"""Post-process built mdBook HTML for SEO: canonical URLs, og:url, noindex,
sitemap.xml, and robots.txt.

Usage:
    python3 -I scripts/generate-seo.py docs/book
"""

from __future__ import annotations

import datetime
import html
import sys
from pathlib import Path

BASE_URL = "https://duckdb-behavioral.com"
NOINDEX_FILES = {"print.html", "404.html", "toc.html"}


def canonical_url(rel_posix: str) -> str:
    if rel_posix == "index.html":
        return f"{BASE_URL}/"
    return f"{BASE_URL}/{rel_posix}"


def page_priority(rel_posix: str) -> str:
    if rel_posix == "index.html":
        return "1.0"
    if rel_posix in {
        "getting-started.html",
        "quick-reference.html",
        "cookbook.html",
        "use-cases.html",
        "demo.html",
    }:
        return "0.9"
    if rel_posix.startswith("functions/"):
        return "0.8"
    return "0.7"


def inject_meta(html_path: Path, rel_posix: str) -> None:
    text = html_path.read_text(encoding="utf-8")
    if "</head>" not in text:
        return
    if rel_posix in NOINDEX_FILES:
        snippet = '    <meta name="robots" content="noindex, nofollow">\n'
    else:
        url = html.escape(canonical_url(rel_posix), quote=True)
        tags: list[str] = []
        if 'rel="canonical"' not in text:
            tags.append(f'    <link rel="canonical" href="{url}">')
        if 'property="og:url"' not in text:
            tags.append(f'    <meta property="og:url" content="{url}">')
        if not tags:
            return
        snippet = "\n".join(tags) + "\n"
    html_path.write_text(text.replace("</head>", snippet + "</head>", 1), encoding="utf-8")


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: generate-seo.py <book-dir>", file=sys.stderr)
        return 2

    book_dir = Path(sys.argv[1])
    if not book_dir.is_dir():
        print(f"error: {book_dir} is not a directory", file=sys.stderr)
        return 1

    today = datetime.date.today().isoformat()
    urls: list[tuple[str, str]] = []

    for html_path in sorted(book_dir.rglob("*.html")):
        rel_posix = html_path.relative_to(book_dir).as_posix()
        inject_meta(html_path, rel_posix)
        if rel_posix not in NOINDEX_FILES:
            urls.append((canonical_url(rel_posix), page_priority(rel_posix)))

    sitemap_lines = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">',
    ]
    for loc, prio in urls:
        sitemap_lines.append("  <url>")
        sitemap_lines.append(f"    <loc>{html.escape(loc)}</loc>")
        sitemap_lines.append(f"    <lastmod>{today}</lastmod>")
        sitemap_lines.append(f"    <priority>{prio}</priority>")
        sitemap_lines.append("  </url>")
    sitemap_lines.append("</urlset>")
    (book_dir / "sitemap.xml").write_text("\n".join(sitemap_lines) + "\n", encoding="utf-8")

    robots = "\n".join(
        [
            "User-agent: *",
            "Allow: /",
            "Disallow: /print.html",
            "Disallow: /toc.html",
            "",
            f"Sitemap: {BASE_URL}/sitemap.xml",
            "",
        ]
    )
    (book_dir / "robots.txt").write_text(robots, encoding="utf-8")

    print(f"SEO post-processing complete: {len(urls)} indexed pages, sitemap.xml + robots.txt written")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
