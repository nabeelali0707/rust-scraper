//! The crawl pipeline: a bounded worker pool driven by a single coordinator.
//!
//! ```text
//!              ┌──────────────── coordinator (one task) ────────────────┐
//!   seeds ───▶ │ frontier: redirects first, then discovery order (BFS)  │
//!              │ seen set · page budget · outputs · checkpoints         │
//!              └───────┬──────────────────────────────────▲─────────────┘
//!                      │ spawn (≤ concurrency)             │ PageOutcome
//!              ┌───────▼──────────────────────────────────┴─────────────┐
//!              │ worker: robots.txt → per-origin limiter → fetch → parse │
//!              └─────────────────────────────────────────────────────────┘
//! ```
//!
//! The coordinator is the only owner of crawl state, so no locks guard the
//! frontier or the outputs, and commit order is well defined: a page's records
//! and failures are written and flushed before its links are queued, and the
//! checkpoint (when enabled) is taken only between commits.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::task::{self, JoinError, JoinSet};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::checkpoint::{CHECKPOINT_VERSION, Checkpoint};
use crate::config::Settings;
use crate::fetcher::{FetchError, FetchOptions, FetchOutcome, FetchedBody, Fetcher};
use crate::output::{
    CrawlReport, CrawlStatus, FailureEntry, FailureKind, OutputSink, Record, RunStats, now_rfc3339,
};
use crate::parser::{self, ParseRequest, ParsedPage, normalize_url, origin_key};
use crate::rate_limit::HostLimiter;
use crate::robots::{RobotsCache, RobotsVerdict};
use crate::ssrf::{Blocked, NetPolicy};

/// How a URL entered the frontier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueKind {
    Seed,
    Link,
    Pagination,
    Redirect,
}

/// A queued URL (also the unit persisted in checkpoints).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedUrl {
    pub url: String,
    pub depth: u32,
    /// Discovery order; makes the frontier order deterministic.
    pub seq: u64,
    pub kind: QueueKind,
    #[serde(default)]
    pub pagination_hops: u32,
    #[serde(default)]
    pub redirect_hops: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

impl QueuedUrl {
    /// Redirect hops continue an already-charged page and are not budgeted.
    fn counts_toward_budget(&self) -> bool {
        self.kind != QueueKind::Redirect
    }

    fn priority(&self) -> u8 {
        u8::from(self.kind != QueueKind::Redirect)
    }
}

/// Frontier entry: `BinaryHeap` is a max-heap, so the ordering is reversed to
/// pop redirect hops first (they continue a page already in progress), then
/// URLs in discovery order. Discovery order is breadth-first for links, and it
/// interleaves pagination with the links found on each listing page instead of
/// walking every listing page before any detail page.
#[derive(Debug)]
struct Pending(QueuedUrl);

impl Pending {
    fn key(&self) -> (u8, u64) {
        (self.0.priority(), self.0.seq)
    }
}

impl Ord for Pending {
    fn cmp(&self, other: &Self) -> Ordering {
        other.key().cmp(&self.key())
    }
}

impl PartialOrd for Pending {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Pending {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for Pending {}

/// Why a discovered URL is outside the crawl scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeError {
    Blocked(Blocked),
    OffDomain,
    Extension(String),
    Excluded,
    NotIncluded,
}

impl std::fmt::Display for ScopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Blocked(blocked) => write!(f, "blocked: {blocked}"),
            Self::OffDomain => f.write_str("outside the allowed domains"),
            Self::Extension(ext) => write!(f, "skipped file extension .{ext}"),
            Self::Excluded => f.write_str("matches an exclude pattern"),
            Self::NotIncluded => f.write_str("matches no include pattern"),
        }
    }
}

/// Which URLs the crawl may visit.
#[derive(Debug)]
pub struct CrawlScope {
    /// `None` = any domain.
    domains: Option<Vec<String>>,
    include: Vec<Regex>,
    exclude: Vec<Regex>,
    skip_extensions: HashSet<String>,
    policy: Arc<NetPolicy>,
}

impl CrawlScope {
    pub fn new(settings: &Settings, seeds: &[Url]) -> Self {
        let mut domains = settings.allowed_domains.clone();
        let domains = if settings.config.crawl.same_domain {
            domains.extend(seeds.iter().filter_map(seed_domain));
            domains.sort();
            domains.dedup();
            Some(domains)
        } else if domains.is_empty() {
            None
        } else {
            Some(domains)
        };
        Self {
            domains,
            include: settings.include.clone(),
            exclude: settings.exclude.clone(),
            skip_extensions: settings.skip_extensions.clone(),
            policy: Arc::clone(&settings.net_policy),
        }
    }

    /// Full check for discovered links: policy, domain, extension and patterns.
    pub fn check_link(&self, url: &Url) -> Result<(), ScopeError> {
        self.check_navigation(url)?;
        let text = url.as_str();
        if self.exclude.iter().any(|re| re.is_match(text)) {
            return Err(ScopeError::Excluded);
        }
        if !self.include.is_empty() && !self.include.iter().any(|re| re.is_match(text)) {
            return Err(ScopeError::NotIncluded);
        }
        Ok(())
    }

