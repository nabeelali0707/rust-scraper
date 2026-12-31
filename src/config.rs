//! Configuration: CLI flags, the TOML/JSON scraper-config schema, validation,
//! and one-time compilation of CSS selectors and regexes.
//!
//! Precedence: CLI flags > config file > built-in defaults. The schema uses
//! `deny_unknown_fields`, so a typo in a config file is an error rather than a
//! silently ignored setting. Every selector and regex is compiled exactly once,
//! in [`Settings::from_config`], and reused for the whole crawl.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{ArgAction, Parser};
use ipnet::IpNet;
use regex::{Regex, RegexBuilder};
use scraper::Selector;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::parser::{DEFAULT_LINK_SELECTOR, ExtractRules, FieldKind, FieldRule};
use crate::ssrf::NetPolicy;

/// Default identity: one descriptive User-Agent with a contact URL. It is never rotated.
pub const DEFAULT_USER_AGENT: &str = concat!(
    "rust-scraper/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/nabeelali0707/rust-scraper)"
);

/// Column names reserved for record metadata (JSONL keys and CSV columns).
pub const RESERVED_COLUMNS: [&str; 2] = ["page_url", "fetched_at"];

const EXAMPLES: &str = "\
Examples:
  # Extract one record per page from a single URL
  rust-scraper --urls https://example.com/ --field title=h1 --output-jsonl out/items.jsonl

  # Crawl a catalogue: follow pagination, extract repeated items, resumable
  rust-scraper --config scraper.toml --resume-state out/state.json

  # Scrape a local development server (private addresses are blocked by default)
  rust-scraper --urls http://127.0.0.1:3000/ --allow-ip 127.0.0.1/32 --field title=h1 --output-csv out/items.csv";

/// A fast, polite, fault-tolerant async web scraper.
///
/// Fetches seed URLs (optionally following same-domain links and pagination),
/// extracts fields with CSS selectors and writes JSON Lines and/or CSV.
/// robots.txt is respected and requests to private networks are blocked by default.
#[derive(Debug, Parser)]
#[command(name = "rust-scraper", version, after_long_help = EXAMPLES)]
pub struct Cli {
    /// Seed URL(s). Repeat the flag or pass several values.
    #[arg(long = "urls", value_name = "URL", num_args = 1.., action = ArgAction::Append)]
    pub urls: Vec<String>,

    /// Read seed URLs from a text file: one URL per line; lines that start with `#` are ignored.
    #[arg(long, value_name = "PATH")]
    pub urls_file: Option<PathBuf>,

    /// Scraper config file (.toml or .json). CLI flags override its values.
    #[arg(long, short = 'c', value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Maximum concurrent requests overall [default: 8].
    #[arg(long, value_name = "N")]
    pub concurrency: Option<usize>,

    /// Maximum concurrent requests to one origin [default: 2].
    #[arg(long, value_name = "N")]
    pub per_origin_concurrency: Option<usize>,

    /// Minimum delay between requests to the same origin, in milliseconds [default: 500].
    #[arg(long, value_name = "MS")]
    pub delay_ms: Option<u64>,

    /// Maximum requests per second to the same origin (the stricter of this and --delay-ms wins).
    #[arg(long, value_name = "RATE")]
    pub requests_per_sec: Option<f64>,

    /// Maximum number of pages to fetch [default: 100].
    #[arg(long, value_name = "N")]
    pub max_pages: Option<u64>,

    /// Maximum queued URLs; further discovered links are dropped [default: 100000].
    #[arg(long, value_name = "N")]
    pub max_frontier: Option<usize>,

    /// How many link hops to follow from the seeds; 0 = seeds (and pagination) only [default: 0].
    #[arg(long, value_name = "N")]
    pub max_depth: Option<u32>,

    /// Extra domain (and its subdomains) that links may lead to. Repeatable.
    #[arg(long = "allowed-domain", value_name = "DOMAIN")]
    pub allowed_domains: Vec<String>,

    /// sitemap.xml URL whose page URLs are added as seeds. Repeatable.
    #[arg(long = "sitemap", value_name = "URL")]
    pub sitemaps: Vec<String>,

    /// Most page URLs taken from sitemaps in one run [default: 10000].
    #[arg(long, value_name = "N")]
    pub sitemap_max_urls: Option<usize>,

    /// Skip origins whose robots.txt asks for a longer Crawl-delay, in seconds [default: 60].
    #[arg(long, value_name = "SECS")]
    pub max_crawl_delay_secs: Option<f64>,

    /// Only follow links on the seeds' domains [default: true]. Use --same-domain=false to allow any domain.
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub same_domain: Option<bool>,

    /// Retries for network errors, 408/425/429 and 5xx responses [default: 3].
    #[arg(long, value_name = "N")]
    pub retries: Option<u32>,

    /// Base delay for retry backoff, in milliseconds [default: 500].
    #[arg(long, value_name = "MS")]
    pub backoff_base_ms: Option<u64>,

    /// Maximum delay for retry backoff, in milliseconds [default: 30000].
    #[arg(long, value_name = "MS")]
    pub backoff_max_ms: Option<u64>,

    /// Fail a URL when the server asks to retry after more than this many seconds [default: 120].
    #[arg(long, value_name = "SECS")]
    pub max_retry_after_secs: Option<u64>,

    /// Proxy URL (http, https, socks5, socks5h). Without it, HTTPS_PROXY/HTTP_PROXY/ALL_PROXY are used.
    #[arg(long, value_name = "URL")]
    pub proxy: Option<String>,

    /// Write records as JSON Lines ("-" for stdout).
    #[arg(long, value_name = "PATH")]
    pub output_jsonl: Option<PathBuf>,

    /// Write records as CSV.
    #[arg(long, value_name = "PATH")]
    pub output_csv: Option<PathBuf>,

    /// Where failed URLs are logged [default: failures.jsonl next to the first output file].
    #[arg(long, value_name = "PATH")]
    pub failures: Option<PathBuf>,

    /// Write the end-of-run statistics as JSON.
    #[arg(long, value_name = "PATH")]
    pub stats_json: Option<PathBuf>,

    /// Checkpoint file. Created if missing; an interrupted crawl resumes from it.
    #[arg(long, value_name = "PATH")]
    pub resume_state: Option<PathBuf>,

    /// Seconds between checkpoints [default: 10].
    #[arg(long, value_name = "SECS")]
    pub checkpoint_interval_secs: Option<u64>,

    /// Separator used to join multi-valued fields in CSV cells [default: " | "].
    #[arg(long, value_name = "TEXT")]
    pub csv_list_separator: Option<String>,

    /// Escape cells a spreadsheet would evaluate as formulas [default: true].
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub csv_escape_formulas: Option<bool>,

    /// Do not fetch or obey robots.txt. Only for sites you are authorized to test.
    #[arg(long)]
    pub ignore_robots: bool,

    /// Do not store cookies between requests.
    #[arg(long)]
    pub no_cookies: bool,

    /// User-Agent header: one descriptive identity, never rotated.
    #[arg(long, value_name = "UA")]
    pub user_agent: Option<String>,

    /// Extra request header, as `NAME: VALUE`. Repeatable; a later value wins.
    #[arg(long = "header", value_name = "NAME: VALUE")]
    pub headers: Vec<String>,

    /// Product token matched against robots.txt groups [default: the User-Agent up to the first `/`].
    #[arg(long, value_name = "TOKEN")]
    pub robots_token: Option<String>,

    /// CSS selector for repeated items; each match yields one record.
    #[arg(long, value_name = "SELECTOR")]
    pub item: Option<String>,

    /// Field to extract: NAME=SELECTOR (text) or NAME=SELECTOR@ATTR (attribute). Repeatable.
    #[arg(long = "field", value_name = "NAME=SELECTOR[@ATTR]")]
    pub fields: Vec<String>,

    /// CSS selector for the "next page" link (pagination).
    #[arg(long, value_name = "SELECTOR")]
    pub next_selector: Option<String>,

    /// Maximum pagination hops from the page that started a chain [default: 100].
    #[arg(long, value_name = "N")]
    pub max_pagination_hops: Option<u32>,

    /// Honor <meta name="robots" content="nofollow"> [default: true].
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub respect_nofollow: Option<bool>,

    /// CSS selector for link discovery (default: `a[href], area[href]`).
    #[arg(long, value_name = "SELECTOR")]
    pub link_selector: Option<String>,

