# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- CLI and TOML/JSON config with strict validation (unknown keys are errors).
- Seed URLs can be read from a text file with `--urls-file`.
- `--sitemap URL` seeds a crawl from a `sitemap.xml`, including sitemap
  indexes (nested up to 3 levels, at most 100 files). `--sitemap-max-urls N`
  caps the number of page URLs taken from sitemaps (default 10000).
- `--save-html DIR` keeps the HTML of every fetched page, named by URL hash.
- `--fail-on-failures` exits with code `3` when any page failed, for CI use.
  `--fail-on-empty` exits with code `4` when no records were extracted.
- Extra request headers with `--header "NAME: VALUE"` or the `http.headers`
  config table. `Host`, `Content-Length`, `Connection`, `Transfer-Encoding`
  and `User-Agent` are rejected there.
- CLI flags for the remaining config keys: `--max-frontier`, `--robots-token`,
  `--no-cookies`, `--connect-timeout-secs`, `--backoff-base-ms`,
  `--backoff-max-ms`, `--max-retry-after-secs`, `--allowed-domain`,
  `--link-selector`, `--max-pagination-hops`, `--respect-nofollow`,
  `--max-crawl-delay-secs`, `--checkpoint-interval-secs`,
  `--csv-list-separator`, `--csv-escape-formulas` and
  `--accept-content-type`.
- Concurrent, per-origin rate-limited crawler with a deterministic,
  discovery-ordered frontier.
- `robots.txt` support (RFC 9309), including `Crawl-delay`,
  `<meta name="robots">` and `X-Robots-Tag` `nofollow` and `noindex`.
- `--skip-extension EXT` replaces the built-in list of file extensions the
  crawler never requests, and `--no-env-proxy` ignores proxy environment
  variables.
- SSRF protection: private, loopback, link-local, CGNAT and cloud metadata
  destinations are blocked before connecting, on every redirect hop too.
- Retries with exponential backoff and jitter, plus `Retry-After` handling.
- CSS extraction: text, HTML, attributes, multiple values, required fields,
  per-page extraction filters and absolute URL resolution.
- JSON Lines and CSV output, a JSON Lines failures log, and an end-of-run
  summary.
- `--stats-json` writes the run statistics as one JSON object for automation.
- Crash-safe checkpoints: interrupted crawls resume without lost or duplicated
  records.
- Integration test suite that runs against local mock servers.

### Changed

- Resuming from a checkpoint written by a different tool version logs a
  warning. The crawl still resumes, because the checkpoint format version is
  checked separately.
- A crawl with several origins is much faster. `crawl.concurrency` now limits
  requests in flight with a shared permit instead of the number of worker
  tasks, so tasks that wait for a busy origin's permit do not stop other
  origins from being crawled. Measured on three local origins (180 pages,
  100 ms delay, 2 requests per origin): 16.9 s before, 7.6 s after at the
  default `--concurrency 8`.
- A request now waits for its origin's politeness delay before it takes a
  global request permit, and it gives that permit back before any retry
  back-off. A request that only sleeps no longer uses a slot that another
  origin needs. On the same three-origin test at `--concurrency 2` (where the
  request cap is the limit) the crawl takes about 9.1 s instead of 9.9 s.

### Fixed

- `--no-env-proxy` (`http.use_env_proxy = false`) now ignores `NO_PROXY` as
  well, as the README already said. Before, `NO_PROXY` still bypassed an
  explicit `--proxy` or `http.proxy`.
- `--save-html` now fails at startup when its directory has the same path as
  an output file (JSONL, CSV, failures, statistics or checkpoint).
- `--failures -` is now rejected with a clear error. Before, it created a file
  named `-` on disk instead of streaming. Only `--output-jsonl -` writes to
  stdout.
- `--save-html` names a page from its path. A URL with no file part (such as
  `https://example.com/`) now ends in `-index.html` instead of a trailing
  dash.
- An `X-Robots-Tag` agent prefix now covers every rule after it on the same
  header line. `X-Robots-Tag: googlebot: noindex, nofollow` no longer applies
  `nofollow` to this crawler. Separate header lines still start with no agent.
- Sitemap `<loc>` values with numeric character references (`&#38;`, `&#x26;`)
  are now decoded, so those URLs become usable seeds.
- The "sitemap limit reached" warning is logged only when a sitemap was
  actually skipped. A crawl that read exactly 100 files and finished no longer
  sees a false warning.
- A sitemap is treated as an index only when it has a real `<sitemapindex>`
  tag. URL text or a comment that merely contains the word no longer changes
  how the file is read.
- A robots.txt rule with a literal `%` (for example `/100%`) now matches the
  same path written as `/100%25`, and the other way round.
- CSV formula escaping keeps a leading `'` only off real numbers. A cell such
  as `-1+1` or `-1-1` looks numeric by its characters but is a formula, so it
  now gets the prefix too.
- Sitemap `<loc>` values wrapped in `<![CDATA[...]]>` are now decoded, so those
  URLs become usable seeds.
- XML entities in sitemap locations are decoded in the right order, so a doubly
  escaped value such as `&amp;lt;` stays `&lt;`.
- A sitemap that lists the same URL twice no longer uses two slots of
  `--sitemap-max-urls`; duplicates are dropped.
- The download size in the run summary no longer shows `1024.0 KiB`; values
  that round up are shown in the next unit (for example `1.0 MiB`).