    /// Check for pagination links and redirect targets (include/exclude
    /// patterns target link discovery and do not apply here).
    pub fn check_navigation(&self, url: &Url) -> Result<(), ScopeError> {
        self.policy.check_url(url).map_err(ScopeError::Blocked)?;
        if !self.domain_allowed(url) {
            return Err(ScopeError::OffDomain);
        }
        if let Some(ext) = self.skipped_extension(url) {
            return Err(ScopeError::Extension(ext));
        }
        Ok(())
    }

    fn domain_allowed(&self, url: &Url) -> bool {
        let Some(domains) = &self.domains else {
            return true;
        };
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        domains.iter().any(|domain| {
            host == *domain
                || (host.len() > domain.len()
                    && host.ends_with(domain.as_str())
                    && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
        })
    }

    fn skipped_extension(&self, url: &Url) -> Option<String> {
        let last = url.path_segments()?.next_back()?;
        let (_, ext) = last.rsplit_once('.')?;
        let ext = ext.to_ascii_lowercase();
        self.skip_extensions.contains(&ext).then_some(ext)
    }
}

/// The domain a seed contributes to `same_domain` scope: its host without a
/// leading `www.` (so `www.example.com` also admits `example.com` and its
/// subdomains). IP hosts must match exactly.
fn seed_domain(url: &Url) -> Option<String> {
    match url.host()? {
        Host::Domain(domain) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            Some(
                domain
                    .strip_prefix("www.")
                    .map(str::to_owned)
                    .unwrap_or(domain),
            )
        }
        _ => url.host_str().map(str::to_owned),
    }
}

/// Why a page was not fetched/processed (not an error).
#[derive(Debug, Clone)]
enum SkipReason {
    RobotsDisallowed,
    CrawlDelayTooLong(Duration),
    UnsupportedContentType(String),
    RedirectOutOfScope { target: String, why: String },
    DuplicateRedirect(String),
}

impl SkipReason {
    fn key(&self) -> &'static str {
        match self {
            Self::RobotsDisallowed => "robots_disallowed",
            Self::CrawlDelayTooLong(_) => "crawl_delay_too_long",
            Self::UnsupportedContentType(_) => "content_type",
            Self::RedirectOutOfScope { .. } => "redirect_out_of_scope",
            Self::DuplicateRedirect(_) => "redirect_duplicate",
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::RobotsDisallowed => "disallowed by robots.txt".to_owned(),
            Self::CrawlDelayTooLong(delay) => {
                format!(
                    "robots.txt crawl-delay of {:.1}s exceeds crawl.max_crawl_delay_secs",
                    delay.as_secs_f64()
                )
            }
            Self::UnsupportedContentType(content_type) => {
                format!("unsupported content type `{content_type}`")
            }
            Self::RedirectOutOfScope { target, why } => {
                format!("redirect to {target} is out of scope ({why})")
            }
            Self::DuplicateRedirect(target) => {
                format!("redirect target {target} is already crawled or queued")
            }
        }
    }
}

/// A page-level failure, written to the failures log.
#[derive(Debug, Clone)]
struct Failure {
    kind: FailureKind,
    status: Option<u16>,
    reason: String,
    attempts: u32,
}

impl Failure {
    fn new(
        kind: FailureKind,
        status: Option<u16>,
        reason: impl Into<String>,
        attempts: u32,
    ) -> Self {
        Self {
            kind,
            status,
            reason: reason.into(),
            attempts,
        }
    }

    fn from_fetch(err: &FetchError, attempts: u32) -> Self {
        let kind = match err {
            FetchError::Blocked(_) => FailureKind::Blocked,
            FetchError::InvalidRedirect(_) => FailureKind::InvalidUrl,
            FetchError::Network { .. } => FailureKind::Network,
            FetchError::HttpStatus { .. } | FetchError::RetryAfterTooLong { .. } => {
                FailureKind::HttpStatus
            }
            FetchError::BodyTooLarge { .. } => FailureKind::BodyTooLarge,
            FetchError::UnsupportedContentType(_) | FetchError::Cancelled => FailureKind::Internal,
        };
        let reason = match err {
            FetchError::HttpStatus { status, .. } => {
                let phrase = reqwest::StatusCode::from_u16(*status)
                    .ok()
                    .and_then(|code| code.canonical_reason())
                    .unwrap_or_default();
                format!("HTTP {status} {phrase}").trim_end().to_owned()
            }
            other => other.to_string(),
        };
        Self::new(kind, err.status(), reason, attempts)
    }
}

/// A fetched and parsed page, ready to be committed.
#[derive(Debug)]
struct FetchedPage {
    status: u16,
    attempts: u32,
    bytes: usize,
    parsed: ParsedPage,
}

/// What a worker reports back for one job.
#[derive(Debug)]
enum PageOutcome {
    Fetched(Box<FetchedPage>),
    Redirect {
        status: u16,
        location: Url,
        attempts: u32,
    },
    /// `requested`: whether an HTTP request was made for the page itself.
    Skipped {
        reason: SkipReason,
        requested: bool,
    },
    Failed(Failure),
    /// Shutdown interrupted the job; it goes back to the frontier.
    Interrupted,
}

/// Shared, read-only state for workers.
struct WorkerContext {
    settings: Arc<Settings>,
    fetcher: Fetcher,
    robots: RobotsCache,
    scope: Arc<CrawlScope>,
    page_options: FetchOptions,
}

/// Runs crawls described by [`Settings`].
#[derive(Debug, Clone)]
pub struct Crawler {
    settings: Arc<Settings>,
}