    /// Never request URLs with this file extension. Repeatable; replaces the
    /// built-in binary list.
    #[arg(long = "skip-extension", value_name = "EXT")]
    pub skip_extensions: Vec<String>,

    /// Ignore HTTP_PROXY, HTTPS_PROXY, ALL_PROXY and NO_PROXY.
    #[arg(long)]
    pub no_env_proxy: bool,

    /// Only follow discovered links whose URL matches this regex. Repeatable.
    #[arg(long = "include", value_name = "REGEX")]
    pub include: Vec<String>,

    /// Never follow links whose URL matches this regex. Repeatable.
    #[arg(long = "exclude", value_name = "REGEX")]
    pub exclude: Vec<String>,

    /// Only extract records on pages whose URL matches this regex (other pages
    /// are still crawled for links). Repeatable.
    #[arg(long = "extract-pages", value_name = "REGEX")]
    pub extract_pages: Vec<String>,

    /// Maximum response body size in bytes [default: 5242880].
    #[arg(long, value_name = "BYTES")]
    pub max_body_bytes: Option<u64>,

    /// MIME type to parse. Repeatable; replaces the default list.
    #[arg(long = "accept-content-type", value_name = "MIME")]
    pub accept_content_types: Vec<String>,

    /// Maximum redirects followed from one URL [default: 5].
    #[arg(long, value_name = "N")]
    pub max_redirects: Option<u32>,

    /// Total timeout per request in seconds [default: 30].
    #[arg(long, value_name = "SECS")]
    pub timeout_secs: Option<u64>,

    /// TCP/TLS connection timeout per request in seconds [default: 10].
    #[arg(long, value_name = "SECS")]
    pub connect_timeout_secs: Option<u64>,

    /// Allow an IP or CIDR that would otherwise be blocked (e.g. 127.0.0.1/32). Repeatable.
    #[arg(long = "allow-ip", value_name = "CIDR")]
    pub allow_ips: Vec<String>,

    /// Allow loopback and private networks (cloud metadata endpoints stay blocked).
    #[arg(long)]
    pub allow_private_networks: bool,

    /// Replace existing output files instead of refusing to start.
    #[arg(long)]
    pub overwrite: bool,

    /// Print the effective configuration as TOML and exit.
    #[arg(long)]
    pub print_config: bool,

    /// Exit with code 3 when at least one page failed (for cron jobs and CI).
    #[arg(long)]
    pub fail_on_failures: bool,

    /// Exit with code 4 when no records were extracted (for cron jobs and CI).
    #[arg(long)]
    pub fail_on_empty: bool,

    /// Save the HTML of every fetched page in this directory.
    #[arg(long, value_name = "DIR")]
    pub save_html: Option<PathBuf>,

    /// More detailed logs (-v debug, -vv trace).
    #[arg(short, long, action = ArgAction::Count, conflicts_with = "quiet")]
    pub verbose: u8,

    /// Only log warnings and errors.
    #[arg(short, long)]
    pub quiet: bool,

    /// Emit logs as JSON lines (to stderr).
    #[arg(long)]
    pub log_json: bool,
}

impl Cli {
    /// Applies CLI overrides on top of a config loaded from file (or defaults).
    pub fn apply(&self, config: &mut Config) -> Result<()> {
        config.seeds.extend(self.urls.iter().cloned());
        if let Some(path) = &self.urls_file {
            config.seeds.extend(read_url_list(path)?);
        }
        set(&mut config.crawl.concurrency, self.concurrency);
        set(
            &mut config.crawl.per_origin_concurrency,
            self.per_origin_concurrency,
        );
        set(&mut config.crawl.delay_ms, self.delay_ms);
        if self.requests_per_sec.is_some() {
            config.crawl.requests_per_sec = self.requests_per_sec;
        }
        set(&mut config.crawl.max_pages, self.max_pages);
        set(&mut config.crawl.max_frontier, self.max_frontier);
        set(&mut config.crawl.max_depth, self.max_depth);
        set(&mut config.crawl.same_domain, self.same_domain);
        set(
            &mut config.crawl.max_crawl_delay_secs,
            self.max_crawl_delay_secs,
        );
        set(&mut config.http.retries, self.retries);
        set(&mut config.http.backoff_base_ms, self.backoff_base_ms);
        set(&mut config.http.backoff_max_ms, self.backoff_max_ms);
        set(
            &mut config.http.max_retry_after_secs,
            self.max_retry_after_secs,
        );
        if self.proxy.is_some() {
            config.http.proxy = self.proxy.clone();
        }
        set_path(&mut config.output.jsonl, &self.output_jsonl);
        set_path(&mut config.output.csv, &self.output_csv);
        set_path(&mut config.output.failures, &self.failures);
        set_path(&mut config.output.stats_json, &self.stats_json);
        set_path(&mut config.output.checkpoint, &self.resume_state);
        set_path(&mut config.output.save_html, &self.save_html);
        set(
            &mut config.output.checkpoint_interval_secs,
            self.checkpoint_interval_secs,
        );
        if let Some(separator) = &self.csv_list_separator {
            config.output.csv_list_separator.clone_from(separator);
        }
        set(
            &mut config.output.csv_escape_formulas,
            self.csv_escape_formulas,
        );
        if self.ignore_robots {
            config.crawl.respect_robots = false;
        }
        if self.no_cookies {
            config.http.cookies = false;
        }
        set(&mut config.http.user_agent, self.user_agent.clone());
        for spec in &self.headers {
            let (name, value) = parse_header_arg(spec)?;
            config.http.headers.insert(name, value);
        }
        if self.robots_token.is_some() {
            config.http.robots_token = self.robots_token.clone();
        }
        if self.item.is_some() {
            config.extract.item = self.item.clone();
        }
        if !self.fields.is_empty() {
            config.extract.fields = self
                .fields
                .iter()
                .map(|spec| parse_field_spec(spec))
                .collect::<Result<_>>()?;
        }
        if self.next_selector.is_some() {
            config.pagination.selector = self.next_selector.clone();
        }
        set(&mut config.pagination.max_hops, self.max_pagination_hops);
        set(&mut config.links.respect_nofollow, self.respect_nofollow);
        config
            .crawl
            .allowed_domains
            .extend(self.allowed_domains.iter().cloned());
        config.crawl.sitemaps.extend(self.sitemaps.iter().cloned());
        set(&mut config.crawl.sitemap_max_urls, self.sitemap_max_urls);
        if let Some(selector) = &self.link_selector {
            config.links.selector.clone_from(selector);
        }
        if !self.skip_extensions.is_empty() {
            config.links.skip_extensions = self
                .skip_extensions
                .iter()
                .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|ext| !ext.is_empty())
                .collect();
        }
        if self.no_env_proxy {
            config.http.use_env_proxy = false;
        }
        config.links.include.extend(self.include.iter().cloned());
        config.links.exclude.extend(self.exclude.iter().cloned());
        config
            .extract
            .pages
            .extend(self.extract_pages.iter().cloned());
        set(&mut config.http.max_body_bytes, self.max_body_bytes);
        if !self.accept_content_types.is_empty() {
            config.http.accept_content_types = self
                .accept_content_types
                .iter()
                .map(|mime| mime.trim().to_owned())
                .collect();
        }
        set(&mut config.http.max_redirects, self.max_redirects);
        set(&mut config.http.timeout_secs, self.timeout_secs);
        set(
            &mut config.http.connect_timeout_secs,
            self.connect_timeout_secs,
        );
        config
            .security
            .allowed_ips
            .extend(self.allow_ips.iter().cloned());
        if self.allow_private_networks {
            config.security.allow_private_networks = true;
        }
        if self.overwrite {
            config.output.overwrite = true;
        }
        Ok(())
    }
}

/// Reads seed URLs from a text file. Blank lines, `#` comments and a UTF-8 BOM
/// are ignored, so files can be edited by hand or generated easily.
pub fn read_url_list(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read URL list {}", path.display()))?;
    Ok(text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect())
}

fn set<T>(target: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *target = value;
    }
}

fn set_path(target: &mut Option<PathBuf>, value: &Option<PathBuf>) {
    if value.is_some() {
        target.clone_from(value);
    }
}

