# rust-scraper

[![CI](https://github.com/nabeelali0707/rust-scraper/actions/workflows/ci.yml/badge.svg)](https://github.com/nabeelali0707/rust-scraper/actions/workflows/ci.yml)

A fast, polite, fault-tolerant async web scraper CLI written in Rust.

`rust-scraper` fetches a set of seed URLs, optionally follows same-domain links
and pagination, extracts fields with CSS selectors, and writes JSON Lines and/or
CSV. It obeys `robots.txt`, spaces requests per origin, blocks requests to
private networks, retries transient failures, and can resume an interrupted
crawl from a checkpoint without losing or duplicating records.

## Contents

- [Features](#features)
- [Install](#install)
- [Quick start](#quick-start)
- [Command-line reference](#command-line-reference)
- [Configuration file](#configuration-file)
- [Output formats](#output-formats)
- [Failures log](#failures-log)
- [Resume and checkpoints](#resume-and-checkpoints)
- [Exit codes and summary](#exit-codes-and-summary)
- [robots.txt and politeness](#robotstxt-and-politeness)
- [Recipes](#recipes)
- [Troubleshooting](#troubleshooting)
- [Security](#security)
- [How it works](#how-it-works)
- [Limitations](#limitations)
- [Development](#development)

## Features

- **Polite by default.** One descriptive `User-Agent`, a minimum delay between
  requests to the same origin, a per-origin in-flight cap, and `robots.txt`
  support (RFC 9309) including `Crawl-delay`.
- **Fault-tolerant.** Network errors, `408`, `425`, `429` and `5xx` are retried
  with exponential backoff and jitter, and `Retry-After` is honored.
- **Resumable.** `--resume-state` writes a crash-safe checkpoint; a new run
  truncates each output back to the recorded offset and refetches only the
  pages that were still pending.
- **Safe by default.** Requests to loopback, private, link-local, CGNAT and
  cloud metadata addresses are blocked before connecting, and redirect hops are
  checked against the same policy. CSV output escapes spreadsheet formulas.
- **Flexible extraction.** Per-item records with CSS selectors, text, HTML or
  attribute values, repeated (multi-valued) fields, required fields, and URL
  filters for extraction and link discovery.
- **Two output formats.** Streaming JSON Lines and RFC 4180 CSV, plus a
  JSON Lines failures log and an end-of-run summary.
- **Sitemap seeds.** `--sitemap` reads a `sitemap.xml` or sitemap index and
  turns every listed page into a seed.
- **Custom headers.** `--header "NAME: VALUE"` sends extra request headers, and
  `--save-html DIR` keeps the HTML of every page for debugging.

## Install

Build from source with a stable Rust toolchain (1.88 or newer):

```sh
git clone https://github.com/nabeelali0707/rust-scraper.git
cd rust-scraper
cargo build --release
```

The binary is `target/release/rust-scraper` (`rust-scraper.exe` on Windows).

```sh
cargo install --path .
```

## Quick start

Scrape the title of one page:

```sh
rust-scraper --urls https://example.com/ --field title=h1 --output-jsonl out/items.jsonl
```

Follow pagination on a catalogue and extract one record per product:

```sh
rust-scraper \
  --urls https://books.toscrape.com/ \
  --max-pages 60 --max-depth 1 \
  --item 'article.product_pod' \
  --field title='h3 a@title' \
  --field link='h3 a@href' \
  --field price=.price_color \
  --next-selector 'li.next > a' \
  --output-jsonl out/books.jsonl \
  --output-csv out/books.csv \
  --resume-state out/books-state.json
```

The same crawl as a config file:

```sh
rust-scraper --config examples/scraper.toml
```

See [`examples/scraper.toml`](examples/scraper.toml) for a commented config that
crawls <https://books.toscrape.com> (a site built for scraping practice).

## Command-line reference

Every flag maps to a config-file key, and CLI flags override the file. Run
`rust-scraper --help` for the full list, or `rust-scraper --print-config` to see
the effective configuration as TOML.

### Input and general

| Flag | Default | Meaning |
|---|---|---|
| `--urls URL...` | — | Seed URLs. Repeat the flag or pass several values. |
| `--urls-file PATH` | — | Read seed URLs from a text file: one URL per line. Lines that start with `#` are ignored. |
| `-c, --config PATH` | — | Scraper config file (`.toml` or `.json`). |
| `--print-config` | off | Print the effective config as TOML and exit. |
| `--fail-on-failures` | off | Exit with code `3` when at least one page failed. |
| `--fail-on-empty` | off | Exit with code `4` when no records were extracted. |
| `--overwrite` | off | Replace existing output files instead of refusing to start. |
| `-v, --verbose` | off | More logs: `-v` debug, `-vv` trace. |
| `-q, --quiet` | off | Only log warnings and errors. |
| `--log-json` | off | Emit logs as JSON lines on stderr. |

### Crawl scope and politeness

| Flag | Default | Meaning |
|---|---|---|
| `--max-pages N` | `100` | Maximum pages fetched. Redirect hops and `robots.txt` are not counted. |
| `--max-frontier N` | `100000` | Maximum queued URLs. Further discovered links are dropped. |
| `--max-depth N` | `0` | Link hops from the seeds. `0` fetches seeds and pagination only. |
| `--concurrency N` | `8` | Maximum concurrent requests overall. |
| `--per-origin-concurrency N` | `2` | Maximum concurrent requests to one origin. |
| `--delay-ms MS` | `500` | Minimum delay between requests to the same origin. |
| `--requests-per-sec RATE` | — | Maximum requests per second per origin. The stricter of this and `--delay-ms` wins. |
| `--same-domain BOOL` | `true` | Only follow links on the seeds' domains. Pass `--same-domain=false` to allow any domain. |
| `--allowed-domain DOMAIN` | — | Extra domain (and its subdomains) that links may lead to. Repeatable. |
| `--sitemap URL` | — | Add every page URL in a `sitemap.xml` (or sitemap index) as a seed. Repeatable. |
| `--sitemap-max-urls N` | `10000` | Most page URLs taken from sitemaps in one run. Extra URLs are dropped. |
| `--link-selector CSS` | `a[href], area[href]` | CSS selector for link discovery. |
| `--skip-extension EXT` | a built-in binary list | Never request URLs with this extension. Repeatable; replaces the built-in list. |
| `--include REGEX` | — | Follow only links whose URL matches. Repeatable. |
| `--exclude REGEX` | — | Never follow links whose URL matches. Repeatable. |
| `--next-selector CSS` | — | Selector for the "next page" link (pagination, followed at the same depth). |
| `--max-pagination-hops N` | `100` | Maximum pagination hops from the page that started a chain. |
| `--respect-nofollow BOOL` | `true` | Honor `<meta name="robots" content="nofollow">`. |
| `--max-crawl-delay-secs SECS` | `60` | Skip origins whose `robots.txt` asks for a longer `Crawl-delay`. |
| `--ignore-robots` | off | Do not fetch or obey `robots.txt`. Only for sites you are authorized to test. |
| `--no-cookies` | off | Do not store cookies between requests. |
| `--user-agent UA` | `rust-scraper/<version> (+repository URL)` | One descriptive identity, never rotated. |
| `--robots-token TOKEN` | `User-Agent` up to the first `/` | Product token matched against `robots.txt` groups. |
| `--header "NAME: VALUE"` | — | Extra request header, for example `--header "Accept-Language: en-GB"`. Repeatable; a later value wins. |

`--header` cannot set `Host`, `Content-Length`, `Connection` or
`Transfer-Encoding`, and it cannot set `User-Agent` — use `--user-agent` for
that. In a config file the same headers are a table:

```toml
[http.headers]
"Accept-Language" = "en-GB"
"X-Api-Key" = "secret"
```

### Extraction

| Flag | Default | Meaning |
|---|---|---|
| `--item CSS` | — | Selector for repeated items; each match yields one record. Without it each page yields one record. |
| `--field NAME=SELECTOR[@ATTR]` | — | Output field. Text by default; `@attr` reads an attribute. Repeatable; order sets column order. |
| `--extract-pages REGEX` | — | Only extract on pages whose URL matches. Other pages are still crawled for links. Repeatable. |

`NAME=SELECTOR` stores the element's whitespace-normalized text. Add `@attr` to
store an attribute instead (`link='h3 a@href'`). `href` and `src` values are
resolved to absolute URLs. Omit the selector (`id=@data-id`) to read an
attribute of the item element itself.

### Output and resume

| Flag | Default | Meaning |
|---|---|---|
| `--output-jsonl PATH` | — | JSON Lines output. `-` streams records on stdout. |
| `--output-csv PATH` | — | CSV output. Cannot be stdout. |
| `--failures PATH` | `failures.jsonl` next to the first output file | Where failed URLs are logged. |
| `--stats-json PATH` | — | Write the end-of-run statistics as one JSON object. |
| `--save-html DIR` | — | Save the HTML of every fetched page in `DIR`. Files are named `<hash>-<page>.html`. |
| `--resume-state PATH` | — | Checkpoint file. Created if missing; an interrupted crawl resumes from it. |
| `--checkpoint-interval-secs SECS` | `10` | Seconds between checkpoints. |
| `--csv-list-separator TEXT` | `" | "` | Separator that joins multi-valued fields in CSV cells. |
| `--csv-escape-formulas BOOL` | `true` | Prefix risky cells with `'` to block spreadsheet formula injection. |

At least one of `--output-jsonl` and `--output-csv` is required. Existing files
are not replaced unless you pass `--overwrite`. Stdout cannot be combined with
`--resume-state`, because stdout cannot be rewound.

### HTTP and network safety

| Flag | Default | Meaning |
|---|---|---|
| `--retries N` | `3` | Retries for network errors, `408`, `425`, `429` and `5xx`. |
| `--backoff-base-ms MS` | `500` | Base delay for retry backoff. |
| `--backoff-max-ms MS` | `30000` | Maximum delay for retry backoff. |
| `--max-retry-after-secs SECS` | `120` | A longer `Retry-After` fails the URL instead of stalling the crawl. |
| `--timeout-secs SECS` | `30` | Total timeout per request. |
| `--connect-timeout-secs SECS` | `10` | Connection timeout per request. |
| `--max-redirects N` | `5` | Redirects followed from one URL. Every hop is re-checked. |
| `--max-body-bytes BYTES` | `5242880` | Larger responses are aborted while streaming. |
| `--accept-content-type MIME` | `text/html`, `application/xhtml+xml` | MIME types to parse. Repeatable; replaces the default list. |
| `--proxy URL` | — | `http`, `https`, `socks5` or `socks5h` proxy. Without it, `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` are used. |
| `--no-env-proxy` | off | Ignore `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY` (`http.use_env_proxy = false`). |
| `--allow-ip CIDR` | — | Allow an IP or CIDR that is otherwise blocked (e.g. `127.0.0.1/32`). Repeatable. |
| `--allow-private-networks` | off | Allow loopback and private networks. Cloud metadata endpoints stay blocked. |

Private destinations are blocked by default. To scrape a local development
server, pass `--allow-ip 127.0.0.1/32`.

## Configuration file

A config file is TOML or JSON. Unknown keys are rejected, so a typo fails loudly
instead of being silently ignored. Every key has a default; the schema mirrors
the flag groups above.

```toml
seeds = ["https://books.toscrape.com/"]

[http]
user_agent = "AcmeBot/2.0 (+https://acme.example/bot)"
robots_token = "AcmeBot"            # optional; default is the UA up to the first '/'
timeout_secs = 30
connect_timeout_secs = 10
max_body_bytes = 5_242_880
max_redirects = 5
retries = 3
backoff_base_ms = 500
backoff_max_ms = 30_000
max_retry_after_secs = 120
proxy = "http://proxy.example:3128"   # optional
use_env_proxy = true
cookies = true
accept_content_types = ["text/html", "application/xhtml+xml"]

[http.headers]                        # optional extra request headers
"Accept-Language" = "en-GB"

[crawl]
max_pages = 60
max_depth = 1
concurrency = 8
per_origin_concurrency = 2
delay_ms = 1000
requests_per_sec = 1.0               # optional; stricter than delay_ms wins
same_domain = true
allowed_domains = ["cdn.example.com"] # extra domains links may lead to
sitemaps = ["https://books.toscrape.com/sitemap.xml"] # optional extra seeds
respect_robots = true
max_crawl_delay_secs = 60
max_frontier = 100_000

[links]
selector = "a[href], area[href]"
include = ['/catalogue/']
exclude = ['/category/']
skip_extensions = ["pdf", "zip", "png", "jpg"]  # never requested
respect_nofollow = true

[pagination]
selector = "li.next > a"
max_hops = 100

[extract]
item = "article.product_pod"
pages = ['/catalogue/']

[[extract.fields]]
name = "title"
selector = "h3 a"
attr = "title"
required = true

[[extract.fields]]
name = "link"
selector = "h3 a"
attr = "href"

[[extract.fields]]
name = "tags"
selector = ".tags a"
multiple = true

[output]
jsonl = "out/books.jsonl"
csv = "out/books.csv"
failures = "out/failures.jsonl"
stats_json = "out/stats.json"          # optional, written once at the end
checkpoint = "out/books-state.json"
checkpoint_interval_secs = 10
csv_list_separator = " | "
csv_escape_formulas = true
save_html = "out/pages"               # optional: keep every fetched page

[security]
allow_private_networks = false
allowed_ips = ["127.0.0.1/32"]
```

A field accepts `text` (default), `html`, `inner_html` or `attribute`. `attr`
implies `attribute`; `absolute_url` overrides URL resolution for attribute
fields. `required` drops items that miss the field and counts them as invalid.
`multiple` collects every match into a JSON array (CSV cells join them with
`csv_list_separator`).

## Output formats

JSON Lines: one object per line. Fields keep their configured order and every
record starts with `page_url` and `fetched_at` (RFC 3339, UTC).

```json
{"page_url":"https://books.toscrape.com/catalogue/a-light-in-the-attic_1000/index.html","fetched_at":"2026-01-01T12:00:00Z","title":"A Light in the Attic","link":"https://books.toscrape.com/catalogue/a-light-in-the-attic_1000/index.html","tags":["poetry","children"]}
```

A field that did not match is written as `null`; a `multiple` field that matched
nothing is `[]`.

CSV: a header row of `page_url,fetched_at,<field names>`, one row per record.
Missing values are empty cells. Cells that a spreadsheet would evaluate as a
formula (`=`, `+`, `-`, `@`, tab, carriage return) get a leading `'` unless the
value is numeric, which blocks formula injection (CWE-1236). Set
`csv_escape_formulas = false` to disable this.

## Failures log

The failures log is JSON Lines too, one entry per URL that did not produce a
record. It makes a crawl auditable: nothing is dropped silently.

```json
{"url":"https://example.com/broken","kind":"http_status","status":503,"reason":"HTTP 503 Service Unavailable","attempts":4,"depth":1,"parent":"https://example.com/","timestamp":"2026-01-01T12:00:05Z"}
```

| `kind` | Meaning |
|---|---|
| `network` | Timeout, connection error, DNS failure or truncated body. |
| `http_status` | A non-2xx response after retries. |
| `parse_miss` | The page was fetched but the rules produced no valid record. |
| `invalid_url` | Malformed seed URL or redirect `Location`. |
| `blocked` | Refused by the network policy (SSRF protection). |
| `body_too_large` | The response exceeded `max_body_bytes`. |
| `too_many_redirects` | The redirect chain exceeded `max_redirects`. |
| `robots_unreachable` | `robots.txt` could not be fetched, so the origin is treated as disallowed. |
| `internal` | A worker task failed unexpectedly. |

With `--stats-json PATH` the same numbers are written as one JSON object at the
end of the run, for automation:

```json
{
  "tool_version": "0.1.0",
  "status": "page_budget_reached",
  "resumed": false,
  "pending": 37,
  "elapsed_secs": 62.4,
  "failures_path": "out/failures.jsonl",
  "checkpoint_path": "out/state.json",
  "stats": {"pages_fetched": 60, "records_extracted": 58, "pages_failed": 2}
}
```

`status` is `completed`, `page_budget_reached` or `interrupted`.

## Resume and checkpoints

Pass `--resume-state PATH` (or set `output.checkpoint`) to make a crawl
resumable:

```sh
rust-scraper --config scraper.toml --resume-state out/state.json
# ... press Ctrl+C, or lose power ...
rust-scraper --config scraper.toml --resume-state out/state.json
```

The first run creates the checkpoint file. Every `checkpoint_interval_secs`
seconds, and on a graceful shutdown, the crawler writes a checkpoint that holds
the de-duplication set, the pending frontier (including in-flight pages), the
counters and the byte offset of every output file. The file is replaced
atomically (temp file, `fsync`, rename), and each output is `fsync`ed before its
offset is recorded, so a checkpoint never points past durable data.

Resuming is deterministic. Each output is truncated back to its recorded
offset, the frontier is restored in its original order, and only pages that were
not committed are fetched again. Records already written are neither lost nor
duplicated.

Rules that protect you:

- Outputs cannot change between runs. Resuming with a different `--output-jsonl`,
  `--output-csv` or extraction schema is an error; delete the checkpoint to
  start over.
- The checkpoint must match the running tool version's format.
- A corrupt checkpoint is an error, never a silent fresh start.
- You can raise `--max-pages` and resume to continue a crawl that stopped at the
  page budget.
- Resuming a finished crawl fetches nothing.

## Exit codes and summary

The crawl always prints a summary to stderr, even with `-q`:

```text
── crawl summary ───────────────────────────────
  status             page budget reached (37 left in the queue)
  pages fetched      60
  pages skipped      4 (robots_disallowed: 3, content_type: 1)
  pages failed       2 (http_status: 2)
  parse misses       0
  records extracted  58
  links queued       214
  sitemap seeds      52
  redirects followed 3
  retries            1
  downloaded         2.4 MiB
  elapsed            1m 2s
  failures log       out/failures.jsonl
  resume with        --resume-state out/state.json (same outputs)
```

| Exit code | Meaning |
|---|---|
| `0` | The crawl finished, or the page budget was reached. Check the summary and failures log. |
| `1` | Fatal error: bad configuration, unwritable output, corrupt checkpoint, ... |
| `2` | Invalid command line (from `clap`). |
| `3` | The crawl finished, but pages failed and `--fail-on-failures` is set. |
| `4` | The crawl finished, but no records were extracted and `--fail-on-empty` is set. |
| `130` | Interrupted by Ctrl+C / SIGTERM; state was saved if a checkpoint is configured. |

A failed URL is not a fatal error: it is logged and the crawl continues. Add
`--fail-on-failures` to make the exit code check for failed pages, for example
in a cron job or a CI step. Use the summary and the failures log to judge data
quality.

## robots.txt and politeness

`robots.txt` is fetched once per origin, cached for the run, and matched
according to RFC 9309. The product token comes from `http.robots_token` or, by
default, from the `User-Agent` up to the first `/` (`AcmeBot/2.0 (...)` matches
the `AcmeBot` group).

- A disallowed URL is skipped and counted under `robots_disallowed`.
- A `Crawl-delay` longer than `crawl.max_crawl_delay_secs` skips the origin.
- `<meta name="robots" content="nofollow">` stops link discovery on that page.
- `noindex` (`<meta name="robots" content="noindex">` or
  `X-Robots-Tag: noindex`) skips extraction on that page; links are still
  followed unless the page also says `nofollow`.
- An `X-Robots-Tag: nofollow` response header stops link discovery. A rule that
  names another agent (`googlebot: nofollow`) does not apply to this crawler.
- A missing `robots.txt` allows the origin; an unreachable one disallows it
  (`robots_unreachable` in the failures log).
- Redirect hops are checked against `robots.txt` as well as the target's scope.

Use `--ignore-robots` only on sites you are authorized to test.

## Recipes

Scrape one page and stream JSON Lines through a pipe:

```sh
rust-scraper --urls https://example.com/ \
  --field title=h1 --field description='meta[name=description]@content' \
  --output-jsonl - | jq -c .
```

Send an API key and a language header with every request (keep the key in an
environment variable):

```sh
rust-scraper --urls https://api.example.com/items \
  --header "Authorization: Bearer $API_TOKEN" \
  --header "Accept-Language: en-GB" \
  --field name=h1 --output-jsonl out/items.jsonl
```

A later `--header` with the same name replaces an earlier one. `Host`,
`Content-Length`, `Connection` and `Transfer-Encoding` are rejected.

Scrape a local development server (private addresses are blocked by default):

```sh
rust-scraper --urls http://127.0.0.1:3000/ --allow-ip 127.0.0.1/32 \
  --max-depth 2 --delay-ms 0 --field title=h1 --output-csv out/local.csv
```

Crawl only blog posts and never category pages, keeping the same output files
across runs:

```sh
rust-scraper --urls https://blog.example/ --max-depth 3 \
  --include '/posts/' --exclude '/category/' \
  --item article.post --field title=h2 --field link='h2 a@href' \
  --output-jsonl out/posts.jsonl --resume-state out/posts-state.json
```

Start from the site's sitemap instead of the home page, and keep only pages
under `/products/`:

```sh
rust-scraper --sitemap https://shop.example/sitemap.xml --max-depth 0 \
  --include '/products/' --item 'div.product' \
  --field name=h2 --field price='.price@data-cents' \
  --output-jsonl out/products.jsonl
```

Sitemap URLs outside the crawl scope are dropped. A broken sitemap is logged and
skipped; the crawl still runs with any seeds you gave.

Use the crawler as a library:

```rust
use rust_scraper::{Config, Crawler, FieldConfig, Settings};
use tokio_util::sync::CancellationToken;

async fn crawl() -> anyhow::Result<()> {
    let mut config = Config::default();
    config.seeds = vec!["https://example.com/".into()];
    config.extract.fields = vec![FieldConfig::new("title", "h1").required()];
    config.output.jsonl = Some("out/items.jsonl".into());
    let report = Crawler::new(Settings::from_config(config)?)
        .run(CancellationToken::new())
        .await?;
    println!("{}", report.summary());
    Ok(())
}
```

## Troubleshooting

**The crawl found no records.** Read the failures log: `parse_miss` means the
page loaded but the selectors did not match. Check the item selector and field
selectors against the real HTML, and check `extract.pages` if you set it.

**A local page is blocked by the network policy.** Private addresses are blocked
by default. Add `--allow-ip 127.0.0.1/32` (or the exact address you need). Do not
widen the range more than necessary.

**Pages are skipped as `robots_disallowed`.** The site's `robots.txt` forbids
them. That is the crawler working as intended: ask the site owner or find another
source. `--ignore-robots` is only for sites you own or are authorized to test.

**Pages are skipped as `crawl_delay_too_long`.** The site's `robots.txt` asks
for a `Crawl-delay` longer than `--max-crawl-delay-secs` (default 60). The
crawler skips that origin instead of waiting. Raise the limit with
`--max-crawl-delay-secs`, or leave it and respect the site's request.

**The crawl stops at "page budget reached".** Raise `--max-pages` and run again
with the same `--resume-state` and outputs; the crawl continues where it stopped.

**"The JSONL output already exists".** Pass `--overwrite` for a fresh crawl, or
`--resume-state` to continue the earlier one.

**"Checkpoint was written with different extraction/output settings".** The
field list or output files changed. Use the original settings, or delete the
checkpoint and start a fresh crawl.

**Resume says an output "is shorter" than the checkpoint expects.** The file
was edited, truncated or replaced after the checkpoint was written. Restore the
file, or delete the checkpoint and its outputs to start a fresh crawl.

**The crawl is slower than expected.** The per-origin delay (or the site's
`Crawl-delay`) is the limit. More concurrency helps only across many origins; it
will not make one origin faster, and it should not be used to bypass a limit.

**Links are skipped.** Check `links.include` / `links.exclude`, the
`skip_extensions` list (`.pdf`, `.zip`, images, ...) and `crawl.allowed_domains`.

## How it works

One coordinator task owns all crawl state: the frontier, the set of seen URLs,
the page budget, the outputs and the checkpoints. A bounded pool of workers does
robots.txt checks, rate-limited fetching and HTML parsing. Workers send owned
results back, so no lock guards the frontier or the outputs.

The frontier is a priority queue: redirect hops go first because they continue a
page that already started, and everything else runs in discovery order. Link
discovery is breadth-first, and pagination is interleaved with the links found
on each listing page, so a catalogue is explored page by page instead of
finishing every listing before any detail page.

Commit order is fixed. A page's records and failures are written and flushed
before its links are queued, and a checkpoint is taken only between commits.
That is why a resume can truncate outputs to the checkpoint offsets and refetch
the pending pages without losing or duplicating a record.

HTML parsing runs on blocking threads and returns owned strings and URLs, so
nothing borrowed from the parser crosses back into async code.

Politeness is enforced by two permits, not by the number of workers:
`per_origin_concurrency` limits requests to one origin and `concurrency` limits
requests overall. A worker that waits for a busy origin's permit does not hold a
request slot, so the other origins keep going. Before this, a run of links from
one origin filled the whole pool and the crawl of other origins started late.
The order is the same for the delay: a request waits for its origin's turn
first, then takes the shared slot, and it gives the slot back before a retry
back-off. A request that is only sleeping never blocks another origin.

## Security

The crawler treats every URL as untrusted, including redirect targets and links
found in HTML.

- Only `http` and `https` are fetched. URLs with embedded credentials are
  refused.
- Ports that browsers block (SMTP, SSH, DNS, Redis, ... — the WHATWG "bad port"
  list) are refused, which stops cross-protocol requests.
- Loopback, RFC 1918, CGNAT, link-local, unique-local, multicast and
  documentation ranges are blocked by default. Single-label and known local
  host names (`localhost`, `*.internal`, `*.lan`, ...) are blocked too.
- DNS answers are validated, so a public name that resolves to a private address
  is refused. The peer address is checked again after connecting.
- Cloud metadata endpoints (`169.254.169.254`, `fd00:ec2::254`, Alibaba, Azure,
  Oracle, ...) stay blocked even with `--allow-private-networks`. Only an
  explicit `--allow-ip` entry can open one.
- CSV cells that a spreadsheet would evaluate as formulas are escaped.
- Proxy passwords are redacted in logs.
- Outputs are never replaced without `--overwrite`, and a checkpoint never points
  past durable data.

## Limitations

- No JavaScript rendering. Only the HTML the server returns is parsed. For
  client-rendered sites, use a headless browser and feed the rendered HTML to a
  parser instead.
- Sitemaps are read once at start-up, up to 100 files and `--sitemap-max-urls`
  URLs (default 10000). Later changes to a sitemap need a new run. A sitemap
  redirect is logged and skipped: give the final URL to `--sitemap`.
- One record layout per run. All pages share the same field list; use
  `extract.pages` to choose which pages produce records.
- Resume state is tied to the tool's checkpoint format and to one extraction
  schema. A different field list needs a fresh checkpoint.

## Development

```sh
cargo build --release   # build the binary
cargo test              # unit + integration tests
cargo fmt --check       # formatting
cargo clippy --all-targets -- -D warnings
```

The integration tests run against local `axum` mock servers on ephemeral
ports, so they need no network access. They cover redirects, robots.txt,
rate limits, page and depth budgets, crawl resume and the CLI contract.

## License

No license file is committed yet. Treat the code as all rights reserved until
the repository owner adds one.