impl Crawler {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings: Arc::new(settings),
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Runs the crawl until the frontier is empty, the page budget is spent, or
    /// `cancel` fires. On cancellation in-flight work is abandoned (and
    /// re-queued), outputs are flushed and synced, and the checkpoint is saved.
    pub async fn run(&self, cancel: CancellationToken) -> Result<CrawlReport> {
        let started = Instant::now();
        let settings = Arc::clone(&self.settings);
        if let Some(dir) = &settings.config.output.save_html {
            std::fs::create_dir_all(dir).with_context(|| {
                format!("cannot create the --save-html directory {}", dir.display())
            })?;
        }
        let checkpoint_path = settings.config.output.checkpoint.clone();

        let checkpoint = match &checkpoint_path {
            Some(path) => Checkpoint::load(path)?,
            None => None,
        };
        if let (Some(checkpoint), Some(path)) = (&checkpoint, &checkpoint_path) {
            checkpoint.verify(&settings.fingerprint, path)?;
            if checkpoint.written_by_other_version() {
                tracing::warn!(
                    checkpoint = %path.display(),
                    written_by = %checkpoint.tool_version,
                    running = env!("CARGO_PKG_VERSION"),
                    "checkpoint was written by another tool version; resuming anyway"
                );
            }
            tracing::info!(
                checkpoint = %path.display(),
                pending = checkpoint.pending.len(),
                seen = checkpoint.seen.len(),
                "resuming crawl from checkpoint"
            );
        }

        let mut seeds = checkpoint
            .as_ref()
            .map(|c| c.seeds.clone())
            .unwrap_or_default();
        for seed in &settings.config.seeds {
            let seed = seed.trim();
            if !seed.is_empty() && !seeds.iter().any(|known| known == seed) {
                seeds.push(seed.to_owned());
            }
        }
        ensure!(
            !seeds.is_empty() || !settings.config.crawl.sitemaps.is_empty(),
            "no seed URLs: pass --urls, --sitemap or set `seeds` in the config file"
        );
        let parsed_seeds: Vec<(String, Result<Url, String>)> = seeds
            .iter()
            .map(|raw| {
                (
                    raw.clone(),
                    Url::parse(raw)
                        .map(normalize_url)
                        .map_err(|e| e.to_string()),
                )
            })
            .collect();
        let seed_urls: Vec<Url> = parsed_seeds
            .iter()
            .filter_map(|(_, url)| url.as_ref().ok().cloned())
            .collect();

        let outputs = OutputSink::open(&settings, checkpoint.as_ref().map(|c| &c.outputs))?;
        let concurrency = settings.config.crawl.concurrency;
        let limiter = Arc::new(HostLimiter::new(
            settings.request_interval,
            settings.config.crawl.per_origin_concurrency,
            concurrency,
        ));
        let fetcher = Fetcher::new(&settings, limiter)?;

        // sitemap.xml origins join the crawl scope, so their pages count as
        // same-domain seeds even when no --urls seed points at that site.
        let sitemap_roots: Vec<Url> = settings
            .config
            .crawl
            .sitemaps
            .iter()
            .filter_map(|raw| Url::parse(raw.trim()).ok())
            .collect();
        let mut scope_seeds = seed_urls.clone();
        scope_seeds.extend(sitemap_roots.iter().cloned());

        let scope = Arc::new(CrawlScope::new(&settings, &scope_seeds));
        let sitemap_seeds = if sitemap_roots.is_empty() {
            Vec::new()
        } else {
            let urls = crate::sitemap::collect(
                &fetcher,
                &sitemap_roots,
                &cancel,
                settings.config.crawl.sitemap_max_urls,
            )
            .await;
            let seeds: Vec<(String, Result<Url, String>)> = urls
                .into_iter()
                .filter(|raw| Url::parse(raw).is_ok_and(|url| scope.check_link(&url).is_ok()))
                .map(|raw| {
                    let parsed = Url::parse(&raw)
                        .map(normalize_url)
                        .map_err(|err| err.to_string());
                    (raw, parsed)
                })
                .collect();
            tracing::info!(seeds = seeds.len(), "added sitemap URLs as seeds");
            seeds
        };

        let context = Arc::new(WorkerContext {
            fetcher,
            robots: RobotsCache::new(settings.robots_token.clone()),
            scope: Arc::clone(&scope),
            page_options: FetchOptions {
                max_body_bytes: settings.config.http.max_body_bytes,
                accept_content_types: settings
                    .config
                    .http
                    .accept_content_types
                    .iter()
                    .map(|t| t.trim().to_ascii_lowercase())
                    .collect(),
                truncate_oversized: false,
            },
            settings: Arc::clone(&settings),
        });

        if !settings.config.crawl.respect_robots {
            tracing::warn!(
                "robots.txt is ignored (--ignore-robots): only crawl sites you are authorized to test"
            );
        }
        if settings.net_policy.allows_private_networks() {
            tracing::warn!("private-network destinations are allowed (--allow-private-networks)");
        }

        let mut coordinator =
            Coordinator::new(Arc::clone(&settings), scope, outputs, checkpoint, seeds);
        // Sitemaps are re-read on every run, so this is the count for this run,
        // not a running total across resumes.
        coordinator.stats.sitemap_urls = sitemap_seeds.len() as u64;
        for (raw, parsed) in parsed_seeds.into_iter().chain(sitemap_seeds) {
            coordinator.add_seed(&raw, parsed)?;
        }

        // `concurrency` caps requests in flight (enforced by the limiter). The
        // frontier is ordered by discovery, so a long run of one origin's links
        // would otherwise fill every task slot and leave other origins idle
        // while they wait on that origin's permit.
        let max_tasks = concurrency.saturating_mul(32).clamp(64, 1024);
        let mut tasks: JoinSet<(u64, PageOutcome)> = JoinSet::new();
        let mut stopping = false;
        loop {
            if cancel.is_cancelled() && !stopping {
                stopping = true;
                tracing::warn!("shutdown requested: stopping in-flight pages and saving state");
            }
            while !stopping && tasks.len() < max_tasks {
                let Some(job) = coordinator.next_job() else {
                    break;
                };
                let seq = job.seq;
                let worker_job = job.clone();
                let worker_context = Arc::clone(&context);
                let token = cancel.clone();
                let handle = tasks.spawn(async move {
                    let outcome = process(&worker_job, &worker_context, &token).await;
                    (seq, outcome)
                });
                coordinator.start(job, handle.id());
            }
            if tasks.is_empty() {
                break;
            }
            tokio::select! {
                joined = tasks.join_next_with_id() => match joined {
                    Some(Ok((id, (seq, outcome)))) => coordinator.finish(id, seq, outcome)?,
                    Some(Err(err)) => coordinator.task_failed(err)?,
                    None => {}
                },
                _ = cancel.cancelled(), if !stopping => {}
            }
        }

        let status = if stopping {
            CrawlStatus::Interrupted
        } else if coordinator.frontier.is_empty() {
            CrawlStatus::Completed
        } else {
            CrawlStatus::PageBudgetReached
        };
        coordinator.close()?;
        Ok(CrawlReport {
            status,
            stats: coordinator.stats.clone(),
            elapsed: started.elapsed(),
            pending: coordinator.frontier.len(),
            resumed: coordinator.resumed,
            failures_path: settings.failures_path.clone(),
            checkpoint_path,
        })
    }
}

