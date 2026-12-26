//! A fast, polite, fault-tolerant async web scraper.
//!
//! | module | responsibility |
//! |---|---|
//! | [`config`] | CLI flags, TOML/JSON config schema, validation, selector/regex compilation |
//! | [`ssrf`] | network destination policy, guarded DNS resolver |
//! | [`robots`] | robots.txt fetching, caching and matching (RFC 9309) |
//! | [`sitemap`] | sitemap.xml parsing and sitemap indexes |
//! | [`rate_limit`] | per-origin request spacing, back-off and in-flight caps |
//! | [`fetcher`] | shared HTTP client, retries with backoff + jitter, response limits |
//! | [`parser`] | CSS extraction, text normalization, link discovery, validation |
//! | [`pipeline`] | coordinator, frontier, worker pool, crawl scope |
//! | [`checkpoint`] | crash-safe resume state |
//! | [`output`] | JSONL/CSV writers, failures log, run summary |
//!
//! Library use:
//!
//! ```no_run
//! use rust_scraper::{Config, Crawler, FieldConfig, Settings};
//! use tokio_util::sync::CancellationToken;
//!
//! # async fn example() -> anyhow::Result<()> {
//! let mut config = Config::default();
//! config.seeds = vec!["https://example.com/".into()];
//! config.extract.fields = vec![FieldConfig::new("title", "h1").required()];
//! config.output.jsonl = Some("out/items.jsonl".into());
//! let report = Crawler::new(Settings::from_config(config)?)
//!     .run(CancellationToken::new())
//!     .await?;
//! println!("{}", report.summary());
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

pub mod checkpoint;
pub mod config;
pub mod fetcher;
pub mod output;
pub mod parser;
pub mod pipeline;
pub mod rate_limit;
pub mod robots;
pub mod sitemap;
pub mod ssrf;

pub use config::{Cli, Config, FieldConfig, Settings};
pub use output::{CrawlReport, CrawlStatus, RunStats};
pub use pipeline::Crawler;

/// Locks a mutex, recovering from poisoning: every critical section in this
/// crate leaves the protected data consistent, so a panic elsewhere must not
/// cascade into the rest of the crawl.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
