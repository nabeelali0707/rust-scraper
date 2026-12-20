//! Redirect handling: every hop is validated, de-duplicated and capped.

mod common;

use common::*;
use rust_scraper::CrawlStatus;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follows_redirect_chains_and_dedupes_targets() {
    let site = MockSite::start().await;
    site.route("/start", Reply::Redirect(301, "/middle".into()))
        .route("/middle", Reply::Redirect(302, site.url("/final")))
        .route("/alias", Reply::Redirect(308, "final".into()))
        .html("/final", page("Final", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/start"), site.url("/alias")]);
    config.crawl.concurrency = 1;

    let report = crawl(config).await;

    assert_eq!(report.status, CrawlStatus::Completed);
    assert_eq!(
        record_urls(&dir.path().join("items.jsonl")),
        [site.url("/final")]
    );
    assert_eq!(report.stats.redirects_followed, 2);
    assert_eq!(
        report.stats.skipped_by_reason.get("redirect_duplicate"),
        Some(&1)
    );
    assert_eq!(
        site.hits_for("/final"),
        1,
        "the shared target is fetched once"
    );
    assert_eq!(report.stats.pages_failed, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stops_after_max_redirects() {
    let site = MockSite::start().await;
    for n in 1..=10 {
        site.route(
            &format!("/hop/{n}"),
            Reply::Redirect(302, format!("/hop/{}", n + 1)),
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/hop/1")]);
    config.http.max_redirects = 3;

    let report = crawl(config).await;

    let failures = failures_of(dir.path(), "too_many_redirects");
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["url"], site.url("/hop/4"));
    assert_eq!(failures[0]["parent"], site.url("/hop/3"));
    assert_eq!(site.hits_for("/hop/4"), 1);
    assert_eq!(
        site.hits_for("/hop/5"),
        0,
        "the 4th redirect is never followed"
    );
    assert_eq!(report.stats.redirects_followed, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detects_redirect_loops() {
    let site = MockSite::start().await;
    site.route("/a", Reply::Redirect(302, "/b".into()))
        .route("/b", Reply::Redirect(302, "/a".into()));
    let dir = tempfile::tempdir().unwrap();
    let report = crawl(test_config(dir.path(), vec![site.url("/a")])).await;

    assert_eq!(report.status, CrawlStatus::Completed);
    assert_eq!(site.hits_for("/a"), 1);
    assert_eq!(site.hits_for("/b"), 1);
    assert_eq!(
        report.stats.skipped_by_reason.get("redirect_duplicate"),
        Some(&1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocks_redirects_to_internal_destinations() {
    let site = MockSite::start().await;
    let other_loopback = format!("http://127.0.0.2:{}/admin", site.addr.port());
    site.route(
        "/metadata",
        Reply::Redirect(302, "http://169.254.169.254/latest/meta-data/".into()),
    )
    .route("/loopback", Reply::Redirect(302, other_loopback))
    .route(
        "/localhost",
        Reply::Redirect(302, format!("http://localhost:{}/", site.addr.port())),
    )
    .route("/file", Reply::Redirect(302, "file:///etc/passwd".into()))
    .route("/garbage", Reply::Redirect(302, "http://[::1".into()));
    let dir = tempfile::tempdir().unwrap();
    let seeds = ["/metadata", "/loopback", "/localhost", "/file", "/garbage"]
        .iter()
        .map(|path| site.url(path))
        .collect();

    let report = crawl(test_config(dir.path(), seeds)).await;

    let blocked = failures_of(dir.path(), "blocked");
    let reason = |path: &str| -> String {
        blocked
            .iter()
            .find(|entry| entry["url"] == site.url(path))
            .unwrap_or_else(|| panic!("no blocked entry for {path}: {blocked:?}"))["reason"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(
        reason("/metadata").contains("cloud-metadata"),
        "{}",
        reason("/metadata")
    );
    assert!(reason("/loopback").contains("loopback"));
    assert!(reason("/localhost").contains("local or internal name"));
    assert!(reason("/file").contains("scheme"));
    let invalid = failures_of(dir.path(), "invalid_url");
    assert_eq!(invalid.len(), 1, "malformed Location: {invalid:?}");
    assert_eq!(report.stats.pages_failed, 5);
    assert_eq!(report.stats.redirects_followed, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skips_redirects_that_leave_the_crawl_scope() {
    let site = MockSite::start().await;
    // 127.0.0.2 is allowed by the network policy here, but it is another host.
    site.route(
        "/out",
        Reply::Redirect(302, format!("http://127.0.0.2:{}/x", site.addr.port())),
    );
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/out")]);
    config.security.allowed_ips = vec!["127.0.0.0/8".into()];

    let report = crawl(config).await;

    assert_eq!(
        report.stats.skipped_by_reason.get("redirect_out_of_scope"),
        Some(&1)
    );
    assert_eq!(report.stats.pages_failed, 0);
}