/// Owns all mutable crawl state.
struct Coordinator {
    settings: Arc<Settings>,
    scope: Arc<CrawlScope>,
    outputs: OutputSink,
    frontier: BinaryHeap<Pending>,
    seen: HashSet<String>,
    in_flight: HashMap<u64, QueuedUrl>,
    tasks: HashMap<task::Id, u64>,
    stats: RunStats,
    pages_attempted: u64,
    budget_in_flight: u64,
    next_seq: u64,
    seeds: Vec<String>,
    resumed: bool,
    dirty: bool,
    last_checkpoint: Instant,
    last_progress: Instant,
}

impl Coordinator {
    fn new(
        settings: Arc<Settings>,
        scope: Arc<CrawlScope>,
        outputs: OutputSink,
        checkpoint: Option<Checkpoint>,
        seeds: Vec<String>,
    ) -> Self {
        let mut coordinator = Self {
            settings,
            scope,
            outputs,
            frontier: BinaryHeap::new(),
            seen: HashSet::new(),
            in_flight: HashMap::new(),
            tasks: HashMap::new(),
            stats: RunStats::default(),
            pages_attempted: 0,
            budget_in_flight: 0,
            next_seq: 0,
            seeds,
            resumed: false,
            dirty: true,
            last_checkpoint: Instant::now(),
            last_progress: Instant::now(),
        };
        if let Some(checkpoint) = checkpoint {
            coordinator.resumed = true;
            coordinator.stats = checkpoint.stats;
            coordinator.pages_attempted = checkpoint.pages_attempted;
            coordinator.next_seq = checkpoint.next_seq;
            coordinator.seen = checkpoint.seen.into_iter().collect();
            coordinator.frontier = checkpoint.pending.into_iter().map(Pending).collect();
        }
        coordinator
    }

    fn add_seed(&mut self, raw: &str, parsed: Result<Url, String>) -> Result<()> {
        let url = match parsed {
            Ok(url) => url,
            Err(reason) => {
                // Record each malformed seed once, even across resumes.
                if self.seen.insert(raw.to_owned()) {
                    let job = self.pseudo_job(raw);
                    self.fail(
                        &job,
                        Failure::new(
                            FailureKind::InvalidUrl,
                            None,
                            format!("malformed seed URL: {reason}"),
                            0,
                        ),
                    )?;
                }
                return Ok(());
            }
        };
        if self.seen.contains(url.as_str()) {
            return Ok(());
        }
        if let Err(blocked) = self.settings.net_policy.check_url(&url) {
            self.seen.insert(url.to_string());
            let job = self.pseudo_job(url.as_str());
            return self.fail(
                &job,
                Failure::new(
                    FailureKind::Blocked,
                    None,
                    format!("seed blocked: {blocked}"),
                    0,
                ),
            );
        }
        self.enqueue(url, 0, QueueKind::Seed, 0, 0, None);
        Ok(())
    }

    fn pseudo_job(&self, url: &str) -> QueuedUrl {
        QueuedUrl {
            url: url.to_owned(),
            depth: 0,
            seq: 0,
            kind: QueueKind::Seed,
            pagination_hops: 0,
            redirect_hops: 0,
            parent: None,
        }
    }