/// Loads the config file named by `--config` (if any) and applies CLI overrides.
pub fn load(cli: &Cli) -> Result<Config> {
    let mut config = match &cli.config {
        Some(path) => Config::from_path(path)?,
        None => Config::default(),
    };
    cli.apply(&mut config)?;
    Ok(config)
}

/// The complete scraper configuration schema (`scraper.toml` / `scraper.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Seed URLs the crawl starts from.
    pub seeds: Vec<String>,
    pub http: HttpConfig,
    pub crawl: CrawlConfig,
    pub links: LinksConfig,
    pub pagination: PaginationConfig,
    pub extract: ExtractConfig,
    pub output: OutputConfig,
    pub security: SecurityConfig,
}

impl Config {
    /// Reads a `.toml` or `.json` config file.
    pub fn from_path(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);
        match extension.as_deref() {
            Some("toml") => toml::from_str(&text)
                .with_context(|| format!("invalid TOML config {}", path.display())),
            Some("json") => serde_json::from_str(&text)
                .with_context(|| format!("invalid JSON config {}", path.display())),
            _ => bail!(
                "unsupported config format for {} (expected .toml or .json)",
                path.display()
            ),
        }
    }
}

/// HTTP client behavior.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpConfig {
    /// The single User-Agent sent with every request.
    pub user_agent: String,
    /// Product token matched against robots.txt `User-agent` lines
    /// (default: the User-Agent up to the first `/`).
    pub robots_token: Option<String>,
    pub timeout_secs: u64,
    pub connect_timeout_secs: u64,
    /// Larger responses are aborted while streaming (decompressed size).
    pub max_body_bytes: u64,
    pub max_redirects: u32,
    /// Retries after the first attempt, for network errors, 408/425/429 and 5xx.
    pub retries: u32,
    pub backoff_base_ms: u64,
    pub backoff_max_ms: u64,
    /// A `Retry-After` longer than this fails the URL instead of stalling the crawl.
    pub max_retry_after_secs: u64,
    pub proxy: Option<String>,
    /// Honor HTTPS_PROXY / HTTP_PROXY / ALL_PROXY / NO_PROXY when `proxy` is unset.
    pub use_env_proxy: bool,
    pub cookies: bool,
    /// MIME types that are parsed; anything else is skipped without downloading the body.
    pub accept_content_types: Vec<String>,
    /// Extra request headers sent with every request (name → value).
    /// Set `User-Agent` with [`HttpConfig::user_agent`] instead.
    pub headers: BTreeMap<String, String>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            robots_token: None,
            timeout_secs: 30,
            connect_timeout_secs: 10,
            max_body_bytes: 5 * 1024 * 1024,
            max_redirects: 5,
            retries: 3,
            backoff_base_ms: 500,
            backoff_max_ms: 30_000,
            max_retry_after_secs: 120,
            proxy: None,
            use_env_proxy: true,
            cookies: true,
            accept_content_types: vec!["text/html".into(), "application/xhtml+xml".into()],
            headers: BTreeMap::new(),
        }
    }
}

/// Crawl limits and politeness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CrawlConfig {
    /// Maximum pages fetched (redirect hops and robots.txt are not counted).
    pub max_pages: u64,
    /// Link hops from the seeds. Pagination does not increase depth.
    pub max_depth: u32,
    pub concurrency: usize,
    pub per_origin_concurrency: usize,
    /// Minimum spacing between requests to one origin.
    pub delay_ms: u64,
    pub requests_per_sec: Option<f64>,
    /// Restrict discovered links to the seeds' domains (and their subdomains).
    pub same_domain: bool,
    /// Extra domains (and their subdomains) links may lead to.
    pub allowed_domains: Vec<String>,
    /// sitemap.xml URLs whose page URLs are added as seeds.
    pub sitemaps: Vec<String>,
    /// Most page URLs taken from sitemaps in one run; extra URLs are dropped.
    pub sitemap_max_urls: usize,
    pub respect_robots: bool,
    /// Origins whose robots.txt asks for a longer Crawl-delay are skipped.
    pub max_crawl_delay_secs: f64,
    /// Maximum queued URLs; further discovered links are dropped.
    pub max_frontier: usize,
}

impl Default for CrawlConfig {
    fn default() -> Self {
        Self {
            max_pages: 100,
            max_depth: 0,
            concurrency: 8,
            per_origin_concurrency: 2,
            delay_ms: 500,
            requests_per_sec: None,
            same_domain: true,
            allowed_domains: Vec::new(),
            sitemaps: Vec::new(),
            sitemap_max_urls: 10_000,
            respect_robots: true,
            max_crawl_delay_secs: 60.0,
            max_frontier: 100_000,
        }
    }
}

/// Link discovery (active when `crawl.max_depth > 0`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinksConfig {
    pub selector: String,
    /// If non-empty, a link must match at least one of these regexes.
    pub include: Vec<String>,
    /// Links matching any of these regexes are never followed.
    pub exclude: Vec<String>,
    /// File extensions that are never requested.
    pub skip_extensions: Vec<String>,
    /// Honor `<meta name="robots" content="nofollow">`.
    pub respect_nofollow: bool,
}

impl Default for LinksConfig {
    fn default() -> Self {
        Self {
            selector: DEFAULT_LINK_SELECTOR.to_owned(),
            include: Vec::new(),
            exclude: Vec::new(),
            skip_extensions: [
                "7z", "avi", "bin", "bmp", "bz2", "css", "csv", "dmg", "doc", "docx", "eot", "exe",
                "flac", "gif", "gz", "ico", "iso", "jar", "jpeg", "jpg", "js", "json", "m4a",
                "m4v", "mkv", "mov", "mp3", "mp4", "mpeg", "mpg", "msi", "ogg", "otf", "pdf",
                "png", "ppt", "pptx", "rar", "rss", "svg", "tar", "tgz", "tif", "tiff", "ttf",
                "wav", "webm", "webp", "woff", "woff2", "xls", "xlsx", "xml", "zip",
            ]
            .map(String::from)
            .to_vec(),
            respect_nofollow: true,
        }
    }
}

/// Pagination: "next page" links are followed at the same depth.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PaginationConfig {
    pub selector: Option<String>,
    /// Maximum pagination hops from any page that started a chain.
    pub max_hops: u32,
}

impl Default for PaginationConfig {
    fn default() -> Self {
        Self {
            selector: None,
            max_hops: 100,
        }
    }
}

/// Record extraction.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExtractConfig {
    /// Selector for repeated items; without it each page yields one record.
    pub item: Option<String>,
    /// Only extract on pages whose URL matches one of these regexes (empty = every page).
    pub pages: Vec<String>,
    /// Output fields, in column order.
    pub fields: Vec<FieldConfig>,
}

/// One output field.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldConfig {
    pub name: String,
    /// CSS selector relative to the item (or page). Omit to use the item element itself.
    #[serde(default)]
    pub selector: Option<String>,
    /// `text` (default), `html`, `inner_html` or `attribute`.
    #[serde(default)]
    pub kind: Option<FieldKind>,
    /// Attribute to read; implies `kind = "attribute"`.
    #[serde(default)]
    pub attr: Option<String>,
    /// Items missing a required field are dropped (and counted as invalid).
    #[serde(default)]
    pub required: bool,
    /// Collect every match into a list instead of the first one.
    #[serde(default)]
    pub multiple: bool,
    /// Resolve attribute values against the page URL (default: true for `href`/`src`).
    #[serde(default)]
    pub absolute_url: Option<bool>,
}

impl FieldConfig {
    /// A text field: `name` extracted with `selector`.
    pub fn new(name: impl Into<String>, selector: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            selector: Some(selector.into()),
            ..Self::default()
        }
    }

    pub fn attr(mut self, attribute: impl Into<String>) -> Self {
        self.attr = Some(attribute.into());
        self
    }

    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    pub fn multiple(mut self) -> Self {
        self.multiple = true;
        self
    }
}

