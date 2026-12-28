"""Generate a small local test site for the comparison in report.md."""

import pathlib

ROOT = pathlib.Path(__file__).parent / "site"
ROOT.mkdir(parents=True, exist_ok=True)

PAGES = 30

links = "\n".join(
    f'<li><a href="/page{i}.html">Product {i}</a></li>' for i in range(1, PAGES + 1)
)
(ROOT / "index.html").write_text(
    f"""<!doctype html>
<html><head><title>Index</title></head>
<body><h1>Test catalogue</h1><ul>
{links}
</ul></body></html>
""",
    encoding="utf-8",
)

for i in range(1, PAGES + 1):
    (ROOT / f"page{i}.html").write_text(
        f"""<!doctype html>
<html><head><title>Product {i}</title></head>
<body><h1>Product {i}</h1>
<span class="price">${i}.00</span>
<a href="/index.html">Back to index</a>
<a href="/blocked/secret.html">Secret</a>
</body></html>
""",
        encoding="utf-8",
    )

blocked = ROOT / "blocked"
blocked.mkdir(exist_ok=True)
(blocked / "secret.html").write_text(
    "<html><body><h1>Secret</h1><span class=\"price\">$999.00</span></body></html>",
    encoding="utf-8",
)

(ROOT / "robots.txt").write_text(
    "User-agent: *\nDisallow: /blocked\n", encoding="utf-8"
)

print(f"wrote {PAGES + 2} pages plus robots.txt to {ROOT}")