    /// Queues a URL unless it was seen before. Seeds and redirect hops bypass
    /// the frontier cap. Returns whether the URL was queued.
    fn enqueue(
        &mut self,
        url: Url,
        depth: u32,
        kind: QueueKind,
        pagination_hops: u32,
        redirect_hops: u32,
        parent: Option<&str>,
    ) -> bool {
        if self.seen.contains(url.as_str()) {
            return false;
        }
        let capped = matches!(kind, QueueKind::Link | QueueKind::Pagination);
        if capped && self.frontier.len() >= self.settings.config.crawl.max_frontier {
            self.stats.links_dropped += 1;
            return false;
        }
        let url: String = url.into();
        self.seen.insert(url.clone());
        let seq = self.next_seq;
        self.next_seq += 1;
        self.frontier.push(Pending(QueuedUrl {
            url,
            depth,
            seq,
            kind,
            pagination_hops,
            redirect_hops,
            parent: parent.map(str::to_owned),
        }));
        self.dirty = true;
        true
    }

    /// Next job to run, if the budget allows.
    fn next_job(&mut self) -> Option<QueuedUrl> {
        let top = self.frontier.peek()?;
        let budget = self.settings.config.crawl.max_pages;
        if top.0.counts_toward_budget() && self.pages_attempted + self.budget_in_flight >= budget {
            return None;
        }
        let job = self.frontier.pop()?.0;
        if job.counts_toward_budget() {
            self.budget_in_flight += 1;
        }
        Some(job)
    }

    fn start(&mut self, job: QueuedUrl, id: task::Id) {
        self.tasks.insert(id, job.seq);
        self.in_flight.insert(job.seq, job);
    }

    fn charge(&mut self, job: &QueuedUrl) {
        if job.counts_toward_budget() {
            self.pages_attempted += 1;
        }
    }

    /// Commits a worker's outcome.
    fn finish(&mut self, id: task::Id, seq: u64, outcome: PageOutcome) -> Result<()> {
        self.tasks.remove(&id);
        let Some(job) = self.in_flight.remove(&seq) else {
            return Ok(());
        };
        if job.counts_toward_budget() {
            self.budget_in_flight -= 1;
        }
        match outcome {
            PageOutcome::Interrupted => {
                // Not committed: back to the frontier (and into the checkpoint).
                self.frontier.push(Pending(job));
                return Ok(());
            }
            PageOutcome::Fetched(page) => {
                self.charge(&job);
                self.on_fetched(&job, *page)?;
            }
            PageOutcome::Redirect {
                status,
                location,
                attempts,
            } => {
                self.charge(&job);
                self.on_redirect(&job, status, location, attempts)?;
            }
            PageOutcome::Skipped { reason, requested } => {
                if requested {
                    self.charge(&job);
                }
                self.skip(&job, &reason);
            }
            PageOutcome::Failed(failure) => {
                self.charge(&job);
                self.fail(&job, failure)?;
            }
        }
        self.commit()
    }

    /// A worker task panicked: record the page as failed and keep crawling.
    fn task_failed(&mut self, err: JoinError) -> Result<()> {
        let Some(seq) = self.tasks.remove(&err.id()) else {
            return Ok(());
        };
        let Some(job) = self.in_flight.remove(&seq) else {
            return Ok(());
        };
        if job.counts_toward_budget() {
            self.budget_in_flight -= 1;
        }
        self.charge(&job);
        let reason = if err.is_panic() {
            "worker task panicked"
        } else {
            "worker task was cancelled"
        };
        tracing::error!(url = %job.url, "{reason}");
        self.fail(&job, Failure::new(FailureKind::Internal, None, reason, 0))?;
        self.commit()
    }

    fn on_fetched(&mut self, job: &QueuedUrl, page: FetchedPage) -> Result<()> {
        let FetchedPage {
            status,
            attempts,
            bytes,
            parsed,
        } = page;
        self.stats.pages_fetched += 1;
        self.stats.bytes_downloaded += bytes as u64;
        self.stats.retries += u64::from(attempts.saturating_sub(1));
        self.stats.links_invalid += parsed.invalid_links as u64;

        let mut record_count = 0;
        if let Some(extraction) = parsed.extraction {
            let fetched_at = now_rfc3339();
            let records: Vec<Record> = extraction
                .records
                .iter()
                .map(|values| Record {
                    page_url: job.url.clone(),
                    fetched_at: fetched_at.clone(),
                    values: values.clone(),
                })
                .collect();
            record_count = records.len();
            self.outputs
                .write_records(&records)
                .context("cannot write records")?;
            self.stats.records_extracted += records.len() as u64;
            self.stats.records_invalid += extraction.invalid_items as u64;
            let item_source = self
                .settings
                .extract
                .as_ref()
                .and_then(|rules| rules.item_source.as_deref());
            if records.is_empty() {
                self.stats.parse_misses += 1;
                let reason = extraction.miss_reason(item_source);
                tracing::warn!(url = %job.url, reason = %reason, "parse miss");
                self.write_failure(job, FailureKind::ParseMiss, Some(status), &reason, attempts)?;
            } else if extraction.invalid_items > 0 {
                tracing::warn!(
                    url = %job.url,
                    dropped = extraction.invalid_items,
                    reason = %extraction.miss_reason(item_source),
                    "some items failed validation"
                );
            }
        }

        // Pagination first, so a "next" link that also matches the link selector
        // keeps its pagination semantics (same depth).
        let mut queued = 0;
        for next in parsed.next_pages {
            if self.enqueue(
                next,
                job.depth,
                QueueKind::Pagination,
                job.pagination_hops + 1,
                0,
                Some(&job.url),
            ) {
                queued += 1;
            }
        }
        for link in parsed.links {
            if self.enqueue(link, job.depth + 1, QueueKind::Link, 0, 0, Some(&job.url)) {
                queued += 1;
            }
        }
        self.stats.links_enqueued += queued;
        tracing::debug!(
            url = %job.url,
            status,
            records = record_count,
            queued,
            nofollow = parsed.nofollow,
            "page committed"
        );
        Ok(())
    }

