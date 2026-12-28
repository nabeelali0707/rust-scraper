# Comparison report: rust-scraper vs Scrapy

Date: 2026-12-28

This report compares this project (`rust-scraper` 0.1.0, Rust) with **Scrapy
2.20.0** (Python), the most widely used open-source web scraping framework.
I did not compare only the docs: I ran both tools on the same local test site
and recorded the results.

## How I tested

- I built a small site with 32 pages: an index, 30 product pages, and one page
  under `/blocked/`. `robots.txt` disallows `/blocked/`.
- I served the site with `python -m http.server` on `127.0.0.1:8099`.
- I gave both tools the same job: crawl the index, follow links one hop deep,
  extract `title` (`h1`) and `price` (`span.price`) from product pages, and
  respect `robots.txt`.
- Both used the same politeness settings: 2 requests at a time per origin and
  500 ms between requests.
- Files: `compare/rust.toml`, `compare/site_spider.py`, `compare/make_site.py`.

Reproduce with:

```sh
python compare/make_site.py
(cd compare/site && python -m http.server 8099 &)
python -m venv .venv-scrapy && .venv-scrapy/Scripts/pip install scrapy
./target/release/rust-scraper.exe --config compare/rust.toml
.venv-scrapy/Scripts/python -m scrapy runspider compare/site_spider.py \
    -O compare/out/scrapy.jsonl
```

## Result of the same crawl