/// Output files and checkpointing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    pub jsonl: Option<PathBuf>,
    pub csv: Option<PathBuf>,
    pub failures: Option<PathBuf>,
    /// Machine-readable end-of-run statistics (`--stats-json`).
    pub stats_json: Option<PathBuf>,
    /// Checkpoint file (`--resume-state`).
    pub checkpoint: Option<PathBuf>,
    pub checkpoint_interval_secs: u64,
    pub overwrite: bool,
    /// Separator used for multi-valued fields in CSV.
    pub csv_list_separator: String,
    /// Prefix cells that spreadsheet apps would evaluate as formulas with `'`.
    pub csv_escape_formulas: bool,
    /// Directory that receives the HTML of every fetched page (`--save-html`).
    pub save_html: Option<PathBuf>,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            jsonl: None,
            csv: None,
            failures: None,
            stats_json: None,
            checkpoint: None,
            checkpoint_interval_secs: 10,
            overwrite: false,
            csv_list_separator: " | ".to_owned(),
            csv_escape_formulas: true,
            save_html: None,
        }
    }
}

/// Network destination policy (SSRF protection).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    /// Allow loopback, RFC 1918, CGNAT, link-local and unique-local addresses.
    pub allow_private_networks: bool,
    /// IPs/CIDRs allowed even if they would be blocked (including metadata endpoints).
    pub allowed_ips: Vec<String>,
}

/// Which requests a proxy applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyScope {
    All,
    Http,
    Https,
}

/// A resolved proxy setting.
#[derive(Debug, Clone)]
pub struct ProxySpec {
    pub url: Url,
    pub scope: ProxyScope,
    /// Where it came from (`--proxy`, `HTTPS_PROXY`, ...), for logs.
    pub source: String,
}

impl ProxySpec {
    /// The proxy URL with any password hidden, safe for logs.
    pub fn redacted(&self) -> String {
        let mut url = self.url.clone();
        if url.password().is_some() {
            let _ = url.set_password(Some("***"));
        }
        url.to_string()
    }
}

/// Validated configuration with every selector and regex compiled.
#[derive(Debug)]
pub struct Settings {
    pub config: Config,
    pub extract: Option<ExtractRules>,
    pub link_selector: Selector,
    pub pagination_selector: Option<Selector>,
    pub include: Vec<Regex>,
    pub exclude: Vec<Regex>,
    pub skip_extensions: HashSet<String>,
    pub allowed_domains: Vec<String>,
    pub net_policy: Arc<NetPolicy>,
    /// Effective minimum spacing between requests to one origin.
    pub request_interval: Duration,
    pub robots_token: String,
    pub proxies: Vec<ProxySpec>,
    pub failures_path: PathBuf,
    /// CSV header: metadata columns followed by field names.
    pub csv_columns: Vec<String>,
    /// Identifies the output schema; a checkpoint only resumes with a matching one.
    pub fingerprint: String,
    /// Extra headers sent with every request (from `http.headers` / `--header`).
    pub request_headers: reqwest::header::HeaderMap,
}

impl Settings {
    /// Validates `config` and compiles everything the crawl needs.
    pub fn from_config(config: Config) -> Result<Self> {
        validate_http(&config.http)?;
        validate_crawl(&config.crawl)?;

        let request_interval = {
            let delay = Duration::from_millis(config.crawl.delay_ms);
            let rate = config
                .crawl
                .requests_per_sec
                .map(|rps| Duration::from_secs_f64(1.0 / rps))
                .unwrap_or_default();
            delay.max(rate)
        };

        let extract = compile_extract(&config.extract)?;
        let link_selector = compile_selector(&config.links.selector, "links.selector")?;
        let pagination_selector = config
            .pagination
            .selector
            .as_deref()
            .map(|css| compile_selector(css, "pagination.selector"))
            .transpose()?;
        let include = compile_regexes(&config.links.include, "links.include")?;
        let exclude = compile_regexes(&config.links.exclude, "links.exclude")?;
        let skip_extensions = config
            .links
            .skip_extensions
            .iter()
            .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|ext| !ext.is_empty())
            .collect();
        let allowed_domains = config
            .crawl
            .allowed_domains
            .iter()
            .map(|domain| normalize_domain(domain))
            .collect::<Result<Vec<_>>>()?;

        let allowed_nets = config
            .security
            .allowed_ips
            .iter()
            .map(|entry| parse_net(entry))
            .collect::<Result<Vec<_>>>()?;
        let net_policy = Arc::new(NetPolicy::new(
            config.security.allow_private_networks,
            allowed_nets,
        ));

        let robots_token = match &config.http.robots_token {
            Some(token) => token.trim().to_owned(),
            None => product_token(&config.http.user_agent),
        };
        ensure!(
            !robots_token.is_empty()
                && robots_token
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
            "robots token `{robots_token}` must be non-empty and contain only letters, digits, '-' and '_' \
             (set http.robots_token)"
        );

        let request_headers = compile_headers(&config.http)?;
        let proxies = resolve_proxies(&config.http)?;
        let failures_path = validate_outputs(&config.output)?;

        let mut csv_columns: Vec<String> =
            RESERVED_COLUMNS.iter().map(|c| (*c).to_owned()).collect();
        if let Some(rules) = &extract {
            csv_columns.extend(rules.fields.iter().map(|f| f.name.clone()));
        }
        let fingerprint = fingerprint(&config, &csv_columns);

        Ok(Self {
            config,
            extract,
            link_selector,
            pagination_selector,
            include,
            exclude,
            skip_extensions,
            allowed_domains,
            net_policy,
            request_interval,
            robots_token,
            proxies,
            failures_path,
            csv_columns,
            fingerprint,
            request_headers,
        })
    }

    /// Field names, in output order.
    pub fn field_names(&self) -> Vec<String> {
        self.extract
            .as_ref()
            .map(|rules| rules.fields.iter().map(|f| f.name.clone()).collect())
            .unwrap_or_default()
    }
}

fn validate_http(http: &HttpConfig) -> Result<()> {
    ensure!(
        !http.user_agent.trim().is_empty(),
        "http.user_agent must not be empty"
    );
    ensure!(
        reqwest::header::HeaderValue::from_str(&http.user_agent).is_ok(),
        "http.user_agent contains characters that are not valid in an HTTP header"
    );
    ensure!(
        (1..=3600).contains(&http.timeout_secs),
        "http.timeout_secs must be between 1 and 3600"
    );
    ensure!(
        (1..=600).contains(&http.connect_timeout_secs),
        "http.connect_timeout_secs must be between 1 and 600"
    );
    ensure!(
        (1024..=1 << 30).contains(&http.max_body_bytes),
        "http.max_body_bytes must be between 1 KiB and 1 GiB"
    );
    ensure!(
        http.max_redirects <= 20,
        "http.max_redirects must be at most 20"
    );
    ensure!(http.retries <= 10, "http.retries must be at most 10");
    ensure!(
        http.backoff_base_ms >= 1,
        "http.backoff_base_ms must be at least 1"
    );
    ensure!(
        http.backoff_max_ms >= http.backoff_base_ms,
        "http.backoff_max_ms must be >= http.backoff_base_ms"
    );
    ensure!(
        !http.accept_content_types.is_empty(),
        "http.accept_content_types must list at least one MIME type"
    );
    compile_headers(http)?;
    Ok(())
}

/// Header names the client owns; setting them would break the request.
const RESERVED_HEADERS: [&str; 4] = ["host", "content-length", "connection", "transfer-encoding"];

/// Builds the header map for the shared client, rejecting bad names and values.
pub fn compile_headers(http: &HttpConfig) -> Result<reqwest::header::HeaderMap> {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in &http.headers {
        let name = name.trim();
        let header = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| anyhow!("http.headers: `{name}` is not a valid header name"))?;
        ensure!(
            !RESERVED_HEADERS.contains(&header.as_str()),
            "http.headers: `{header}` is set by the client and cannot be overridden"
        );
        ensure!(
            header != reqwest::header::USER_AGENT,
            "http.headers: set the User-Agent with http.user_agent (--user-agent), not http.headers"
        );
        let value = reqwest::header::HeaderValue::from_str(value.trim()).map_err(|_| {
            anyhow!("http.headers: value of `{header}` is not a valid HTTP header value")
        })?;
        map.insert(header, value);
    }
    Ok(map)
}

/// Parses a `--header "NAME: VALUE"` argument.
fn parse_header_arg(spec: &str) -> Result<(String, String)> {
    let Some((name, value)) = spec.split_once(':') else {
        bail!("invalid --header `{spec}`: expected the form `NAME: VALUE`");
    };
    let (name, value) = (name.trim(), value.trim());
    ensure!(
        !name.is_empty(),
        "invalid --header `{spec}`: the name is empty"
    );
    ensure!(
        !value.is_empty(),
        "invalid --header `{spec}`: the value is empty"
    );
    Ok((name.to_owned(), value.to_owned()))
}