    fn on_redirect(
        &mut self,
        job: &QueuedUrl,
        status: u16,
        location: Url,
        attempts: u32,
    ) -> Result<()> {
        self.stats.retries += u64::from(attempts.saturating_sub(1));
        let location = normalize_url(location);
        let max = self.settings.config.http.max_redirects;
        let hops = job.redirect_hops + 1;
        if hops > max {
            let reason = format!("more than {max} redirects (next hop: {location})");
            return self.fail(
                job,
                Failure::new(
                    FailureKind::TooManyRedirects,
                    Some(status),
                    reason,
                    attempts,
                ),
            );
        }
        match self.scope.check_navigation(&location) {
            Ok(()) => {}
            Err(ScopeError::Blocked(blocked)) => {
                let reason = format!("redirect to {location} blocked: {blocked}");
                return self.fail(
                    job,
                    Failure::new(FailureKind::Blocked, Some(status), reason, attempts),
                );
            }
            Err(other) => {
                let reason = SkipReason::RedirectOutOfScope {
                    target: location.to_string(),
                    why: other.to_string(),
                };
                self.skip(job, &reason);
                return Ok(());
            }
        }
        let target = location.to_string();
        if self.enqueue(
            location,
            job.depth,
            QueueKind::Redirect,
            job.pagination_hops,
            hops,
            Some(&job.url),
        ) {
            self.stats.redirects_followed += 1;
            tracing::debug!(from = %job.url, to = %target, status, "following redirect");
        } else {
            self.skip(job, &SkipReason::DuplicateRedirect(target));
        }
        Ok(())
    }

    fn skip(&mut self, job: &QueuedUrl, reason: &SkipReason) {
        self.stats.pages_skipped += 1;
        *self
            .stats
            .skipped_by_reason
            .entry(reason.key().to_owned())
            .or_default() += 1;
        tracing::debug!(url = %job.url, reason = %reason.describe(), "skipped");
    }

    fn fail(&mut self, job: &QueuedUrl, failure: Failure) -> Result<()> {
        self.stats.pages_failed += 1;
        *self
            .stats
            .failed_by_kind
            .entry(failure.kind.as_str().to_owned())
            .or_default() += 1;
        tracing::warn!(
            url = %job.url,
            kind = failure.kind.as_str(),
            status = ?failure.status,
            reason = %failure.reason,
            "page failed"
        );
        self.write_failure(
            job,
            failure.kind,
            failure.status,
            &failure.reason,
            failure.attempts,
        )
    }

    fn write_failure(
        &mut self,
        job: &QueuedUrl,
        kind: FailureKind,
        status: Option<u16>,
        reason: &str,
        attempts: u32,
    ) -> Result<()> {
        let entry = FailureEntry {
            url: job.url.clone(),
            kind,
            status,
            reason: reason.to_owned(),
            attempts,
            depth: job.depth,
            parent: job.parent.clone(),
            timestamp: now_rfc3339(),
        };
        self.dirty = true;
        self.outputs
            .write_failure(&entry)
            .context("cannot write the failures log")
    }

    /// Hands committed output to the OS and checkpoints when due.
    fn commit(&mut self) -> Result<()> {
        self.dirty = true;
        self.outputs.flush().context("cannot flush outputs")?;
        let interval = Duration::from_secs(self.settings.config.output.checkpoint_interval_secs);
        if self.settings.config.output.checkpoint.is_some()
            && self.last_checkpoint.elapsed() >= interval
        {
            self.checkpoint()?;
        }
        if self.last_progress.elapsed() >= Duration::from_secs(10) {
            self.last_progress = Instant::now();
            tracing::info!(
                fetched = self.stats.pages_fetched,
                failed = self.stats.pages_failed,
                skipped = self.stats.pages_skipped,
                records = self.stats.records_extracted,
                queued = self.frontier.len(),
                in_flight = self.in_flight.len(),
                "progress"
            );
        }
        Ok(())
    }

    /// Syncs outputs, then atomically writes the checkpoint referencing them.
    fn checkpoint(&mut self) -> Result<()> {
        let Some(path) = self.settings.config.output.checkpoint.clone() else {
            return Ok(());
        };
        let outputs = self.outputs.sync().context("cannot sync outputs")?;
        // In-flight pages are not committed yet: persist them as pending.
        let mut pending: Vec<QueuedUrl> = self
            .frontier
            .iter()
            .map(|entry| entry.0.clone())
            .chain(self.in_flight.values().cloned())
            .collect();
        pending.sort_by_key(|item| item.seq);
        let mut seen: Vec<String> = self.seen.iter().cloned().collect();
        seen.sort_unstable();
        let checkpoint = Checkpoint {
            version: CHECKPOINT_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_owned(),
            fingerprint: self.settings.fingerprint.clone(),
            updated_at: now_rfc3339(),
            seeds: self.seeds.clone(),
            outputs,
            stats: self.stats.clone(),
            pages_attempted: self.pages_attempted,
            next_seq: self.next_seq,
            seen,
            pending,
        };
        checkpoint.save(&path)?;
        self.last_checkpoint = Instant::now();
        self.dirty = false;
        tracing::debug!(checkpoint = %path.display(), pending = checkpoint.pending.len(), "checkpoint saved");
        Ok(())
    }