| Item | rust-scraper | Scrapy 2.20.0 |
|---|---|---|
| Pages fetched | 31 | 31 (32 requests incl. robots.txt) |
| Records extracted | 30 | 30 |
| `/blocked/` page skipped by robots.txt | yes | yes (`robotstxt/forbidden: 1`) |
| Records from `/blocked/` | 0 | 0 |
| Failed pages | 0 | 0 |
| Time | 15.6 s | 19.07 s (Scrapy's own timer) |
| Output file | JSON Lines, one file, flushed per page | JSON Lines, written at close |

The time numbers come from one small local run. Both tools used the same delay
and concurrency, so the times are close. This is not a speed benchmark. The
Scrapy time includes Python start-up.

## Throughput test: many origins

A crawl of one origin can never be faster than the delay allows: 31 pages with
500 ms between requests takes at least 15 s in both tools. The crawler's own
speed shows on a site with more than one origin, where the origins can be
crawled at the same time.

I served three local origins (`127.0.0.1:8100`, `8101`, `8102`), each with an
index and 60 pages, and crawled all three with `--delay-ms 100` and
`--per-origin-concurrency 2`. The floor is about 6.1 s (61 requests per origin).

| `--concurrency` | rust-scraper before | rust-scraper after |
|---|---|---|
| 8 (default) | 16.9 s | 7.6 s |
| 32 | 12.2 s | 6.5 s |

Before the change, the worker pool filled with links of the first origin. Six of
eight workers waited for that origin's two permits, and the other origins were
not crawled until the first one was nearly done. The crawler had no global
request cap other than the task count, so the fix was to add a shared permit for
`crawl.concurrency` requests and let extra tasks wait for their origin. Requests
in flight stay at or below `crawl.concurrency`, and per-origin politeness did
not change. The single-origin run in the table above did not change (15.7 s vs
15.6 s, within noise) because it is limited by the 500 ms delay, not by
concurrency.

A second problem showed when the request cap is the limit. A worker used its
shared permit while it slept through its origin's delay, so that permit was not
free for another origin. Now a request waits for its origin's turn before it
takes a shared permit, and it releases the permit before a retry back-off. At
`--concurrency 2` the same three-origin crawl takes about 9.1 s (three runs:
9.10 s, 9.15 s, 9.39 s); one run on the old code took 9.9 s. At
`--concurrency 4` and above the
time stays at the 6.1 s floor. A test that would fail with the old order is
`tests/limits.rs::a_waiting_request_does_not_hold_a_global_slot`.

To reproduce, run `python compare/make_origins.py`, start the three servers, and
run:

```sh
./target/release/rust-scraper.exe \
    --urls http://127.0.0.1:8100/ http://127.0.0.1:8101/ http://127.0.0.1:8102/ \
    --max-depth 1 --max-pages 500 --delay-ms 100 \
    --per-origin-concurrency 2 --concurrency 8 \
    --field t=h1 --allow-private-networks --overwrite --output-jsonl out/multi.jsonl
```

A crawl of 401 small pages on one origin with `--delay-ms 0` took 1.7 s, and the
process used only 31 ms of CPU time. The remaining time is the server and the
network, not the parser.

## Crash test (force kill, then resume)

I killed each tool with a force kill in the middle of the same crawl, then ran
it again to resume.

| Item | rust-scraper | Scrapy 2.20.0 |
|---|---|---|
| How to turn on resume | `--resume-state FILE` | `-s JOBDIR=DIR` |
| Records in the output file at the kill | 13 (flushed after each page) | 0 (the feed file buffers, nothing was flushed) |
| Checkpoint on disk after the kill | yes | yes (job directory files) |
| Run after resume | completed, 30 records | completed, 30 records |
| Duplicates or lost records in one output file | none (30 records, 30 unique URLs) | the first file lost its 0 records; the resumed run wrote 30 records to a new file |
| Resume safety check | refuses to resume if the output file changed, shrank or replaced | not checked; the job directory is the only state |

The Scrapy docs also say the disk queues are "only guaranteed to be complete
after a clean shutdown". The `rust-scraper` output file is always cut back to
the last checkpoint offset on resume, so one output file never holds a record
twice.

## Feature comparison

| Feature | rust-scraper | Scrapy 2.20.0 |
|---|---|---|
| Language | Rust, one static binary (11.5 MB) | Python framework, 24 packages (100 MB in a fresh venv) |
| How you use it | flags and a TOML/JSON config, no code | you write a Spider class in Python |
| robots.txt | on by default, RFC 9309, `Crawl-delay` | on by default (`ROBOTSTXT_OBEY`), RFC 9309 |
| Delay and concurrency | per-origin delay, rate limit, in-flight cap | `DOWNLOAD_DELAY`, concurrency settings, or AutoThrottle |
| AutoThrottle | no (fixed delay that you set) | yes, optional extension |
| Retries and backoff | built in, with jitter and `Retry-After` | built in (RetryMiddleware, `RETRY_TIMES`, `RETRY_HTTP_CODES`) |
| Sitemap seeds | `--sitemap`, one run at start-up | `SitemapSpider` class in Python |
| Pagination | `--next-selector` | you write it in the spider |
| SSRF / private network block | built in and on by default, checked on redirects and DNS | not built in; the docs tell you to validate URLs yourself |
| CSV formula escaping | built in | not in the feed exports |
| Output formats | JSON Lines, CSV | JSON, JSON Lines, CSV, XML, plus S3/FTP storage |
| Failures log | JSON Lines with a failure kind, status and parent URL | no separate failure file; errors go to the log |
| Stats file | `--stats-json` | `stats.json` via `STATS_DUMP` or `scrapy stats` |
| Mid-run stats / summary | summary at the end, progress in the log | live stats and a final stats block in the log |
| Save raw HTML | `--save-html DIR` | `-s HTTPCACHE_ENABLED=True` (cache, not a plain copy) |
| JavaScript rendering | no | no (needs a separate plugin) |
| Extension model | none; fixed feature set | middleswares, pipelines, extensions, many third-party ones |
| Proxies | `--proxy`, env vars, password redaction | `HttpProxyMiddleware` |
| Installation | `cargo install` or one file | `pip install scrapy` |
| License | none yet in this repo (all rights reserved) | BSD-3-Clause |

Scrapy facts come from the Scrapy 2.20.0 docs: settings (`ROBOTSTXT_OBEY`,
`DOWNLOAD_DELAY`, `JOBDIR`), the AutoThrottle page, the feed exports page, the
security page, and the job directory page.

## Where Scrapy is stronger

1. **It is a framework, not a tool.** You can add your own logic, data
   pipelines, and item validation in Python. `rust-scraper` gives fixed
   selector-based fields.
2. **Ecosystem.** Many plugins, tutorials, and answers exist. It can store
   feeds directly to S3 or FTP and export XML.
3. **Ranged throttling.** AutoThrottle changes the delay from the site's
   response time. `rust-scraper` uses a delay that you set.
4. **Maturity.** Scrapy has had years of wide use in production. This project
   is version 0.1.0 with 122 commits.
5. **License.** Scrapy has a clear BSD-3-Clause license. This project has none.

## Where rust-scraper is stronger

1. **No code to write.** One command or one config file runs a full crawl. In
   Scrapy the same job needed a Python spider class.
2. **Crash-safe output.** It flushes every record to the OS after each page and
   cuts the output back to the checkpoint on resume. In the kill test, the
   Scrapy feed file had 0 of the records it had scraped; the `rust-scraper`
   file kept its 13.
3. **Safer defaults.** SSRF blocking is on by default, with checks on DNS
   answers, redirects and the connected peer. I found no equal built-in
   protection in Scrapy.
4. **Small footprint.** One 11.5 MB binary against a 100 MB Python venv with
   24 packages. No interpreter and no virtual environment.
5. **Failures log.** Each failed URL gets a typed entry (network, HTTP status,
   parse miss, blocked, ...) with the parent URL. Scrapy only logs errors.

## Where both are equal

- Correct extraction on the same site: 30 of 30 records, no wrong ones.
- `robots.txt` is obeyed by default and blocked the same page.
- Both skip duplicate URLs and write JSON Lines.
- Neither renders JavaScript.

## Weak points I found in rust-scraper while testing

- **No license file.** This blocks real use and contribution. It is the
  largest gap against Scrapy.
- **No extension point.** When a site needs logic that selectors cannot
  express (a signature, a token, a second pass), the user must change the
  source code or use another tool.
- **No XML export and no remote storage.** Only local JSON Lines and CSV.
- **No per-site plugin for sitemaps.** Sitemaps are read once at start-up and
  only as seeds, where Scrapy's `SitemapSpider` can also call your parse code.
- **Small user base.** It has not been tested on real sites by other people
  yet. The tests cover mock servers only.

## Bottom line

`rust-scraper` is a solid, well-tested **CLI scraper** for selector-based
crawls. On the same job it produced the same data as Scrapy, with safer
defaults, a smaller footprint, and better crash recovery. Scrapy is the better
choice when you need custom Python logic, plugins, more output targets, or a
mature ecosystem. The most useful next steps for this project are: add a
license, add a way to add custom logic, and test against a few real sites.