fn validate_crawl(crawl: &CrawlConfig) -> Result<()> {
    ensure!(
        (1..=256).contains(&crawl.concurrency),
        "crawl.concurrency must be between 1 and 256"
    );
    ensure!(
        (1..=64).contains(&crawl.per_origin_concurrency),
        "crawl.per_origin_concurrency must be between 1 and 64"
    );
    ensure!(crawl.max_pages >= 1, "crawl.max_pages must be at least 1");
    ensure!(crawl.max_depth <= 64, "crawl.max_depth must be at most 64");
    if let Some(rps) = crawl.requests_per_sec {
        ensure!(
            rps.is_finite() && rps > 0.0 && rps <= 1000.0,
            "crawl.requests_per_sec must be greater than 0 and at most 1000"
        );
    }
    ensure!(
        crawl.max_crawl_delay_secs.is_finite() && crawl.max_crawl_delay_secs >= 0.0,
        "crawl.max_crawl_delay_secs must be a non-negative number"
    );
    ensure!(
        crawl.max_frontier >= 1,
        "crawl.max_frontier must be at least 1"
    );
    ensure!(
        crawl.sitemap_max_urls >= 1,
        "crawl.sitemap_max_urls must be at least 1"
    );
    for sitemap in &crawl.sitemaps {
        let url = Url::parse(sitemap.trim())
            .map_err(|err| anyhow!("invalid sitemap URL `{sitemap}`: {err}"))?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "sitemap URL `{sitemap}` must use http or https"
        );
    }
    Ok(())
}

/// Checks output paths and returns the failures-log path.
fn validate_outputs(output: &OutputConfig) -> Result<PathBuf> {
    let stdout = Path::new("-");
    ensure!(
        output.jsonl.is_some() || output.csv.is_some(),
        "no output configured: pass --output-jsonl and/or --output-csv (or set output.jsonl / output.csv)"
    );
    ensure!(
        output.csv.as_deref() != Some(stdout),
        "CSV output cannot be written to stdout"
    );
    ensure!(
        output.stats_json.as_deref() != Some(stdout),
        "the statistics file cannot be written to stdout"
    );
    ensure!(
        output.failures.as_deref() != Some(stdout),
        "the failures log cannot be written to stdout; pass a file path"
    );
    let jsonl_to_stdout = output.jsonl.as_deref() == Some(stdout);
    ensure!(
        !(jsonl_to_stdout && output.checkpoint.is_some()),
        "--output-jsonl - (stdout) cannot be combined with --resume-state: stdout cannot be rewound on resume"
    );
    ensure!(
        output.checkpoint_interval_secs >= 1,
        "output.checkpoint_interval_secs must be at least 1"
    );
    if let Some(dir) = &output.save_html {
        ensure!(
            !dir.as_os_str().is_empty(),
            "the --save-html directory must not be empty"
        );
        ensure!(
            !dir.is_file(),
            "--save-html {} is a file, not a directory",
            dir.display()
        );
    }

    let failures = match &output.failures {
        Some(path) => path.clone(),
        None => {
            let anchor = output
                .jsonl
                .as_deref()
                .filter(|path| *path != stdout)
                .or(output.csv.as_deref());
            anchor.and_then(Path::parent).map_or_else(
                || PathBuf::from("failures.jsonl"),
                |dir| dir.join("failures.jsonl"),
            )
        }
    };

    let mut seen = HashSet::new();
    let named = [
        (
            "JSONL output",
            output.jsonl.as_deref().filter(|p| *p != stdout),
        ),
        ("CSV output", output.csv.as_deref()),
        ("failures log", Some(failures.as_path())),
        ("statistics file", output.stats_json.as_deref()),
        ("checkpoint", output.checkpoint.as_deref()),
    ];
    for (what, path) in named {
        let Some(path) = path else { continue };
        ensure!(
            !path.as_os_str().is_empty(),
            "the {what} path must not be empty"
        );
        ensure!(
            !path.is_dir(),
            "the {what} path {} is a directory",
            path.display()
        );
        ensure!(
            seen.insert(comparable_path(path)),
            "the {what} path {} is also used by another output; every output needs its own file",
            path.display()
        );
    }
    if let Some(dir) = &output.save_html {
        let dir_key = comparable_path(dir);
        for (what, path) in named {
            if let Some(path) = path
                && comparable_path(path) == dir_key
            {
                bail!(
                    "--save-html {} has the same path as the {what}; they need different paths",
                    dir.display()
                );
            }
        }
    }
    Ok(failures)
}

/// A normalized path for equality checks (absolute; case-insensitive on Windows).
pub(crate) fn comparable_path(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let text = absolute.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

fn compile_selector(css: &str, what: &str) -> Result<Selector> {
    Selector::parse(css).map_err(|err| anyhow!("invalid CSS selector for {what}: `{css}` ({err})"))
}

fn compile_regexes(patterns: &[String], what: &str) -> Result<Vec<Regex>> {
    patterns
        .iter()
        .map(|pattern| {
            RegexBuilder::new(pattern)
                .size_limit(1 << 20)
                .build()
                .with_context(|| format!("invalid regex in {what}: `{pattern}`"))
        })
        .collect()
}

fn compile_extract(config: &ExtractConfig) -> Result<Option<ExtractRules>> {
    if config.fields.is_empty() {
        ensure!(
            config.item.is_none(),
            "extract.item is set but no fields are defined (add [[extract.fields]] or --field)"
        );
        return Ok(None);
    }
    let item = config
        .item
        .as_deref()
        .map(|css| compile_selector(css, "extract.item"))
        .transpose()?;
    let mut names = HashSet::new();
    let mut fields = Vec::with_capacity(config.fields.len());
    for field in &config.fields {
        let rule = compile_field(field)?;
        ensure!(
            names.insert(rule.name.clone()),
            "duplicate field name `{}`",
            rule.name
        );
        fields.push(rule);
    }
    Ok(Some(ExtractRules {
        item,
        item_source: config.item.clone(),
        fields,
        page_filter: compile_regexes(&config.pages, "extract.pages")?,
    }))
}

fn compile_field(field: &FieldConfig) -> Result<FieldRule> {
    let name = field.name.trim();
    ensure!(!name.is_empty(), "field names must not be empty");
    ensure!(
        name.len() <= 128 && !name.chars().any(char::is_control),
        "field name `{name}` is invalid (max 128 characters, no control characters)"
    );
    ensure!(
        !RESERVED_COLUMNS.contains(&name),
        "field name `{name}` is reserved for record metadata ({})",
        RESERVED_COLUMNS.join(", ")
    );
    let selector = field
        .selector
        .as_deref()
        .filter(|css| !css.trim().is_empty())
        .map(|css| compile_selector(css, &format!("field `{name}`")))
        .transpose()?;
    let attribute = field.attr.as_deref().map(str::trim);
    let kind = match (field.kind, attribute) {
        (None, None) => FieldKind::Text,
        (None | Some(FieldKind::Attribute), Some(_)) => FieldKind::Attribute,
        (Some(FieldKind::Attribute), None) => {
            bail!("field `{name}`: kind = \"attribute\" requires `attr`")
        }
        (Some(kind), None) => kind,
        (Some(_), Some(_)) => {
            bail!("field `{name}`: `attr` can only be used with kind = \"attribute\"")
        }
    };
    if let Some(attr) = attribute {
        ensure!(
            is_attribute_name(attr),
            "field `{name}`: invalid attribute name `{attr}`"
        );
    }
    let absolute_url = match (kind, field.absolute_url) {
        (FieldKind::Attribute, Some(explicit)) => explicit,
        (FieldKind::Attribute, None) => attribute
            .is_some_and(|a| a.eq_ignore_ascii_case("href") || a.eq_ignore_ascii_case("src")),
        (_, Some(true)) => bail!("field `{name}`: absolute_url only applies to attribute fields"),
        (_, _) => false,
    };
    Ok(FieldRule {
        name: name.to_owned(),
        selector,
        kind,
        attribute: attribute.map(str::to_owned),
        required: field.required,
        multiple: field.multiple,
        absolute_url,
    })
}

fn is_attribute_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
}

