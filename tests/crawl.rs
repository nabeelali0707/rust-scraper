//! End-to-end crawl behavior: extraction, pagination, link discovery, limits
//! and concurrency.

mod common;

use std::time::{Duration, Instant};

use common::*;
use rust_scraper::config::DEFAULT_USER_AGENT;
use rust_scraper::{CrawlStatus, FieldConfig};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extracts_records_across_pagination_and_links() {
    let site = MockSite::start().await;
    let product = |n: u32| {
        page(
            &format!("Product {n}"),
            &format!(r#"<p class="price">${n}.99</p>"#),
        )
    };
    site.html(
        "/catalog?page=1",
        page(
            "Catalog 1",
            r#"<a href="/product/1">P1</a><a href="product/2">P2</a>
               <a href="https://other.example/elsewhere">off-domain</a>
               <a href="mailto:shop@example.com">mail</a>
               <a class="next" href="/catalog?page=2">next</a>"#,
        ),
    )
    .html(
        "/catalog?page=2",
        page(
            "Catalog 2",
            r#"<a href="/product/3">P3</a><a href="/product/4#reviews">P4</a>"#,
        ),
    );
    for n in 1..=4 {
        site.html(&format!("/product/{n}"), product(n));
    }

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/catalog?page=1")]);
    config.crawl.max_depth = 1;
    config.pagination.selector = Some("a.next".into());
    config.extract.pages = vec!["/product/".into()];
    config.extract.fields = vec![
        FieldConfig::new("title", "h1").required(),
        FieldConfig::new("price", ".price"),
    ];
    config.output.csv = Some(dir.path().join("items.csv"));

    let report = crawl(config).await;

    assert_eq!(report.status, CrawlStatus::Completed);
    assert_eq!(
        report.stats.pages_fetched, 6,
        "2 listing pages + 4 products"
    );
    assert_eq!(report.stats.records_extracted, 4);
    assert_eq!(
        report.stats.parse_misses, 0,
        "listing pages are excluded by extract.pages"
    );
    assert_eq!(report.stats.pages_failed, 0);

    let records = read_jsonl(&dir.path().join("items.jsonl"));
    let mut titles: Vec<&str> = records
        .iter()
        .map(|r| r["title"].as_str().unwrap())
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, ["Product 1", "Product 2", "Product 3", "Product 4"]);
    let p4 = records.iter().find(|r| r["title"] == "Product 4").unwrap();
    assert_eq!(p4["price"], "$4.99");
    assert_eq!(p4["page_url"], site.url("/product/4"), "fragment stripped");

    let csv = std::fs::read_to_string(dir.path().join("items.csv")).unwrap();
    assert_eq!(csv.lines().next(), Some("page_url,fetched_at,title,price"));
    assert_eq!(csv.lines().count(), 5);

    // Every request carried the single configured identity.
    assert!(
        site.hits()
            .iter()
            .all(|hit| hit.user_agent.as_deref() == Some(DEFAULT_USER_AGENT))
    );
    // Each page was requested exactly once.
    for path in [
        "/catalog?page=1",
        "/catalog?page=2",
        "/product/1",
        "/product/4",
    ] {
        assert_eq!(site.hits_for(path), 1, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn respects_max_depth() {
    let site = MockSite::start().await;
    for depth in 0..4 {
        let next = format!(r#"<a href="/d{}">next</a>"#, depth + 1);
        site.html(
            &format!("/d{depth}"),
            page(&format!("Depth {depth}"), &next),
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/d0")]);
    config.crawl.max_depth = 2;

    let report = crawl(config).await;

    assert_eq!(report.status, CrawlStatus::Completed);
    assert_eq!(report.stats.pages_fetched, 3);
    assert_eq!(site.hits_for("/d2"), 1);
    assert_eq!(site.hits_for("/d3"), 0, "depth 3 is beyond max_depth");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stops_at_the_page_budget() {
    let site = MockSite::start().await;
    let hrefs: Vec<String> = (0..10).map(|n| format!("/item/{n}")).collect();
    site.html("/", page("Home", &links(&hrefs)));
    for href in &hrefs {
        site.html(href, page(href, ""));
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;
    config.crawl.max_pages = 4;

    let report = crawl(config).await;

    assert_eq!(report.status, CrawlStatus::PageBudgetReached);
    assert_eq!(report.stats.pages_fetched, 4);
    assert_eq!(report.pending, 7);
    let item_hits = site
        .hits()
        .iter()
        .filter(|hit| hit.path.starts_with("/item/"))
        .count();
    assert_eq!(item_hits, 3, "never more requests than the budget allows");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crawls_concurrently_within_limits() {
    let site = MockSite::start().await;
    let hrefs: Vec<String> = (0..16).map(|n| format!("/slow/{n}")).collect();
    for href in &hrefs {
        site.route_delayed(
            href,
            Reply::Html(page(href, "")),
            Duration::from_millis(200),
        );
    }
    let seeds: Vec<String> = hrefs.iter().map(|href| site.url(href)).collect();

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), seeds.clone());
    config.crawl.concurrency = 8;
    config.crawl.per_origin_concurrency = 8;
    let started = Instant::now();
    let report = crawl(config).await;
    let elapsed = started.elapsed();

    assert_eq!(report.stats.pages_fetched, 16);
    assert!(site.max_in_flight() > 1, "requests must overlap");
    assert!(
        site.max_in_flight() <= 8,
        "never above --concurrency: {}",
        site.max_in_flight()
    );
    // Sequentially this takes 16 x 200ms = 3.2s.
    assert!(elapsed < Duration::from_millis(2500), "took {elapsed:?}");
    // Concurrent workers share a single robots.txt fetch per origin.
    assert_eq!(site.hits_for("/robots.txt"), 1);

    // The per-origin cap bounds parallelism against one server.
    let capped_site = MockSite::start().await;
    for href in hrefs.iter().take(8) {
        capped_site.route_delayed(
            href,
            Reply::Html(page(href, "")),
            Duration::from_millis(100),
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(
        dir.path(),
        hrefs.iter().take(8).map(|h| capped_site.url(h)).collect(),
    );
    config.crawl.concurrency = 8;
    config.crawl.per_origin_concurrency = 2;
    let report = crawl(config).await;
    assert_eq!(report.stats.pages_fetched, 8);
    assert!(
        capped_site.max_in_flight() <= 2,
        "per-origin cap: {}",
        capped_site.max_in_flight()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reports_parse_misses_and_invalid_items() {
    let site = MockSite::start().await;
    site.html("/empty", page("No items", "<p>nothing here</p>"))
        .html(
            "/partial",
            page(
                "Items",
                r#"<div class="item"><span class="name">A</span><span class="price">1</span></div>
                   <div class="item"><span class="name">B</span></div>"#,
            ),
        );
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/empty"), site.url("/partial")]);
    config.extract.item = Some("div.item".into());
    config.extract.fields = vec![
        FieldConfig::new("name", ".name").required(),
        FieldConfig::new("price", ".price").required(),
    ];

    let report = crawl(config).await;

    assert_eq!(report.stats.records_extracted, 1);
    assert_eq!(report.stats.records_invalid, 1);
    assert_eq!(report.stats.parse_misses, 1);
    let misses = failures_of(dir.path(), "parse_miss");
    assert_eq!(misses.len(), 1);
    assert_eq!(misses[0]["url"], site.url("/empty"));
    assert_eq!(misses[0]["status"], 200);
    assert!(misses[0]["reason"].as_str().unwrap().contains("div.item"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn allowed_domains_admit_links_that_leave_the_seed_domain() {
    let site = MockSite::start().await;
    site.html(
        "/",
        page(
            "Home",
            r#"<a href="/local">local</a><a href="https://other.example/x">foreign</a>"#,
        ),
    )
    .html("/local", page("Local", ""));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;
    config.crawl.allowed_domains = vec!["other.example".into()];

    let report = crawl(config).await;

    assert_eq!(
        report.stats.links_enqueued, 2,
        "the foreign link is admitted"
    );
    assert_eq!(
        report.stats.pages_failed, 1,
        "other.example does not resolve"
    );
    assert_eq!(
        report.stats.failed_by_kind.get("robots_unreachable"),
        Some(&1),
        "the foreign URL is queued, and its robots.txt fails to load"
    );
    let failures = failures_of(dir.path(), "robots_unreachable");
    assert_eq!(failures[0]["url"], "https://other.example/x");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_domain_drops_foreign_links_without_requests() {
    let site = MockSite::start().await;
    site.html(
        "/",
        page(
            "Home",
            r#"<a href="/local">local</a><a href="https://other.example/x">foreign</a>"#,
        ),
    )
    .html("/local", page("Local", ""));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 2);
    assert_eq!(
        report.stats.links_enqueued, 1,
        "the foreign link never enters the queue, so it is never resolved"
    );
    assert_eq!(report.stats.pages_failed, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pagination_stops_at_the_hop_limit() {
    let site = MockSite::start().await;
    for n in 1..=5 {
        site.html(
            &format!("/list?page={n}"),
            page(
                &format!("Page {n}"),
                &format!(r#"<a class="next" href="/list?page={}">next</a>"#, n + 1),
            ),
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/list?page=1")]);
    config.pagination.selector = Some("a.next".into());
    config.pagination.max_hops = 2;

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 3, "page 1 plus two hops");
    assert_eq!(site.hits_for("/list?page=3"), 1);
    assert_eq!(site.hits_for("/list?page=4"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pagination_does_not_increase_depth() {
    let site = MockSite::start().await;
    site.html(
        "/list?page=1",
        page(
            "Page 1",
            r#"<a class="next" href="/list?page=2">next</a><a href="/detail">detail</a>"#,
        ),
    )
    .html(
        "/list?page=2",
        page("Page 2", r#"<a href="/deep">deep</a>"#),
    )
    .html("/detail", page("Detail", ""))
    .html("/deep", page("Deep", ""));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/list?page=1")]);
    config.pagination.selector = Some("a.next".into());
    config.crawl.max_depth = 1;

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 4);
    assert_eq!(
        site.hits_for("/deep"),
        1,
        "page 2 is still at depth 0, so its links are at depth 1 and allowed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn link_selector_limits_discovery() {
    let site = MockSite::start().await;
    site.html(
        "/",
        page(
            "Home",
            r#"<nav><a href="/nav">nav</a></nav>
               <div class="content"><a href="/content">content</a></div>"#,
        ),
    )
    .html("/nav", page("Nav", ""))
    .html("/content", page("Content", ""));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;
    config.links.selector = "div.content a[href]".into();

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 2);
    assert_eq!(site.hits_for("/content"), 1);
    assert_eq!(site.hits_for("/nav"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keeps_cookies_between_requests_unless_disabled() {
    for (cookies, expect) in [(true, Some("session=abc")), (false, None)] {
        let site = MockSite::start().await;
        site.route(
            "/",
            Reply::Custom {
                status: 200,
                headers: vec![
                    ("content-type".into(), "text/html".into()),
                    ("set-cookie".into(), "session=abc; Path=/".into()),
                ],
                body: page("Home", r#"<a href="/next">next</a>"#).into_bytes(),
            },
        )
        .html("/next", page("Next", ""));

        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path(), vec![site.url("/")]);
        config.crawl.max_depth = 1;
        config.crawl.concurrency = 1;
        config.http.cookies = cookies;

        crawl(config).await;

        let hit = site
            .hits()
            .into_iter()
            .find(|hit| hit.path == "/next")
            .expect("/next was fetched");
        assert_eq!(hit.header("cookie"), expect, "cookies={cookies}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn csv_escapes_spreadsheet_formulas() {
    let site = MockSite::start().await;
    site.html("/", page("=1+1", ""));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.output.csv = Some(dir.path().join("items.csv"));

    crawl(config).await;
    let csv = std::fs::read_to_string(dir.path().join("items.csv")).unwrap();
    assert!(
        csv.contains("'=1+1"),
        "the value is prefixed with an apostrophe: {csv}"
    );

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.output.csv = Some(dir.path().join("items.csv"));
    config.output.csv_escape_formulas = false;

    crawl(config).await;
    let csv = std::fs::read_to_string(dir.path().join("items.csv")).unwrap();
    assert!(
        csv.contains(",=1+1") && !csv.contains("'=1+1"),
        "escaping is off: {csv}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn applies_include_and_exclude_link_filters() {
    let site = MockSite::start().await;
    site.html(
        "/",
        page(
            "Home",
            r#"<a href="/docs/guide">guide</a>
               <a href="/docs/api">api</a>
               <a href="/blog/post">post</a>"#,
        ),
    )
    .html("/docs/guide", page("Guide", ""))
    .html("/docs/api", page("API", ""))
    .html("/blog/post", page("Post", ""));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;
    config.links.include = vec!["/docs/".into()];
    config.links.exclude = vec!["/api".into()];

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 2, "home + /docs/guide");
    assert_eq!(site.hits_for("/docs/guide"), 1);
    assert_eq!(site.hits_for("/docs/api"), 0, "exclude wins");
    assert_eq!(site.hits_for("/blog/post"), 0, "not included");
    assert_eq!(report.stats.links_enqueued, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_requests_configured_link_extensions() {
    let site = MockSite::start().await;
    site.html(
        "/",
        page(
            "Home",
            r#"<a href="/report.pdf">pdf</a><a href="/notes.txt">txt</a>"#,
        ),
    )
    .route("/notes.txt", Reply::text("text/plain", "notes"));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config.crawl.max_depth = 1;
    config.links.skip_extensions = vec!["txt".into()];

    crawl(config).await;

    assert_eq!(site.hits_for("/report.pdf"), 1, "pdf is no longer skipped");
    assert_eq!(site.hits_for("/notes.txt"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeds_a_crawl_from_a_sitemap() {
    let site = MockSite::start().await;
    let xml = format!(
        r#"<?xml version="1.0"?><urlset><url><loc>{}</loc></url><url><loc>{}</loc></url></urlset>"#,
        site.url("/a"),
        site.url("/b")
    );
    site.route("/sitemap.xml", Reply::text("application/xml", xml));
    site.html("/a", page("A", ""));
    site.html("/b", page("B", ""));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), Vec::new());
    config.crawl.sitemaps = vec![site.url("/sitemap.xml")];

    let report = crawl(config).await;

    assert_eq!(report.status, CrawlStatus::Completed);
    assert_eq!(report.stats.pages_fetched, 2);
    assert_eq!(report.stats.sitemap_urls, 2);
    assert_eq!(report.stats.pages_failed, 0);
    let mut titles: Vec<String> = read_jsonl(&dir.path().join("items.jsonl"))
        .iter()
        .map(|record| record["title"].as_str().unwrap().to_owned())
        .collect();
    titles.sort();
    assert_eq!(titles, ["A", "B"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sitemap_urls_outside_the_crawl_scope_are_dropped() {
    let site = MockSite::start().await;
    let xml = format!(
        "<urlset><url><loc>{}</loc></url><url><loc>https://other.example/x</loc></url></urlset>",
        site.url("/a")
    );
    site.route("/sitemap.xml", Reply::text("application/xml", xml));
    site.html("/a", page("A", ""));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), Vec::new());
    config.crawl.sitemaps = vec![site.url("/sitemap.xml")];

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 1);
    assert_eq!(
        report.stats.sitemap_urls, 1,
        "the out-of-scope URL is not counted"
    );
    assert_eq!(site.hits_for("/a"), 1);
    assert_eq!(
        report.stats.pages_failed, 0,
        "the foreign URL is dropped by scope, not attempted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sitemap_url_cap_keeps_the_first_entries() {
    let site = MockSite::start().await;
    let xml = format!(
        "<urlset><url><loc>{}</loc></url><url><loc>{}</loc></url><url><loc>{}</loc></url></urlset>",
        site.url("/a"),
        site.url("/b"),
        site.url("/c")
    );
    site.route("/sitemap.xml", Reply::text("application/xml", xml));
    for path in ["/a", "/b", "/c"] {
        site.html(path, page("P", ""));
    }

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), Vec::new());
    config.crawl.sitemaps = vec![site.url("/sitemap.xml")];
    config.crawl.sitemap_max_urls = 2;

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 2);
    assert_eq!(report.stats.sitemap_urls, 2);
    assert_eq!(site.hits_for("/a"), 1);
    assert_eq!(site.hits_for("/b"), 1);
    assert_eq!(site.hits_for("/c"), 0, "entries past the cap are dropped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sitemap_duplicate_urls_do_not_use_the_cap() {
    let site = MockSite::start().await;
    let a = site.url("/a");
    let xml = format!(
        "<urlset><url><loc>{a}</loc></url><url><loc>{a}</loc></url><url><loc>{}</loc></url></urlset>",
        site.url("/b")
    );
    site.route("/sitemap.xml", Reply::text("application/xml", xml));
    for path in ["/a", "/b"] {
        site.html(path, page("P", ""));
    }

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), Vec::new());
    config.crawl.sitemaps = vec![site.url("/sitemap.xml")];
    config.crawl.sitemap_max_urls = 2;

    let report = crawl(config).await;

    assert_eq!(report.stats.sitemap_urls, 2, "the duplicate is not counted");
    assert_eq!(site.hits_for("/a"), 1);
    assert_eq!(
        site.hits_for("/b"),
        1,
        "the second distinct URL fits the cap"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follows_a_sitemap_index() {
    let site = MockSite::start().await;
    let index = format!(
        "<sitemapindex><sitemap><loc>{}</loc></sitemap></sitemapindex>",
        site.url("/sub.xml")
    );
    let sub = format!("<urlset><url><loc>{}</loc></url></urlset>", site.url("/c"));
    site.route("/sitemap.xml", Reply::text("application/xml", index));
    site.route("/sub.xml", Reply::text("application/xml", sub));
    site.html("/c", page("C", ""));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), Vec::new());
    config.crawl.sitemaps = vec![site.url("/sitemap.xml")];

    let report = crawl(config).await;

    assert_eq!(report.stats.pages_fetched, 1);
    assert_eq!(read_jsonl(&dir.path().join("items.jsonl"))[0]["title"], "C");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sends_configured_request_headers() {
    let site = MockSite::start().await;
    site.html("/", page("Home", ""));

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), vec![site.url("/")]);
    config
        .http
        .headers
        .insert("Accept-Language".into(), "en-GB".into());
    config
        .http
        .headers
        .insert("X-Api-Key".into(), "s3cret".into());

    crawl(config).await;

    let hit = &site.hits()[0];
    assert_eq!(hit.header("accept-language"), Some("en-GB"));
    assert_eq!(hit.header("x-api-key"), Some("s3cret"));
    assert!(
        hit.header("accept")
            .is_some_and(|accept| accept.contains("text/html")),
        "the default Accept header stays in place"
    );
}