    /// Final flush, fsync and checkpoint.
    fn close(&mut self) -> Result<()> {
        if self.settings.config.output.checkpoint.is_some() && self.dirty {
            self.checkpoint()
        } else {
            self.outputs.sync().context("cannot sync outputs")?;
            Ok(())
        }
    }
}

/// Processes one queued URL: robots.txt, fetch (rate-limited), parse.
async fn process(
    job: &QueuedUrl,
    context: &Arc<WorkerContext>,
    cancel: &CancellationToken,
) -> PageOutcome {
    let url = match Url::parse(&job.url) {
        Ok(url) => url,
        Err(err) => {
            return PageOutcome::Failed(Failure::new(
                FailureKind::InvalidUrl,
                None,
                format!("malformed URL: {err}"),
                0,
            ));
        }
    };
    let crawl = &context.settings.config.crawl;
    if crawl.respect_robots {
        let policy = match context
            .robots
            .policy_for(&url, &context.fetcher, cancel)
            .await
        {
            Ok(policy) => policy,
            Err(_) => return PageOutcome::Interrupted,
        };
        match policy.check(&url) {
            RobotsVerdict::Allowed => {}
            RobotsVerdict::Disallowed => {
                return PageOutcome::Skipped {
                    reason: SkipReason::RobotsDisallowed,
                    requested: false,
                };
            }
            RobotsVerdict::Unreachable(reason) => {
                return PageOutcome::Failed(Failure::new(
                    FailureKind::RobotsUnreachable,
                    None,
                    reason,
                    0,
                ));
            }
        }
        if let Some(delay) = policy.crawl_delay() {
            if delay.as_secs_f64() > crawl.max_crawl_delay_secs {
                return PageOutcome::Skipped {
                    reason: SkipReason::CrawlDelayTooLong(delay),
                    requested: false,
                };
            }
            let origin = origin_key(&url);
            if context.fetcher.limiter().raise_interval(&origin, delay) {
                tracing::info!(origin = %origin, crawl_delay_secs = delay.as_secs_f64(), "honoring robots.txt crawl-delay");
            }
        }
    }

    let report = context
        .fetcher
        .fetch(&url, &context.page_options, cancel)
        .await;
    let attempts = report.attempts;
    match report.result {
        Ok(FetchOutcome::Redirect { status, location }) => PageOutcome::Redirect {
            status,
            location,
            attempts,
        },
        Ok(FetchOutcome::Body(body)) => {
            let worker_context = Arc::clone(context);
            let job = job.clone();
            // HTML parsing is CPU-bound and `scraper::Html` is !Send: run it on the
            // blocking pool and hand back only owned results.
            let parsed =
                task::spawn_blocking(move || analyze(&worker_context, &job, &url, body, attempts))
                    .await;
            match parsed {
                Ok(page) => PageOutcome::Fetched(Box::new(page)),
                Err(err) => PageOutcome::Failed(Failure::new(
                    FailureKind::Internal,
                    None,
                    format!("parser task failed: {err}"),
                    attempts,
                )),
            }
        }
        Err(FetchError::Cancelled) => PageOutcome::Interrupted,
        Err(FetchError::UnsupportedContentType(content_type)) => PageOutcome::Skipped {
            reason: SkipReason::UnsupportedContentType(content_type),
            requested: true,
        },
        Err(err) => PageOutcome::Failed(Failure::from_fetch(&err, attempts)),
    }
}

/// Writes the decoded HTML of one page to `dir`. A failure is logged, not
/// fatal: the crawl keeps going and still extracts the records.
fn save_html(dir: &std::path::Path, url: &Url, html: &str) {
    let path = dir.join(html_file_name(url));
    if let Err(err) = std::fs::write(&path, html) {
        tracing::warn!(path = %path.display(), %err, "cannot save page HTML");
    }
}

/// File name for a saved page: a stable 64-bit FNV-1a hash of the URL plus a
/// readable slug from the last path segment (`index` when that is empty).
fn html_file_name(url: &Url) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in url.as_str().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    let slug: String = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(40)
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "index" } else { slug };
    format!("{hash:016x}-{slug}.html")
}

