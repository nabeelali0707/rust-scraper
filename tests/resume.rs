//! Checkpoint recovery and graceful shutdown (the library side of Ctrl+C:
//! `main` maps the signal to the same cancellation token used here).

mod common;

use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use common::*;
use rust_scraper::checkpoint::Checkpoint;
use rust_scraper::{Config, CrawlStatus, Crawler, FieldConfig, Settings};
use tokio_util::sync::CancellationToken;

const ITEMS: usize = 20;

/// A listing page linking to `ITEMS` item pages, each served with a small delay.
async fn catalogue() -> MockSite {
    let site = MockSite::start().await;
    let hrefs: Vec<String> = (0..ITEMS).map(|n| format!("/item/{n}")).collect();
    site.html("/list", page("List", &links(&hrefs)));
    for href in &hrefs {
        site.route_delayed(
            href,
            Reply::Html(page(&format!("Item {href}"), "")),
            Duration::from_millis(30),
        );
    }
    site
}

fn resumable_config(dir: &Path, site: &MockSite) -> Config {
    let mut config = test_config(dir, vec![site.url("/list")]);
    config.crawl.max_depth = 1;
    config.crawl.concurrency = 2;
    config.crawl.per_origin_concurrency = 2;
    config.extract.pages = vec!["/item/".into()];
    config.output.csv = Some(dir.join("items.csv"));
    config.output.checkpoint = Some(dir.join("state.json"));
    config
}

