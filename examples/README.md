# Examples

| File | What it shows |
|---|---|
| [`scraper.toml`](scraper.toml) | Crawl a paginated catalogue with `books.toscrape.com`: pagination, link filters, per-page extraction, JSONL + CSV + checkpoint. |
| [`local-dev.toml`](local-dev.toml) | Scrape a local development server with a narrow `--allow-ip` equivalent and no per-origin delay. |
| [`seed-urls.txt`](seed-urls.txt) | Seed URL list for `--urls-file`. |

Run an example:

```sh
cargo run --release -- --config examples/scraper.toml
```

Add flags to override the file, for example a short test run:

```sh
cargo run --release -- --config examples/scraper.toml --max-pages 5 --quiet
```

Outputs go to `out/` (ignored by git). Pass `--overwrite` to replace them, or
`--resume-state out/books-state.json` to continue an interrupted crawl.

Both sandbox sites used here (`books.toscrape.com`, `quotes.toscrape.com`) are
built for scraping practice. Always respect the `robots.txt` and terms of any
other site.
