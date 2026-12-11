#!/usr/bin/env python3
"""Check the generated site at its configured Nuxt base path.

    python3 site/check.py
"""
import os
import sys
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urljoin, urlsplit
from xml.etree import ElementTree

HERE = Path(__file__).resolve().parent
OUT = HERE / ".output" / "public"
BASE = "/" + os.environ.get("NUXT_APP_BASE_URL", "/").strip("/")
SITE_URL = os.environ.get("NUXT_SITE_URL", "").rstrip("/")
ORIGIN = SITE_URL or "https://site.test"
problems = set()


class Page(HTMLParser):
    def __init__(self, path):
        super().__init__()
        self.ids = set()
        self.references = set()
        self.canonicals = []
        self.feed(path.read_text(encoding="utf-8"))
        self.close()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if attrs.get("id"):
            self.ids.add(attrs["id"])
        if tag in ("a", "link") and attrs.get("href"):
            kind = attrs.get("rel", "asset") if tag == "link" else "link"
            if kind == "canonical":
                self.canonicals.append(attrs["href"])
            if kind not in ("preconnect", "dns-prefetch"):
                self.references.add((kind, attrs["href"]))
        if tag in ("script", "img", "source", "video", "audio") and attrs.get("src"):
            self.references.add(("asset", attrs["src"]))


def site_file(path):
    """Map a same-origin URL path to a file in the static artifact."""
    path = unquote(path)
    if path != BASE and not path.startswith(BASE.rstrip("/") + "/"):
        return None
    target = (OUT / path[len(BASE):].lstrip("/")).resolve()
    if not target.is_relative_to(OUT):
        return None
    if target.is_dir():
        target /= "index.html"
    return target if target.is_file() else None


for required in ("index.html", "404.html", "favicon.svg", "docs/index.html", "api/index.html"):
    if not (OUT / required).is_file():
        problems.add(f"missing generated file: {required}")

for md in sorted((HERE.parent / "docs").glob("*.md")):
    if md.name != "README.md" and not any(OUT.glob(f"docs/*/{md.stem}/index.html")):
        problems.add(f"no generated page for docs/{md.name}")

pages = {path: Page(path) for path in OUT.rglob("*.html")}
for path, page in pages.items():
    relative = path.relative_to(OUT).as_posix()
    if path.name == "index.html":
        relative = relative.removesuffix("index.html")
    url = f"{ORIGIN}{BASE.rstrip('/')}/{relative}"
    if SITE_URL and path.name == "index.html" and (not relative or relative.startswith(("docs/", "api/"))):
        if len(page.canonicals) != 1:
            problems.add(f"{relative or '/'}: expected one canonical, found {len(page.canonicals)}")
        else:
            canonical = urlsplit(page.canonicals[0])
            if (f"{canonical.scheme}://{canonical.netloc}" != ORIGIN
                    or canonical.query or canonical.fragment
                    or unquote(canonical.path).removesuffix("/") != urlsplit(url).path.removesuffix("/")):
                problems.add(f"{relative or '/'}: invalid canonical {page.canonicals[0]}")
    for kind, ref in page.references:
        # Scalar and the docs use fragments to link to sections of rendered pages.
        resolved = urlsplit(urljoin(url, ref))
        same_origin = f"{resolved.scheme}://{resolved.netloc}" == ORIGIN
        if not same_origin and (kind != "canonical" or not SITE_URL):
            continue
        if not same_origin or not (target := site_file(resolved.path)):
            problems.add(f"{relative or '/'}: broken {kind} {ref}")
        elif kind == "link" and resolved.fragment and target in pages and unquote(resolved.fragment) not in pages[target].ids:
            problems.add(f"{relative or '/'}: missing anchor {ref}")

if SITE_URL:
    try:
        sitemap = ElementTree.parse(OUT / "sitemap.xml")
        locations = sitemap.findall(".//{http://www.sitemaps.org/schemas/sitemap/0.9}loc")
        if not locations:
            problems.add("sitemap.xml: no URLs")
        for loc in locations:
            url = urlsplit(loc.text or "")
            if f"{url.scheme}://{url.netloc}" != ORIGIN or not site_file(url.path):
                problems.add(f"sitemap.xml: invalid URL {loc.text}")
    except (OSError, ElementTree.ParseError) as error:
        problems.add(f"sitemap.xml: {error}")

for problem in sorted(problems):
    print(problem)
print(f"{len(pages)} pages checked, {len(problems)} problems")
sys.exit(bool(problems))
