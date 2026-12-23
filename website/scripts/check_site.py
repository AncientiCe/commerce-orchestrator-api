"""Static checks for the Commerce Orchestrator website.

Fails (exit code 1) when a page has a dead local link or anchor, breaks the
Content Security Policy, misses a basic SEO tag, or states a release or protocol
version that the repository no longer has.
Run from anywhere: python website/scripts/check_site.py
"""
import json
import re
import sys
from html.parser import HTMLParser
from pathlib import Path
from xml.etree import ElementTree

REPO = Path(__file__).resolve().parents[2]
ROOT = REPO / "website" / "public"
DOMAIN = "https://commerce.icegaming.org"
BLOB = "https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/"


class Page(HTMLParser):
    def __init__(self):
        super().__init__()
        self.refs, self.ids, self.ld, self.specs = [], [], [], []
        self.meta, self.links, self.title = {}, {}, ""
        self.h1, self.problems, self.shots = 0, [], []
        self._into = None

    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        self._into = None
        if a.get("id"):
            self.ids.append(a["id"])
        if "data-shot" in a:
            self.shots.append(a["data-shot"])
        for key in ("href", "src"):
            if a.get(key):
                self.refs.append(a[key])
        if "style" in a:
            self.problems.append(f"<{tag}> has an inline style, which the CSP blocks")
        if any(key.startswith("on") for key in a):
            self.problems.append(f"<{tag}> has an inline event handler, which the CSP blocks")
        if tag == "style":
            self.problems.append("<style> block, which the CSP blocks")
        if tag == "h1":
            self.h1 += 1
        if tag == "img" and "alt" not in a:
            self.problems.append("image without alt text")
        if tag == "meta" and (a.get("name") or a.get("property")):
            self.meta[a.get("name") or a["property"]] = a.get("content", "")
        if tag == "link" and a.get("rel"):
            self.links[a["rel"]] = a.get("href", "")
        if tag == "script":
            if a.get("type") == "application/ld+json":
                self._into = "ld"
                self.ld.append("")
            elif "src" not in a:
                self.problems.append("inline <script>, which the CSP blocks")
        if tag == "title":
            self._into = "title"
        if "data-spec" in a:
            self._into = "spec"
            self.specs.append("")

    def handle_endtag(self, tag):
        self._into = None

    def handle_data(self, data):
        if self._into == "ld":
            self.ld[-1] += data
        elif self._into == "spec":
            self.specs[-1] += data
        elif self._into == "title":
            self.title += data


def exists(path):
    target = ROOT / path.lstrip("/")
    return path == "/" or target.is_file() or (target / "index.html").is_file()


def check_ref(ref, page):
    """Return what is wrong with one href or src, or None."""
    if ref.startswith(BLOB):
        path = ref.removeprefix(BLOB).split("#")[0]
        return None if (REPO / path).is_file() else f"{ref} is not in the repository"
    if ref.startswith("#"):
        return None if ref[1:] in page.ids else f"no element with id {ref[1:]!r}"
    if ref.startswith("/"):
        path = ref.split("#")[0].split("?")[0]
        return None if exists(path) else f"missing local file {ref}"
    return None if ref.startswith("https://") else f"unexpected link {ref}"


def check_versions(page):
    """Facts on the page that go stale: hold them to Cargo.toml and the README."""
    version = re.search(r'^version = "([^"]+)"', (REPO / "Cargo.toml").read_text(encoding="utf-8"), re.M)[1]
    readme = (REPO / "README.md").read_text(encoding="utf-8")
    graph = [node for block in page.ld for node in json.loads(block)["@graph"]]
    stated = [node["softwareVersion"] for node in graph if "softwareVersion" in node]
    if stated != [version]:
        yield f"structured data states version {stated}, Cargo.toml has {version}"
    if not page.specs:
        yield "no protocol versions marked with data-spec"
    for spec in page.specs:
        if f"`{spec}`" not in readme and f"RFC {spec.removeprefix('RFC ')}" not in readme:
            yield f"protocol version {spec} is not in the README table"


def check_shots(page):
    """Every section names a camera shot; the scene cannot start without it."""
    scene = (ROOT / "assets" / "harbour.js").read_text(encoding="utf-8")
    known = set(re.findall(r"^  (\w+): \{ \.\.\.REST", scene, re.M)) | set(re.findall(r'\["(\w+)", "#', scene))
    if not page.shots:
        yield "no sections with data-shot"
    for shot in page.shots:
        if shot not in known:
            yield f"data-shot {shot!r} is not in harbour.js"


def check_page(file):
    rel = file.relative_to(ROOT).as_posix()
    page = Page()
    page.feed(file.read_text(encoding="utf-8"))
    yield from page.problems
    yield from filter(None, (check_ref(ref, page) for ref in page.refs))
    for name in {i for i in page.ids if page.ids.count(i) > 1}:
        yield f"id {name!r} is used more than once"
    if page.h1 != 1:
        yield f"expected one <h1>, found {page.h1}"
    if not page.title.strip():
        yield "missing <title>"
    if not page.meta.get("description"):
        yield "missing meta description"
    if rel == "404.html":
        if "noindex" not in page.meta.get("robots", ""):
            yield "should be noindex"
        return
    expected = f"{DOMAIN}/{rel.removesuffix('index.html')}"
    if page.links.get("canonical") != expected:
        yield f"canonical is {page.links.get('canonical')!r}, expected {expected!r}"
    for tag in ("og:title", "og:description", "og:image", "og:url", "twitter:card"):
        if not page.meta.get(tag):
            yield f"missing {tag}"
    if rel == "index.html":
        yield from check_versions(page)
        yield from check_shots(page)


def main():
    errors = []
    pages = sorted(ROOT.rglob("*.html"))
    for required in ("index.html", "404.html", "_headers", "robots.txt", "sitemap.xml"):
        if not (ROOT / required).is_file():
            errors.append(f"{required}: missing")
    for file in pages:
        errors += [f"{file.relative_to(ROOT).as_posix()}: {problem}" for problem in check_page(file)]
    if (ROOT / "sitemap.xml").is_file():
        for loc in ElementTree.parse(ROOT / "sitemap.xml").iter("{http://www.sitemaps.org/schemas/sitemap/0.9}loc"):
            if not loc.text.startswith(DOMAIN) or not exists(loc.text.removeprefix(DOMAIN)):
                errors.append(f"sitemap.xml: {loc.text} has no page")

    for error in errors:
        print("ERROR", error)
    print(f"Checked {len(pages)} page(s): {len(errors)} problem(s).")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