/// Parses `--field NAME=SELECTOR[@ATTR]`.
pub fn parse_field_spec(spec: &str) -> Result<FieldConfig> {
    let (name, rest) = spec.split_once('=').ok_or_else(|| {
        anyhow!("invalid --field `{spec}`: expected NAME=SELECTOR or NAME=SELECTOR@ATTR")
    })?;
    let (selector, attr) = split_attr_suffix(rest.trim());
    Ok(FieldConfig {
        name: name.trim().to_owned(),
        selector: (!selector.is_empty()).then(|| selector.to_owned()),
        attr: attr.map(str::to_owned),
        ..FieldConfig::default()
    })
}

/// Splits a trailing `@attr` off a selector, unless the `@` is inside an
/// attribute selector or a quoted string.
fn split_attr_suffix(spec: &str) -> (&str, Option<&str>) {
    if let Some(at) = spec.rfind('@') {
        let (selector, attr) = (&spec[..at], &spec[at + 1..]);
        let balanced = selector.matches('[').count() == selector.matches(']').count()
            && selector.matches('"').count() % 2 == 0
            && selector.matches('\'').count() % 2 == 0;
        if balanced && is_attribute_name(attr) {
            return (selector.trim(), Some(attr));
        }
    }
    (spec, None)
}

/// Derives the robots.txt product token from a User-Agent (`Foo-Bot/1.0 (...)` -> `Foo-Bot`).
fn product_token(user_agent: &str) -> String {
    user_agent
        .trim()
        .split(|c: char| c == '/' || c.is_whitespace())
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn normalize_domain(domain: &str) -> Result<String> {
    let normalized = domain
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    ensure!(
        !normalized.is_empty() && !normalized.contains(['/', ':', '@', ' ']),
        "crawl.allowed_domains entry `{domain}` must be a bare domain such as `example.com`"
    );
    Ok(normalized)
}

fn parse_net(entry: &str) -> Result<IpNet> {
    let entry = entry.trim();
    entry
        .parse::<IpNet>()
        .or_else(|_| entry.parse::<std::net::IpAddr>().map(IpNet::from))
        .map_err(|_| anyhow!("invalid IP or CIDR `{entry}` in security.allowed_ips / --allow-ip"))
}

fn parse_proxy(value: &str, scope: ProxyScope, source: &str) -> Result<ProxySpec> {
    let value = value.trim();
    // Environment variables frequently omit the scheme ("proxy.local:3128").
    let with_scheme = if value.contains("://") {
        value.to_owned()
    } else {
        format!("http://{value}")
    };
    let url = Url::parse(&with_scheme)
        .map_err(|err| anyhow!("invalid proxy URL from {source}: {err}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h"),
        "unsupported proxy scheme `{}` from {source} (use http, https, socks5 or socks5h)",
        url.scheme()
    );
    ensure!(
        url.host_str().is_some(),
        "proxy URL from {source} has no host"
    );
    Ok(ProxySpec {
        url,
        scope,
        source: source.to_owned(),
    })
}

fn resolve_proxies(http: &HttpConfig) -> Result<Vec<ProxySpec>> {
    if let Some(proxy) = &http.proxy {
        return Ok(vec![parse_proxy(
            proxy,
            ProxyScope::All,
            "--proxy / http.proxy",
        )?]);
    }
    if !http.use_env_proxy {
        return Ok(Vec::new());
    }
    let lookup = |names: [&'static str; 2]| {
        names.into_iter().find_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(|value| (name, value))
        })
    };
    let mut proxies = Vec::new();
    if let Some((name, value)) = lookup(["HTTPS_PROXY", "https_proxy"]) {
        proxies.push(parse_proxy(&value, ProxyScope::Https, name)?);
    }
    // Ignore HTTP_PROXY in CGI contexts, where clients can set it via a header ("httpoxy").
    if std::env::var_os("REQUEST_METHOD").is_none()
        && let Some((name, value)) = lookup(["HTTP_PROXY", "http_proxy"])
    {
        proxies.push(parse_proxy(&value, ProxyScope::Http, name)?);
    }
    if let Some((name, value)) = lookup(["ALL_PROXY", "all_proxy"]) {
        proxies.push(parse_proxy(&value, ProxyScope::All, name)?);
    }
    Ok(proxies)
}

