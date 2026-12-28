//! Politeness and resource limits: per-origin rate limiting, retries with
//! Retry-After, response size and type limits, error classification.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use rust_scraper::CrawlStatus;
use rust_scraper::Settings;
use rust_scraper::fetcher::{FetchOptions, Fetcher};
use rust_scraper::rate_limit::HostLimiter;
use tokio_util::sync::CancellationToken;
use url::Url;

fn assert_min_gap(times: &[Instant], min: Duration) {
    for gap in gaps(times) {
        assert!(
            gap >= min,
            "requests only {gap:?} apart (expected >= {min:?}): {times:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spaces_requests_to_one_origin() {
    let site = MockSite::start().await;
    let hrefs: Vec<String> = (0..4).map(|n| format!("/page/{n}")).collect();
    site.html("/", page("Home", &links(&hrefs)));
    for href in &hrefs {
        site.html(href, page(href, ""));
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;
    config.crawl.delay_ms = 250;
    config.crawl.concurrency = 8;
    config.crawl.per_origin_concurrency = 8;

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 5);
    // robots.txt counts too: every request to the origin is spaced.
    let times = site.times_for("/");
    assert_eq!(times.len(), 6);
    assert_min_gap(&times, Duration::from_millis(220));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_per_second_limit_and_parallel_origins() {
    let a = MockSite::start().await;
    let b = MockSite::start().await;
    let mut seeds = Vec::new();
    for site in [&a, &b] {
        for n in 0..4 {
            let path = format!("/p/{n}");
            site.html(&path, page(&path, ""));
            seeds.push(site.url(&path));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), seeds);
    config.crawl.requests_per_sec = Some(4.0); // 250ms between requests per origin
    config.crawl.concurrency = 8;
    // Two ports on 127.0.0.1 are distinct origins; scope them both.
    config.crawl.same_domain = false;

    let started = Instant::now();
    let report = crawl(config).await;
    let elapsed = started.elapsed();

    assert_eq!(report.stats.pages_fetched, 8);
    assert_min_gap(&a.times_for("/"), Duration::from_millis(220));
    assert_min_gap(&b.times_for("/"), Duration::from_millis(220));
    // Each origin needs >= 4 x 250ms (robots.txt + 4 pages); the origins run in
    // parallel, so the whole crawl takes about as long as one origin.
    assert!(
        elapsed < Duration::from_millis(2000),
        "origins were serialized: {elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiting_request_does_not_hold_a_global_slot() {
    // A request that only sleeps through its own politeness delay must not hold
    // a global in-flight permit: that would block every other origin.
    let a = MockSite::start().await;
    let b = MockSite::start().await;
    a.html("/1", page("A1", "")).html("/2", page("A2", ""));
    b.html("/1", page("B1", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), Vec::new());
    config.crawl.same_domain = false;
    config.crawl.respect_robots = false;
    config.crawl.delay_ms = 400;
    config.crawl.concurrency = 1;
    config.crawl.per_origin_concurrency = 1;
    let settings = Settings::from_config(config).expect("valid test config");

    let limiter = Arc::new(HostLimiter::new(settings.request_interval, 1, 1));
    let fetcher = Arc::new(Fetcher::new(&settings, limiter).expect("build the client"));
    let options = FetchOptions {
        max_body_bytes: 1 << 20,
        accept_content_types: vec!["text/html".into()],
        truncate_oversized: false,
    };
    let cancel = CancellationToken::new();

    // The first request to A goes out at once and frees the only global slot.
    let first = fetcher
        .fetch(&Url::parse(&a.url("/1")).unwrap(), &options, &cancel)
        .await;
    assert!(first.result.is_ok(), "{:?}", first.result.err());

    // The second request to A now waits 400 ms for its turn.
    let sleeping = {
        let fetcher = Arc::clone(&fetcher);
        let url = Url::parse(&a.url("/2")).unwrap();
        let options = options.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { fetcher.fetch(&url, &options, &cancel).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !sleeping.is_finished(),
        "A's second request should still wait"
    );

    // B must be served now, not when A's delay is over.
    let started = Instant::now();
    let second = fetcher
        .fetch(&Url::parse(&b.url("/1")).unwrap(), &options, &cancel)
        .await;
    let waited = started.elapsed();
    assert!(second.result.is_ok(), "{:?}", second.result.err());
    assert!(
        waited < Duration::from_millis(150),
        "another origin waited {waited:?} behind a politeness sleep"
    );
    assert!(sleeping.await.unwrap().result.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retries_429_after_the_requested_delay() {
    let site = MockSite::start().await;
    site.route(
        "/busy",
        Reply::Sequence(vec![
            Reply::Custom {
                status: 429,
                headers: vec![("retry-after".into(), "1".into())],
                body: Vec::new(),
            },
            Reply::Html(page("Finally", "")),
        ]),
    );
    let dir = tempfile::tempdir().unwrap();
    let report = crawl(test_config(dir.path(), vec![site.url("/busy")])).await;

    assert_eq!(report.stats.records_extracted, 1);
    assert_eq!(report.stats.retries, 1);
    let times = site.times_for("/busy");
    assert_eq!(times.len(), 2);
    assert_min_gap(&times, Duration::from_millis(950));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retries_server_errors_with_backoff_then_gives_up() {
    let site = MockSite::start().await;
    site.route(
        "/flaky",
        Reply::Sequence(vec![
            Reply::status(500),
            Reply::status(502),
            Reply::Html(page("Recovered", "")),
        ]),
    )
    .route("/broken", Reply::status(500))
    .route("/missing", Reply::status(404));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(
        dir.path(),
        vec![
            site.url("/flaky"),
            site.url("/broken"),
            site.url("/missing"),
        ],
    );
    config.http.retries = 2;

    let report = crawl(config).await;

    assert_eq!(report.stats.records_extracted, 1);
    assert_eq!(site.hits_for("/flaky"), 3);
    assert_eq!(site.hits_for("/broken"), 3, "1 attempt + 2 retries");
    assert_eq!(
        site.hits_for("/missing"),
        1,
        "4xx responses are not retried"
    );

    let failures = failures_of(dir.path(), "http_status");
    let broken = failures
        .iter()
        .find(|f| f["url"] == site.url("/broken"))
        .unwrap();
    assert_eq!(broken["status"], 500);
    assert_eq!(broken["attempts"], 3);
    assert_eq!(broken["reason"], "HTTP 500 Internal Server Error");
    let missing = failures
        .iter()
        .find(|f| f["url"] == site.url("/missing"))
        .unwrap();
    assert_eq!(missing["status"], 404);
    assert_eq!(report.stats.failed_by_kind.get("http_status"), Some(&2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fails_fast_when_retry_after_exceeds_the_limit() {
    let site = MockSite::start().await;
    site.route(
        "/later",
        Reply::Custom {
            status: 503,
            headers: vec![("retry-after".into(), "3600".into())],
            body: Vec::new(),
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let report = crawl(test_config(dir.path(), vec![site.url("/later")])).await;

    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(site.hits_for("/later"), 1);
    let failures = failures_of(dir.path(), "http_status");
    assert_eq!(failures[0]["status"], 503);
    assert!(
        failures[0]["reason"]
            .as_str()
            .unwrap()
            .contains("retry after 3600s")
    );
    assert_eq!(report.stats.pages_failed, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejects_oversized_responses() {
    const MIB: usize = 1024 * 1024;
    let site = MockSite::start().await;
    let big_page = format!(
        "<html><body><h1>Big</h1>{}</body></html>",
        "x".repeat(2 * MIB)
    );
    site.html("/declared", big_page)
        .route(
            "/streamed",
            Reply::Stream {
                chunk: vec![b'a'; 64 * 1024],
                chunks: 32,
                content_type: "text/html".into(),
            },
        )
        .html(
            "/fits",
            format!(
                "<html><body><h1>Fits</h1>{}</body></html>",
                "y".repeat(MIB / 2)
            ),
        );
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(
        dir.path(),
        vec![
            site.url("/declared"),
            site.url("/streamed"),
            site.url("/fits"),
        ],
    );
    config.http.max_body_bytes = MIB as u64;

    let report = crawl(config).await;

    let too_large = failures_of(dir.path(), "body_too_large");
    let mut urls: Vec<&str> = too_large
        .iter()
        .map(|f| f["url"].as_str().unwrap())
        .collect();
    urls.sort_unstable();
    let mut expected = [site.url("/declared"), site.url("/streamed")];
    expected.sort();
    assert_eq!(urls, expected);
    assert_eq!(report.stats.records_extracted, 1);
    assert!(
        report.stats.bytes_downloaded < 2 * MIB as u64,
        "{}",
        report.stats.bytes_downloaded
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skips_unsupported_content_types() {
    let site = MockSite::start().await;
    site.route(
        "/logo",
        Reply::text("image/png", vec![0x89, b'P', b'N', b'G']),
    )
    .route("/api", Reply::text("application/json", r#"{"a":1}"#))
    .route(
        "/xhtml",
        Reply::text("application/xhtml+xml", page("XHTML", "")),
    )
    .route(
        "/untyped",
        Reply::Custom {
            status: 200,
            headers: Vec::new(),
            body: page("Untyped", "").into_bytes(),
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let seeds = ["/logo", "/api", "/xhtml", "/untyped"]
        .iter()
        .map(|p| site.url(p))
        .collect();
    let report = crawl(test_config(dir.path(), seeds)).await;

    assert_eq!(report.stats.skipped_by_reason.get("content_type"), Some(&2));
    assert_eq!(
        report.stats.records_extracted, 2,
        "xhtml and sniffed html are parsed"
    );
    assert_eq!(report.stats.pages_failed, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn classifies_network_errors_and_malformed_seeds() {
    let site = MockSite::start().await;
    site.html("/ok", page("Ok", ""));
    let dead = format!("http://127.0.0.1:{}/", closed_port());
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(
        dir.path(),
        vec![
            "not a url".into(),
            "http://".into(),
            dead.clone(),
            site.url("/ok"),
        ],
    );
    config.http.retries = 1;
    // Otherwise the dead origin fails at its robots.txt (see the robots tests).
    config.crawl.respect_robots = false;

    let report = crawl(config).await;

    assert_eq!(report.status, CrawlStatus::Completed);
    assert_eq!(
        report.stats.records_extracted, 1,
        "bad seeds do not stop the crawl"
    );
    assert_eq!(failures_of(dir.path(), "invalid_url").len(), 2);
    let network = failures_of(dir.path(), "network");
    assert_eq!(network.len(), 1, "{network:?}");
    assert_eq!(network[0]["url"], dead);
    assert_eq!(network[0]["attempts"], 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocks_private_destinations_by_default() {
    let site = MockSite::start().await;
    site.html("/", page("Local", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.security.allowed_ips.clear();

    let report = crawl(config).await;

    assert!(
        site.hits().is_empty(),
        "no request may reach a loopback server"
    );
    let blocked = failures_of(dir.path(), "blocked");
    assert_eq!(blocked.len(), 1);
    assert!(blocked[0]["reason"].as_str().unwrap().contains("loopback"));
    assert_eq!(report.stats.pages_fetched, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drops_links_at_the_frontier_cap() {
    let site = MockSite::start().await;
    let hrefs: Vec<String> = (0..4).map(|n| format!("/page/{n}")).collect();
    site.html("/", page("Home", &links(&hrefs)));
    for href in &hrefs {
        site.html(href, page(href, ""));
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;
    config.crawl.max_frontier = 1;
    config.crawl.delay_ms = 0;

    let report = crawl(config).await;

    assert_eq!(report.status, CrawlStatus::Completed);
    // The seed is popped before its links are queued, so exactly one link fits.
    assert_eq!(report.stats.pages_fetched, 2);
    assert_eq!(report.stats.links_dropped, 3);
}
