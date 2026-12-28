"""Generate three small sites for the many-origin throughput test in report.md.

Each site is an index page plus 60 pages. Serve them on three ports:

    python compare/make_origins.py
    (cd compare/site/multi1 && python -m http.server 8100 &)
    (cd compare/site/multi2 && python -m http.server 8101 &)
    (cd compare/site/multi3 && python -m http.server 8102 &)
"""

import pathlib

ROOT = pathlib.Path(__file__).parent / "site"
PAGES = 60

for site in (1, 2, 3):
    folder = ROOT / f"multi{site}"
    folder.mkdir(parents=True, exist_ok=True)
    links = "\n".join(f'<li><a href="/p{i}.html">P {i}</a></li>' for i in range(1, PAGES + 1))
    (folder / "index.html").write_text(
        f"<html><body><ul>\n{links}\n</ul></body></html>", encoding="utf-8"
    )
    for i in range(1, PAGES + 1):
        (folder / f"p{i}.html").write_text(
            f"<html><body><h1>P {i}</h1></body></html>", encoding="utf-8"
        )

print(f"wrote 3 sites with {PAGES} pages each to {ROOT}")