/// Stable fingerprint of everything that shapes output records.
fn fingerprint(config: &Config, csv_columns: &[String]) -> String {
    let canonical = serde_json::json!({
        "extract": &config.extract,
        "csv_columns": csv_columns,
        "csv_list_separator": &config.output.csv_list_separator,
        "csv_escape_formulas": config.output.csv_escape_formulas,
    })
    .to_string();
    // FNV-1a (64-bit): stable across Rust versions, unlike `DefaultHasher`.
    let hash = canonical
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal() -> Config {
        let mut config = Config {
            seeds: vec!["https://example.com/".into()],
            ..Config::default()
        };
        config.output.jsonl = Some(PathBuf::from("out/items.jsonl"));
        config.http.use_env_proxy = false;
        config
    }

    fn error_of(config: Config) -> String {
        format!("{:#}", Settings::from_config(config).unwrap_err())
    }

    #[test]
    fn defaults_are_valid_and_polite() {
        let settings = Settings::from_config(minimal()).unwrap();
        assert_eq!(settings.config.crawl.concurrency, 8);
        assert_eq!(settings.config.http.retries, 3);
        assert_eq!(settings.request_interval, Duration::from_millis(500));
        assert_eq!(settings.robots_token, "rust-scraper");
        assert!(settings.config.crawl.respect_robots);
        assert!(settings.config.crawl.same_domain);
        assert_eq!(
            settings.failures_path,
            PathBuf::from("out").join("failures.jsonl")
        );
        assert_eq!(settings.csv_columns, ["page_url", "fetched_at"]);
        assert!(settings.extract.is_none());
    }

    #[test]
    fn rate_flags_take_the_stricter_value() {
        let mut config = minimal();
        config.crawl.delay_ms = 100;
        config.crawl.requests_per_sec = Some(2.0);
        assert_eq!(
            Settings::from_config(config).unwrap().request_interval,
            Duration::from_millis(500)
        );
        let mut config = minimal();
        config.crawl.delay_ms = 2000;
        config.crawl.requests_per_sec = Some(10.0);
        assert_eq!(
            Settings::from_config(config).unwrap().request_interval,
            Duration::from_secs(2)
        );
    }

    #[test]
    fn parses_toml_schema() {
        let toml = r#"
            seeds = ["https://books.example/"]

            [http]
            user_agent = "AcmeBot/2.0 (+https://acme.example/bot)"
            retries = 5

            [crawl]
            max_pages = 50
            max_depth = 2
            allowed_domains = ["cdn.books.example"]

            [links]
            include = ['/catalogue/']

            [pagination]
            selector = "li.next > a"

            [extract]
            item = "article.product"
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
            name = "price"
            selector = ".price_color"

            [output]
            csv = "out/books.csv"

            [security]
            allowed_ips = ["10.1.2.3"]
        "#;
        let mut config: Config = toml::from_str(toml).unwrap();
        config.http.use_env_proxy = false;
        let settings = Settings::from_config(config).unwrap();
        assert_eq!(settings.robots_token, "AcmeBot");
        assert_eq!(settings.config.http.retries, 5);
        assert_eq!(
            settings.config.http.timeout_secs, 30,
            "unset keys keep defaults"
        );
        assert_eq!(
            settings.csv_columns,
            ["page_url", "fetched_at", "title", "link", "price"]
        );
        let rules = settings.extract.as_ref().unwrap();
        assert_eq!(rules.fields[0].kind, FieldKind::Attribute);
        assert!(!rules.fields[0].absolute_url);
        assert!(
            rules.fields[1].absolute_url,
            "href attributes resolve to absolute URLs"
        );
        assert_eq!(rules.fields[2].kind, FieldKind::Text);
        assert!(settings.pagination_selector.is_some());
        assert!(
            settings
                .net_policy
                .check_ip("10.1.2.3".parse().unwrap())
                .is_ok()
        );
    }

    #[test]
    fn parses_json_schema_and_rejects_unknown_keys() {
        let json = r#"{"seeds": ["https://e.com/"], "crawl": {"max_pages": 3},
                       "extract": {"fields": [{"name": "h", "selector": "h1"}]},
                       "output": {"jsonl": "o.jsonl"}}"#;
        let config: Config = serde_json::from_str(json).unwrap();
        assert_eq!(config.crawl.max_pages, 3);
        let typo = r#"{"crawl": {"max_page": 3}}"#;
        let err = serde_json::from_str::<Config>(typo)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown field `max_page`"), "{err}");
        assert!(toml::from_str::<Config>("[crawl]\nconcurency = 2\n").is_err());
    }

    #[test]
    fn rejects_invalid_settings() {
        let mut config = minimal();
        config.extract.fields = vec![FieldConfig::new("title", "h1["), FieldConfig::new("x", "p")];
        assert!(error_of(config).contains("invalid CSS selector for field `title`"));

        let mut config = minimal();
        config.extract.fields = vec![FieldConfig::new("a", "h1"), FieldConfig::new("a", "h2")];
        assert!(error_of(config).contains("duplicate field name `a`"));

        let mut config = minimal();
        config.extract.fields = vec![FieldConfig::new("page_url", "h1")];
        assert!(error_of(config).contains("reserved"));

        let mut config = minimal();
        config.extract.fields = vec![FieldConfig {
            kind: Some(FieldKind::Attribute),
            ..FieldConfig::new("a", "h1")
        }];
        assert!(error_of(config).contains("requires `attr`"));

        let mut config = minimal();
        config.links.exclude = vec!["(unclosed".into()];
        assert!(error_of(config).contains("invalid regex in links.exclude"));

        let mut config = minimal();
        config.security.allowed_ips = vec!["not-an-ip".into()];
        assert!(error_of(config).contains("invalid IP or CIDR"));

        let mut config = minimal();
        config.crawl.concurrency = 0;
        assert!(error_of(config).contains("crawl.concurrency"));

        let mut config = minimal();
        config.output.jsonl = None;
        assert!(error_of(config).contains("no output configured"));

        let mut config = minimal();
        config.output.csv = Some(PathBuf::from("out/./items.jsonl"));
        assert!(error_of(config).contains("also used by another output"));

        let mut config = minimal();
        config.output.jsonl = Some(PathBuf::from("-"));
        config.output.checkpoint = Some(PathBuf::from("state.json"));
        assert!(error_of(config).contains("stdout"));

        let mut config = minimal();
        config.output.stats_json = Some(PathBuf::from("out/./items.jsonl"));
        assert!(error_of(config).contains("statistics file"));

        let mut config = minimal();
        config.output.stats_json = Some(PathBuf::from("-"));
        assert!(error_of(config).contains("statistics file cannot be written to stdout"));

        let mut config = minimal();
        config.output.failures = Some(PathBuf::from("-"));
        assert!(error_of(config).contains("failures log cannot be written to stdout"));

        let mut config = minimal();
        config.output.save_html = Some(PathBuf::from("out/items.jsonl"));
        assert!(error_of(config).contains("--save-html"));

        let mut config = minimal();
        config.http.user_agent = "bad\nagent".into();
        assert!(error_of(config).contains("user_agent"));

        let mut config = minimal();
        config.http.proxy = Some("ftp://proxy:21".into());
        assert!(error_of(config).contains("unsupported proxy scheme"));
    }

    #[test]
    fn reads_seed_urls_from_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seeds.txt");
        std::fs::write(
            &path,
            "\u{feff}# one URL per line\n\n  https://a.example/  \r\nhttps://b.example/x\n# https://ignored.example/\n",
        )
        .unwrap();
        assert_eq!(
            read_url_list(&path).unwrap(),
            ["https://a.example/", "https://b.example/x"]
        );

        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://seed.example/",
            "--urls-file",
            path.to_str().unwrap(),
        ]);
        let mut config = Config::default();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.seeds.len(), 3);
        assert_eq!(config.seeds[0], "https://seed.example/");
        assert_eq!(config.seeds[1], "https://a.example/");

        let missing = dir.path().join("missing.txt");
        let err = read_url_list(&missing).unwrap_err().to_string();
        assert!(err.contains("cannot read URL list"), "{err}");
    }

    #[test]
    fn parses_cli_field_specs() {
        let f = parse_field_spec("title=h1.name").unwrap();
        assert_eq!(
            (f.name.as_str(), f.selector.as_deref(), f.attr.as_deref()),
            ("title", Some("h1.name"), None)
        );
        let f = parse_field_spec("link = a.more @href").unwrap();
        assert_eq!(
            (f.selector.as_deref(), f.attr.as_deref()),
            (Some("a.more"), Some("href"))
        );
        let f = parse_field_spec("id=@data-id").unwrap();
        assert_eq!((f.selector, f.attr.as_deref()), (None, Some("data-id")));
        // An @ inside an attribute selector is part of the selector.
        let f = parse_field_spec(r#"mail=a[href^="mailto:x@y"]"#).unwrap();
        assert_eq!(f.selector.as_deref(), Some(r#"a[href^="mailto:x@y"]"#));
        assert!(parse_field_spec("no-equals-sign").is_err());
    }

    #[test]
    fn cli_overrides_config_file_values() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "https://b.example/",
            "--concurrency",
            "3",
            "--same-domain=false",
            "--ignore-robots",
            "--field",
            "title=h1",
            "--allow-ip",
            "127.0.0.1/32",
            "--output-csv",
            "o.csv",
        ]);
        let mut config = Config {
            seeds: vec!["https://seed.example/".into()],
            ..Config::default()
        };
        config.crawl.concurrency = 16;
        cli.apply(&mut config).unwrap();
        assert_eq!(config.seeds.len(), 3);
        assert_eq!(config.crawl.concurrency, 3);
        assert!(!config.crawl.same_domain);
        assert!(!config.crawl.respect_robots);
        assert_eq!(config.extract.fields, vec![FieldConfig::new("title", "h1")]);
        assert_eq!(config.security.allowed_ips, ["127.0.0.1/32"]);

        let bare = Cli::parse_from([
            "rust-scraper",
            "--same-domain",
            "--urls",
            "https://a.example/",
        ]);
        assert_eq!(bare.same_domain, Some(true));
        assert_eq!(bare.urls, ["https://a.example/"]);
    }

    #[test]
    fn cli_replaces_the_accepted_content_types() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--accept-content-type",
            "application/xhtml+xml",
            "--accept-content-type",
            " text/html ",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(
            config.http.accept_content_types,
            ["application/xhtml+xml", "text/html"]
        );
        assert!(Settings::from_config(config).is_ok());
    }

    #[test]
    fn cli_can_disable_csv_formula_escaping() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--csv-escape-formulas=false",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert!(!config.output.csv_escape_formulas);
        let settings = Settings::from_config(config).unwrap();
        assert_ne!(
            settings.fingerprint,
            Settings::from_config(minimal()).unwrap().fingerprint
        );
    }

    #[test]
    fn cli_sets_the_csv_list_separator() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--csv-list-separator",
            "; ",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.output.csv_list_separator, "; ");
        assert!(Settings::from_config(config).is_ok());
    }

    #[test]
    fn cli_sets_the_link_selector() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--link-selector",
            "nav a[href]",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.links.selector, "nav a[href]");
        Settings::from_config(config).unwrap();

        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--link-selector",
            "a[",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert!(error_of(config).contains("links.selector"));
    }

    #[test]
    fn cli_sets_pagination_and_nofollow() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--next-selector",
            "a.next",
            "--max-pagination-hops",
            "3",
            "--respect-nofollow=false",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.pagination.selector.as_deref(), Some("a.next"));
        assert_eq!(config.pagination.max_hops, 3);
        assert!(!config.links.respect_nofollow);
    }

    #[test]
    fn cli_sets_retry_timing() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--retries",
            "5",
            "--backoff-base-ms",
            "100",
            "--backoff-max-ms",
            "2000",
            "--max-retry-after-secs",
            "30",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.http.retries, 5);
        assert_eq!(config.http.backoff_base_ms, 100);
        assert_eq!(config.http.backoff_max_ms, 2000);
        assert_eq!(config.http.max_retry_after_secs, 30);

        let mut config = minimal();
        config.http.backoff_base_ms = 1000;
        config.http.backoff_max_ms = 500;
        assert!(error_of(config).contains("backoff_max_ms"));
    }

    #[test]
    fn cli_sets_the_robots_crawl_delay_limit() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--max-crawl-delay-secs",
            "2.5",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.crawl.max_crawl_delay_secs, 2.5);

        let mut config = minimal();
        config.crawl.max_crawl_delay_secs = -1.0;
        assert!(error_of(config).contains("crawl.max_crawl_delay_secs"));
    }

    #[test]
    fn cli_sets_the_checkpoint_interval() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--resume-state",
            "state.json",
            "--checkpoint-interval-secs",
            "30",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.output.checkpoint_interval_secs, 30);

        let mut config = minimal();
        config.output.checkpoint_interval_secs = 0;
        assert!(error_of(config).contains("checkpoint_interval_secs"));
    }

    #[test]
    fn cli_adds_allowed_domains() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--allowed-domain",
            ".CDN.A.example.",
            "--allowed-domain",
            "b.example",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        let settings = Settings::from_config(config).unwrap();
        assert_eq!(settings.allowed_domains, ["cdn.a.example", "b.example"]);

        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--allowed-domain",
            "https://bad.example/path",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert!(error_of(config).contains("crawl.allowed_domains"));
    }

    #[test]
    fn cli_sets_http_timeouts() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--timeout-secs",
            "90",
            "--connect-timeout-secs",
            "3",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.http.timeout_secs, 90);
        assert_eq!(config.http.connect_timeout_secs, 3);
        let settings = Settings::from_config(config).unwrap();
        assert_eq!(settings.config.http.connect_timeout_secs, 3);

        let mut config = minimal();
        config.http.connect_timeout_secs = 0;
        assert!(error_of(config).contains("http.connect_timeout_secs"));
    }

    #[test]
    fn cli_can_set_the_robots_token() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--user-agent",
            "Generic/1.0",
            "--robots-token",
            "AcmeBot",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(
            Settings::from_config(config).unwrap().robots_token,
            "AcmeBot"
        );

        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--robots-token",
            "not a token",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert!(error_of(config).contains("robots token"));
    }

    #[test]
    fn cli_sets_crawl_limits() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--max-frontier",
            "500",
        ]);
        let mut config = Config::default();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.crawl.max_frontier, 500);

        let mut config = Config::default();
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--max-frontier",
            "0",
        ]);
        cli.apply(&mut config).unwrap();
        assert!(error_of(config).contains("crawl.max_frontier"));
    }

    #[test]
    fn cli_can_disable_the_cookie_store() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--no-cookies",
        ]);
        let mut config = Config::default();
        assert!(config.http.cookies);
        cli.apply(&mut config).unwrap();
        assert!(!config.http.cookies);
    }

    #[test]
    fn cli_replaces_skipped_extensions() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--skip-extension",
            "PDF",
            "--skip-extension",
            ".zip",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.links.skip_extensions, ["pdf", "zip"]);
        let settings = Settings::from_config(config).unwrap();
        assert!(settings.skip_extensions.contains("pdf"));
        assert!(
            !settings.skip_extensions.contains("png"),
            "the flag replaces the built-in list"
        );
    }

    #[test]
    fn cli_can_disable_environment_proxies() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--no-env-proxy",
        ]);
        let mut config = minimal();
        config.http.use_env_proxy = true;
        cli.apply(&mut config).unwrap();
        assert!(!config.http.use_env_proxy);
    }

    #[test]
    fn cli_adds_sitemaps() {
        let cli = Cli::parse_from(["rust-scraper", "--sitemap", "https://a.example/sitemap.xml"]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(
            config.crawl.sitemaps,
            ["https://a.example/sitemap.xml".to_owned()]
        );
        Settings::from_config(config).unwrap();

        let mut config = minimal();
        config.crawl.sitemaps = vec!["not a url".into()];
        assert!(error_of(config).contains("invalid sitemap URL"));

        let mut config = minimal();
        config.crawl.sitemaps = vec!["ftp://a.example/sitemap.xml".into()];
        assert!(error_of(config).contains("must use http or https"));
    }

    #[test]
    fn cli_caps_sitemap_urls() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--sitemap-max-urls",
            "50",
        ]);
        let mut config = minimal();
        assert_eq!(config.crawl.sitemap_max_urls, 10_000);
        cli.apply(&mut config).unwrap();
        assert_eq!(config.crawl.sitemap_max_urls, 50);
        Settings::from_config(config).unwrap();

        let mut config = minimal();
        config.crawl.sitemap_max_urls = 0;
        assert!(error_of(config).contains("sitemap_max_urls must be at least 1"));
    }

    #[test]
    fn cli_parses_extra_headers() {
        let cli = Cli::parse_from([
            "rust-scraper",
            "--urls",
            "https://a.example/",
            "--header",
            "Accept-Language: en-GB",
            "--header",
            "X-Trace:abc",
        ]);
        let mut config = minimal();
        cli.apply(&mut config).unwrap();
        assert_eq!(config.http.headers["Accept-Language"], "en-GB");
        assert_eq!(config.http.headers["X-Trace"], "abc");
        let settings = Settings::from_config(config).unwrap();
        assert_eq!(settings.request_headers["accept-language"], "en-GB");
    }

    #[test]
    fn rejects_bad_headers() {
        for spec in ["no-colon", ": value", "Name:"] {
            let cli = Cli::parse_from([
                "rust-scraper",
                "--urls",
                "https://a.example/",
                "--header",
                spec,
            ]);
            let mut config = minimal();
            assert!(cli.apply(&mut config).is_err(), "`{spec}` must be rejected");
        }

        let mut config = minimal();
        config
            .http
            .headers
            .insert("host".into(), "other.example".into());
        assert!(error_of(config).contains("cannot be overridden"));

        let mut config = minimal();
        config
            .http
            .headers
            .insert("User-Agent".into(), "Other/1.0".into());
        assert!(error_of(config).contains("--user-agent"));

        let mut config = minimal();
        config.http.headers.insert("X-Bad Name".into(), "v".into());
        assert!(error_of(config).contains("not a valid header name"));
    }

    #[test]
    fn fingerprint_tracks_output_shape_only() {
        let base = Settings::from_config(minimal()).unwrap().fingerprint;
        let mut more_pages = minimal();
        more_pages.crawl.max_pages = 5000;
        assert_eq!(Settings::from_config(more_pages).unwrap().fingerprint, base);
        let mut new_field = minimal();
        new_field.extract.fields = vec![FieldConfig::new("t", "title")];
        assert_ne!(Settings::from_config(new_field).unwrap().fingerprint, base);
    }

    #[test]
    fn redacts_proxy_credentials() {
        let proxy = parse_proxy(
            "http://user:secret@proxy.example:3128",
            ProxyScope::All,
            "test",
        )
        .unwrap();
        assert_eq!(proxy.redacted(), "http://user:***@proxy.example:3128/");
        let bare = parse_proxy("proxy.example:3128", ProxyScope::Https, "HTTPS_PROXY").unwrap();
        assert_eq!(bare.url.as_str(), "http://proxy.example:3128/");
    }

    #[test]
    fn normalizes_allowed_domains_and_rejects_urls() {
        let mut config = minimal();
        config.crawl.allowed_domains =
            vec!["  .CDN.Example.COM. ".into(), "cdn.example.net".into()];
        let settings = Settings::from_config(config).unwrap();
        assert_eq!(
            settings.allowed_domains,
            ["cdn.example.com", "cdn.example.net"]
        );

        for bad in [
            "https://cdn.example.com",
            "cdn.example.com/path",
            "cdn.example.com:443",
            "user@cdn.example.com",
            " ",
        ] {
            let mut config = minimal();
            config.crawl.allowed_domains = vec![bad.into()];
            assert!(
                error_of(config).contains("allowed_domains"),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn every_example_config_is_valid() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if !matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("toml" | "json")
            ) {
                continue;
            }
            let mut config = Config::from_path(&path).unwrap();
            config.http.use_env_proxy = false;
            Settings::from_config(config)
                .unwrap_or_else(|err| panic!("{}: {err:#}", path.display()));
            checked += 1;
        }
        assert!(checked >= 3, "expected the bundled example configs");
    }

    #[test]
    fn bundled_example_config_is_valid() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/scraper.toml");
        let mut config = Config::from_path(&path).unwrap();
        config.http.use_env_proxy = false;
        let settings = Settings::from_config(config).unwrap();
        assert_eq!(settings.field_names().len(), 7);
        assert_eq!(settings.request_interval, Duration::from_secs(1));
        assert!(settings.pagination_selector.is_some());
    }
}
