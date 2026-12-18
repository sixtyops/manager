"""Check that every local link and asset in the website pages resolves (#468)."""

from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urldefrag, urlsplit

ROOT = Path(__file__).resolve().parents[1]
SITE = ROOT / 'website'
PAGES = ['index.html', 'terms.html', 'privacy.html', '404.html']


class Refs(HTMLParser):
    def __init__(self):
        super().__init__()
        self.refs, self.ids = [], set()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if attrs.get('id'):
            self.ids.add(attrs['id'])
        for key in ('href', 'src'):
            if attrs.get(key):
                self.refs.append(attrs[key])


def parse(path):
    parser = Refs()
    parser.feed(path.read_text())
    return parser


def broken_refs(site, pages):
    """Return problems for local refs. Root-relative refs resolve under `site`."""
    problems = []
    for page in pages:
        for ref in parse(site / page).refs:
            parts = urlsplit(ref)
            if parts.scheme or parts.netloc:
                continue
            path, fragment = urldefrag(ref)[0], parts.fragment
            if not path:
                target = site / page
            elif path.startswith('/'):
                target = site / (path.lstrip('/') or 'index.html')
            else:
                target = site / Path(page).parent / path
            if not target.is_file():
                problems.append(f'{page}: missing target {ref}')
            elif fragment and fragment not in parse(target).ids:
                problems.append(f'{page}: missing fragment {ref}')
    return problems


def test_website_links_resolve():
    assert broken_refs(SITE, PAGES) == []


def test_links_resolve_to_tracked_files():
    tracked = {p.relative_to(SITE).as_posix() for p in SITE.rglob('*') if p.is_file()}
    for name in ('assets/css/site.css', 'assets/js/main.js', 'assets/favicon.svg', *PAGES):
        assert name in tracked


def test_missing_target_fixture_fails(tmp_path):
    (tmp_path / 'index.html').write_text(
        '<a href="/gone.html">x</a><a href="#nope">y</a><img src="/assets/missing.svg">'
        '<a href="/#top">ok</a><a href="https://example.com/">external</a><h1 id="top">t</h1>')
    problems = broken_refs(tmp_path, ['index.html'])
    assert sorted(problems) == [
        'index.html: missing fragment #nope',
        'index.html: missing target /assets/missing.svg',
        'index.html: missing target /gone.html',
    ]
