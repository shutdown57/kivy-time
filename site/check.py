#!/usr/bin/env python3
"""Checks the generated site (site/.output/public): every docs/*.md became a
page, and every internal link and #anchor in every page resolves.

    python3 site/check.py
"""
import glob
import html
import os
import re
import sys
from urllib.parse import unquote, urlsplit

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.join(HERE, ".output", "public")
DOCS = os.path.join(HERE, "..", "docs")
problems = []

# Every docs page has a generated page (README.md is /docs).
for md in sorted(glob.glob(os.path.join(DOCS, "*.md"))):
    name = os.path.basename(md)[:-3]
    if name == "README":
        if not os.path.isfile(os.path.join(OUT, "docs.html")):
            problems.append("no page for docs/README.md (docs.html)")
    elif not glob.glob(os.path.join(OUT, "docs", "*", name + ".html")):
        problems.append(f"no page for docs/{name}.md")


def page_file(path):
    """The file a site path is served from, or None."""
    p = os.path.join(OUT, unquote(path).lstrip("/"))
    for cand in (p, p + ".html", os.path.join(p, "index.html")):
        if os.path.isfile(cand):
            return cand
    return "" if path in ("", "/") and os.path.isfile(os.path.join(OUT, "index.html")) else None


ids = {}


def anchors(f):
    if f not in ids:
        text = open(f, encoding="utf-8").read()
        ids[f] = set(re.findall(r'\sid="([^"]+)"', text))
    return ids[f]


pages = glob.glob(os.path.join(OUT, "**", "*.html"), recursive=True)
for f in pages:
    text = open(f, encoding="utf-8").read()
    rel = "/" + os.path.relpath(f, OUT)
    for href in set(re.findall(r'<a [^>]*href="([^"]+)"', text)):
        href = html.unescape(href)
        u = urlsplit(href)
        if u.scheme or u.netloc or href.startswith(("mailto:", "/_")):
            continue
        if not u.path:  # same-page anchor
            target = f
        else:
            target = page_file(u.path if u.path.startswith("/") else os.path.join(os.path.dirname(rel), u.path))
            if target is None:
                problems.append(f"{rel}: broken link {href}")
                continue
            target = target or os.path.join(OUT, "index.html")
        if u.fragment and target.endswith(".html") and unquote(u.fragment) not in anchors(target):
            problems.append(f"{rel}: missing anchor {href}")

for p in sorted(set(problems)):
    print(p)
print(f"{len(pages)} pages checked, {len(set(problems))} problems")
sys.exit(1 if problems else 0)