/// Decodes, parses and scope-filters one page. Runs on a blocking thread.
fn analyze(
    context: &WorkerContext,
    job: &QueuedUrl,
    url: &Url,
    body: FetchedBody,
    attempts: u32,
) -> FetchedPage {
    let settings = &context.settings;
    let html = parser::decode_html(&body.bytes, body.content_type.as_deref());
    let follow_links = job.depth < settings.config.crawl.max_depth;
    let paginate = job.pagination_hops < settings.config.pagination.max_hops;
    let request = ParseRequest {
        extract: settings
            .extract
            .as_ref()
            .filter(|rules| rules.applies_to(url)),
        links: follow_links.then_some(&settings.link_selector),
        pagination: settings.pagination_selector.as_ref().filter(|_| paginate),
        respect_nofollow: settings.config.links.respect_nofollow
            && settings.config.crawl.respect_robots,
        x_robots_tag: body.x_robots_tag.as_deref(),
        robots_token: &settings.robots_token,
    };
    if let Some(dir) = &settings.config.output.save_html {
        save_html(dir, url, &html);
    }
    let mut parsed = parser::parse_page(&html, url, &request);
    parsed
        .links
        .retain(|link| context.scope.check_link(link).is_ok());
    parsed
        .next_pages
        .retain(|next| context.scope.check_navigation(next).is_ok());
    FetchedPage {
        status: body.status,
        attempts,
        bytes: body.bytes.len(),
        parsed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn settings(configure: impl FnOnce(&mut Config)) -> Settings {
        let mut config = Config::default();
        config.http.use_env_proxy = false;
        config.output.jsonl = Some("out/items.jsonl".into());
        configure(&mut config);
        Settings::from_config(config).unwrap()
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn frontier_pops_redirects_then_discovery_order() {
        let item = |seq, depth, kind| {
            Pending(QueuedUrl {
                url: format!("https://e.com/{seq}"),
                depth,
                seq,
                kind,
                pagination_hops: 0,
                redirect_hops: 0,
                parent: None,
            })
        };
        let mut heap = BinaryHeap::from(vec![
            item(5, 2, QueueKind::Link),
            item(1, 0, QueueKind::Seed),
            item(9, 3, QueueKind::Redirect),
            item(3, 1, QueueKind::Link),
            // A later listing page (pagination keeps depth 0) waits its turn
            // behind detail pages discovered before it.
            item(4, 0, QueueKind::Pagination),
            item(2, 1, QueueKind::Link),
        ]);
        let order: Vec<u64> = std::iter::from_fn(|| heap.pop().map(|p| p.0.seq)).collect();
        assert_eq!(order, [9, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn same_domain_scope_admits_subdomains_and_bare_domain() {
        let s = settings(|_| {});
        let scope = CrawlScope::new(&s, &[url("https://www.example.com/start")]);
        assert!(scope.check_link(&url("https://example.com/a")).is_ok());
        assert!(scope.check_link(&url("https://shop.example.com/a")).is_ok());
        assert_eq!(
            scope.check_link(&url("https://example.org/a")),
            Err(ScopeError::OffDomain)
        );
        assert_eq!(
            scope.check_link(&url("https://notexample.com/a")),
            Err(ScopeError::OffDomain)
        );
        assert_eq!(
            scope.check_link(&url("https://example.com/file.PDF")),
            Err(ScopeError::Extension("pdf".into()))
        );
        assert!(matches!(
            scope.check_link(&url("http://169.254.169.254/latest")),
            Err(ScopeError::Blocked(_))
        ));
    }

    #[test]
    fn scope_patterns_and_open_domains() {
        let s = settings(|c| {
            c.crawl.same_domain = false;
            c.links.include = vec!["/catalogue/".into()];
            c.links.exclude = vec!["/catalogue/private".into()];
        });
        let scope = CrawlScope::new(&s, &[url("https://books.example/")]);
        assert!(
            scope
                .check_link(&url("https://anywhere.example/catalogue/1"))
                .is_ok()
        );
        assert_eq!(
            scope.check_link(&url("https://books.example/about")),
            Err(ScopeError::NotIncluded)
        );
        assert_eq!(
            scope.check_link(&url("https://books.example/catalogue/private/1")),
            Err(ScopeError::Excluded)
        );
        // Navigation (pagination/redirects) ignores include/exclude patterns.
        assert!(
            scope
                .check_navigation(&url("https://books.example/about"))
                .is_ok()
        );
    }

    #[test]
    fn allowed_domains_extend_scope() {
        let s = settings(|c| c.crawl.allowed_domains = vec!["cdn.example.net".into()]);
        let scope = CrawlScope::new(&s, &[url("http://127.0.0.1:8080/")]);
        assert!(scope.domain_allowed(&url("http://127.0.0.1:9090/x")));
        assert!(scope.domain_allowed(&url("https://img.cdn.example.net/x")));
        assert!(!scope.domain_allowed(&url("http://127.0.0.2/x")));
    }

    #[test]
    fn saved_html_names_use_index_for_a_root_url() {
        let root = html_file_name(&url("https://example.com/"));
        assert!(root.ends_with("-index.html"), "{root}");
        let page = html_file_name(&url("https://example.com/docs/start.html?x=1"));
        assert!(page.ends_with("-start-html.html"), "{page}");
        assert_eq!(
            root,
            html_file_name(&url("https://example.com/")),
            "the same URL always gets the same name"
        );
        assert_ne!(
            html_file_name(&url("https://example.com/a")),
            html_file_name(&url("https://example.com/b"))
        );
    }

    #[test]
    fn failure_reasons_include_status_text() {
        let failure = Failure::from_fetch(
            &FetchError::HttpStatus {
                status: 404,
                retry_after: None,
            },
            1,
        );
        assert_eq!(failure.kind, FailureKind::HttpStatus);
        assert_eq!(failure.status, Some(404));
        assert_eq!(failure.reason, "HTTP 404 Not Found");
        let failure = Failure::from_fetch(&FetchError::BodyTooLarge { limit: 10 }, 1);
        assert_eq!(failure.kind, FailureKind::BodyTooLarge);
    }
}