fn assert_all_items_exactly_once(dir: &Path, site: &MockSite) {
    let urls = record_urls(&dir.join("items.jsonl"));
    let unique: HashSet<&String> = urls.iter().collect();
    assert_eq!(unique.len(), urls.len(), "duplicate records: {urls:?}");
    let mut expected: Vec<String> = (0..ITEMS)
        .map(|n| site.url(&format!("/item/{n}")))
        .collect();
    expected.sort();
    assert_eq!(urls, expected);

    let csv = std::fs::read_to_string(dir.join("items.csv")).unwrap();
    assert_eq!(
        csv.lines().count(),
        ITEMS + 1,
        "CSV header + one row per item"
    );
    assert_eq!(
        csv.matches("page_url,fetched_at").count(),
        1,
        "single CSV header"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumes_an_interrupted_crawl_without_duplicates_or_loss() {
    let site = catalogue().await;
    let dir = tempfile::tempdir().unwrap();

    // Run 1: interrupted after the 8th item request.
    let cancel = CancellationToken::new();
    site.cancel_after("/item/", 8, cancel.clone());
    let first = crawl_with(resumable_config(dir.path(), &site), cancel).await;
    assert_eq!(first.status, CrawlStatus::Interrupted);
    let committed = record_urls(&dir.path().join("items.jsonl"));
    assert!(
        !committed.is_empty() && committed.len() < ITEMS,
        "{} committed",
        committed.len()
    );
    assert!(first.pending > 0);

    let checkpoint = Checkpoint::load(&dir.path().join("state.json"))
        .unwrap()
        .expect("checkpoint saved");
    assert_eq!(checkpoint.pending.len(), first.pending);
    assert_eq!(checkpoint.stats.records_extracted, committed.len() as u64);

    // Run 2: resume to completion.
    site.clear_trigger();
    let second = crawl(resumable_config(dir.path(), &site)).await;
    assert_eq!(second.status, CrawlStatus::Completed);
    assert!(second.resumed);
    assert_eq!(second.pending, 0);
    assert_eq!(
        second.stats.records_extracted, ITEMS as u64,
        "stats are cumulative"
    );

    assert_all_items_exactly_once(dir.path(), &site);
    assert_eq!(
        site.hits_for("/list"),
        1,
        "committed pages are not fetched again"
    );
    for url in &committed {
        let path = url.strip_prefix(&site.url("")).unwrap();
        assert_eq!(
            site.hits_for(path),
            1,
            "{path} was committed in run 1 but fetched again"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_discards_output_written_after_the_last_checkpoint() {
    let site = catalogue().await;
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    site.cancel_after("/item/", 6, cancel.clone());
    crawl_with(resumable_config(dir.path(), &site), cancel).await;

    // Simulate a crash after the checkpoint: a torn record and a stray CSV row.
    let mut jsonl = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("items.jsonl"))
        .unwrap();
    jsonl.write_all(br#"{"page_url":"http://torn"#).unwrap();
    let mut csv = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("items.csv"))
        .unwrap();
    csv.write_all(b"http://stray,row\n").unwrap();
    drop((jsonl, csv));

    site.clear_trigger();
    let report = crawl(resumable_config(dir.path(), &site)).await;

    assert_eq!(report.status, CrawlStatus::Completed);
    assert_all_items_exactly_once(dir.path(), &site); // read_jsonl panics on torn lines
    assert!(
        !std::fs::read_to_string(dir.path().join("items.csv"))
            .unwrap()
            .contains("stray")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn graceful_shutdown_is_prompt_and_saves_in_flight_work() {
    let site = MockSite::start().await;
    let paths: Vec<String> = (0..4).map(|n| format!("/slow/{n}")).collect();
    for path in &paths {
        site.route_delayed(path, Reply::Html(page(path, "")), Duration::from_secs(10));
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), paths.iter().map(|p| site.url(p)).collect());
    config.crawl.concurrency = 2;
    config.output.checkpoint = Some(dir.path().join("state.json"));

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        trigger.cancel(); // what Ctrl+C does in the binary
    });
    let started = Instant::now();
    let report = crawl_with(config.clone(), cancel).await;

    assert!(
        started.elapsed() < Duration::from_secs(3),
        "shutdown took {:?}",
        started.elapsed()
    );
    assert_eq!(report.status, CrawlStatus::Interrupted);
    assert_eq!(
        report.pending, 4,
        "2 interrupted in-flight pages + 2 never started"
    );
    assert_eq!(
        report.stats.pages_failed, 0,
        "interruptions are not failures"
    );
    let checkpoint = Checkpoint::load(&dir.path().join("state.json"))
        .unwrap()
        .unwrap();
    let mut pending: Vec<&str> = checkpoint.pending.iter().map(|q| q.url.as_str()).collect();
    pending.sort_unstable();
    let expected: Vec<String> = paths.iter().map(|p| site.url(p)).collect();
    assert_eq!(pending, expected);
    assert_eq!(
        checkpoint.pages_attempted, 0,
        "interrupted pages do not consume the budget"
    );

    // The server recovers; resuming finishes the work.
    for path in &paths {
        site.html(path, page(path, ""));
    }
    let report = crawl(config).await;
    assert_eq!(report.status, CrawlStatus::Completed);
    assert_eq!(record_urls(&dir.path().join("items.jsonl")).len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resuming_a_finished_crawl_is_a_no_op() {
    let site = catalogue().await;
    let dir = tempfile::tempdir().unwrap();
    let first = crawl(resumable_config(dir.path(), &site)).await;
    assert_eq!(first.status, CrawlStatus::Completed);
    let hits_before = site.hits().len();
    let output_before = std::fs::read(dir.path().join("items.jsonl")).unwrap();

    let second = crawl(resumable_config(dir.path(), &site)).await;

    assert_eq!(second.status, CrawlStatus::Completed);
    assert_eq!(site.hits().len(), hits_before, "nothing is fetched again");
    assert_eq!(
        std::fs::read(dir.path().join("items.jsonl")).unwrap(),
        output_before
    );
    assert_all_items_exactly_once(dir.path(), &site);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refuses_to_resume_with_a_different_output_schema() {
    let site = catalogue().await;
    let dir = tempfile::tempdir().unwrap();
    crawl(resumable_config(dir.path(), &site)).await;

    let mut changed = resumable_config(dir.path(), &site);
    changed
        .extract
        .fields
        .push(FieldConfig::new("subtitle", "h2"));
    let err = Crawler::new(Settings::from_config(changed).unwrap())
        .run(CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("different extraction/output settings"),
        "{err:#}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn raising_the_page_budget_continues_the_same_crawl() {
    let site = catalogue().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = resumable_config(dir.path(), &site);
    config.crawl.max_pages = 5;

    let first = crawl(config.clone()).await;
    assert_eq!(first.status, CrawlStatus::PageBudgetReached);
    assert_eq!(
        record_urls(&dir.path().join("items.jsonl")).len(),
        4,
        "list page + 4 items"
    );

    config.crawl.max_pages = 1000;
    let second = crawl(config).await;
    assert_eq!(second.status, CrawlStatus::Completed);
    assert_all_items_exactly_once(dir.path(), &site);
}
