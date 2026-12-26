//! robots.txt compliance against a live mock server.

mod common;

use std::time::Duration;

use common::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn never_requests_disallowed_paths() {
    let site = MockSite::start().await;
    site.route(
        "/robots.txt",
        Reply::text("text/plain", "User-agent: *\nDisallow: /private/\n"),
    )
    .html(
        "/",
        page(
            "Home",
            &links(&[
                "/public/a".into(),
                "/private/b".into(),
                "/private/c?x=1".into(),
            ]),
        ),
    )
    .html("/public/a", page("Public", ""))
    .html("/private/b", page("Private", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;

    let report = crawl(config).await;

    assert_eq!(site.hits_for("/public/a"), 1);
    assert_eq!(site.hits_for("/private/b"), 0);
    assert_eq!(site.hits_for("/private/c?x=1"), 0);
    assert_eq!(
        report.stats.skipped_by_reason.get("robots_disallowed"),
        Some(&2)
    );
    assert_eq!(
        site.hits_for("/robots.txt"),
        1,
        "robots.txt is cached per origin"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uses_the_group_for_our_product_token() {
    let site = MockSite::start().await;
    site.route(
        "/robots.txt",
        Reply::text(
            "text/plain",
            "User-agent: *\nDisallow: /\n\nUser-agent: rust-scraper\nAllow: /\n",
        ),
    )
    .html("/page", page("Welcome", ""));
    let dir = tempfile::tempdir().unwrap();
    let report = crawl(test_config(dir.path(), vec![site.url("/page")])).await;
    assert_eq!(report.stats.pages_fetched, 1);

    // Another identity falls back to the `*` group and is blocked.
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/page")]);
    config.http.user_agent = "OtherBot/1.0 (+https://other.example)".into();
    let report = crawl(config).await;
    assert_eq!(report.stats.pages_fetched, 0);
    assert_eq!(
        report.stats.skipped_by_reason.get("robots_disallowed"),
        Some(&1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn honors_crawl_delay() {
    let site = MockSite::start().await;
    let hrefs: Vec<String> = (0..3).map(|n| format!("/p/{n}")).collect();
    site.route(
        "/robots.txt",
        Reply::text("text/plain", "User-agent: *\nCrawl-delay: 0.4\n"),
    )
    .html("/p/start", page("Start", &links(&hrefs)));
    for href in &hrefs {
        site.html(href, page(href, ""));
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/p/start")]);
    config.crawl.max_depth = 1;
    config.crawl.concurrency = 4;

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 4);
    let times = site.times_for("/p/");
    assert_eq!(times.len(), 4);
    for gap in gaps(&times) {
        assert!(
            gap >= Duration::from_millis(370),
            "crawl-delay violated: {gap:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skips_origins_with_excessive_crawl_delay() {
    let site = MockSite::start().await;
    site.route(
        "/robots.txt",
        Reply::text("text/plain", "User-agent: *\nCrawl-delay: 120\n"),
    )
    .html("/page", page("Page", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/page")]);
    config.crawl.max_crawl_delay_secs = 60.0;

    let report = crawl(config).await;

    assert_eq!(site.hits_for("/page"), 0);
    assert_eq!(
        report.stats.skipped_by_reason.get("crawl_delay_too_long"),
        Some(&1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreachable_robots_disallows_but_missing_robots_allows() {
    let broken = MockSite::start().await;
    broken
        .route("/robots.txt", Reply::status(503))
        .html("/page", page("Page", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![broken.url("/page")]);
    config.http.retries = 1;
    let report = crawl(config).await;
    assert_eq!(
        broken.hits_for("/page"),
        0,
        "5xx robots.txt means complete disallow"
    );
    assert_eq!(
        broken.hits_for("/robots.txt"),
        2,
        "robots.txt fetch was retried"
    );
    assert_eq!(failures_of(dir.path(), "robots_unreachable").len(), 1);
    assert_eq!(report.stats.pages_failed, 1);

    let missing = MockSite::start().await;
    missing.html("/page", page("Page", ""));
    let dir = tempfile::tempdir().unwrap();
    let report = crawl(test_config(dir.path(), vec![missing.url("/page")])).await;
    assert_eq!(missing.hits_for("/robots.txt"), 1);
    assert_eq!(
        report.stats.pages_fetched, 1,
        "404 robots.txt means no restrictions"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ignore_robots_skips_the_robots_file_entirely() {
    let site = MockSite::start().await;
    site.route(
        "/robots.txt",
        Reply::text("text/plain", "User-agent: *\nDisallow: /\n"),
    )
    .html("/page", page("Page", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/page")]);
    config.crawl.respect_robots = false;

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 1);
    assert_eq!(site.hits_for("/robots.txt"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redirect_hops_are_checked_against_robots() {
    let site = MockSite::start().await;
    site.route(
        "/robots.txt",
        Reply::text("text/plain", "User-agent: *\nDisallow: /private/\n"),
    )
    .route("/open", Reply::Redirect(301, "/private/page".into()))
    .html("/private/page", page("Secret", ""));
    let dir = tempfile::tempdir().unwrap();
    let report = crawl(test_config(dir.path(), vec![site.url("/open")])).await;

    assert_eq!(site.hits_for("/private/page"), 0);
    assert_eq!(report.stats.redirects_followed, 1);
    assert_eq!(
        report.stats.skipped_by_reason.get("robots_disallowed"),
        Some(&1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn meta_robots_nofollow_stops_link_discovery() {
    let site = MockSite::start().await;
    site.html(
        "/",
        r#"<html><head><meta name="robots" content="nofollow"></head>
           <body><h1>Home</h1><a href="/next">next</a></body></html>"#,
    )
    .html("/next", page("Next", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;

    let report = crawl(config).await;

    assert_eq!(
        report.stats.records_extracted, 1,
        "the page itself is still extracted"
    );
    assert_eq!(site.hits_for("/next"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn x_robots_tag_nofollow_stops_link_discovery() {
    let site = MockSite::start().await;
    site.route(
        "/",
        Reply::Custom {
            status: 200,
            headers: vec![
                ("content-type".into(), "text/html".into()),
                ("x-robots-tag".into(), "noindex, nofollow".into()),
            ],
            body: page("Home", r#"<a href="/next">next</a>"#).into_bytes(),
        },
    )
    .html("/next", page("Next", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;

    let report = crawl(config).await;

    assert_eq!(
        report.stats.records_extracted, 1,
        "the page is still extracted"
    );
    assert_eq!(site.hits_for("/next"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn x_robots_tag_noindex_skips_extraction() {
    let site = MockSite::start().await;
    site.route(
        "/",
        Reply::Custom {
            status: 200,
            headers: vec![
                ("content-type".into(), "text/html".into()),
                ("x-robots-tag".into(), "noindex".into()),
            ],
            body: page("Private", "").into_bytes(),
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let config = test_config(dir.path(), vec![site.url("/")]);

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 1);
    assert_eq!(report.stats.records_extracted, 0, "the page is not indexed");
    assert_eq!(
        report.stats.parse_misses, 0,
        "noindex is not a selector problem"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn x_robots_tag_rules_for_other_agents_are_ignored() {
    let site = MockSite::start().await;
    site.route(
        "/",
        Reply::Custom {
            status: 200,
            headers: vec![
                ("content-type".into(), "text/html".into()),
                ("x-robots-tag".into(), "googlebot: nofollow".into()),
            ],
            body: page("Home", r#"<a href="/next">next</a>"#).into_bytes(),
        },
    )
    .html("/next", page("Next", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;

    crawl(config).await;

    assert_eq!(site.hits_for("/next"), 1, "the rule is for another bot");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn respect_nofollow_false_follows_meta_nofollow_pages() {
    let site = MockSite::start().await;
    site.html(
        "/",
        r#"<html><head><meta name="robots" content="nofollow"></head>
           <body><h1>Home</h1><a href="/next">next</a></body></html>"#,
    )
    .html("/next", page("Next", ""));
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;
    config.links.respect_nofollow = false;

    crawl(config).await;

    assert_eq!(site.hits_for("/next"), 1);
}
