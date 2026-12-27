//! Tests that drive the compiled binary.

mod common;

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::*;
use rust_scraper::checkpoint::Checkpoint;

const PROXY_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// The scraper binary with a hermetic environment.
fn scraper() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rust-scraper"));
    for var in PROXY_VARS {
        command.env_remove(var);
    }
    command.env("RUST_LOG", "warn");
    command
}

async fn run(mut command: Command) -> Output {
    tokio::task::spawn_blocking(move || command.output().expect("run scraper"))
        .await
        .unwrap()
}

#[test]
fn help_documents_the_required_flags() {
    let output = scraper().arg("--help").output().unwrap();
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    for flag in [
        "--urls",
        "--config",
        "--concurrency",
        "--delay-ms",
        "--requests-per-sec",
        "--max-pages",
        "--max-depth",
        "--same-domain",
        "--retries",
        "--proxy",
        "--output-jsonl",
        "--output-csv",
        "--resume-state",
        "--ignore-robots",
        "--urls-file",
        "--stats-json",
        "--max-frontier",
        "--robots-token",
        "--no-cookies",
        "--connect-timeout-secs",
        "--allowed-domain",
        "--link-selector",
        "--max-pagination-hops",
        "--respect-nofollow",
        "--max-crawl-delay-secs",
        "--checkpoint-interval-secs",
        "--csv-list-separator",
        "--header",
    ] {
        assert!(help.contains(flag), "--help does not mention {flag}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crawls_end_to_end_from_the_command_line() {
    let site = MockSite::start().await;
    site.html(
        "/",
        page(
            "Hello CLI",
            r#"<p class="lead">Lead   text</p><a class="more" href="/about">About</a>"#,
        ),
    );
    let dir = tempfile::tempdir().unwrap();
    let jsonl = dir.path().join("out").join("items.jsonl");
    let csv = dir.path().join("out").join("items.csv");

    let mut command = scraper();
    command
        .args([
            "--urls",
            &site.url("/"),
            "--allow-ip",
            "127.0.0.1/32",
            "--delay-ms",
            "0",
        ])
        .args([
            "--field",
            "title=h1",
            "--field",
            "lead=p.lead",
            "--field",
            "more=a.more@href",
        ])
        .arg("--output-jsonl")
        .arg(&jsonl)
        .arg("--output-csv")
        .arg(&csv);
    let output = run(command).await;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(stderr.contains("crawl summary"), "{stderr}");
    let records = read_jsonl(&jsonl);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["title"], "Hello CLI");
    assert_eq!(records[0]["lead"], "Lead text");
    assert_eq!(records[0]["more"], site.url("/about"));
    let csv = std::fs::read_to_string(&csv).unwrap();
    assert!(csv.starts_with("page_url,fetched_at,title,lead,more"));
    assert!(dir.path().join("out").join("failures.jsonl").exists());

    // Existing outputs are protected unless --overwrite is given.
    let mut again = scraper();
    again
        .args([
            "--urls",
            &site.url("/"),
            "--allow-ip",
            "127.0.0.1/32",
            "--field",
            "title=h1",
        ])
        .arg("--output-jsonl")
        .arg(&jsonl);
    let output = run(again).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--overwrite"));
}

#[test]
fn reports_errors_with_distinct_exit_codes() {
    let output = scraper()
        .args([
            "--urls",
            "https://example.com/",
            "--field",
            "missing-equals",
            "--output-jsonl",
            "x.jsonl",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid --field"));

    let output = scraper()
        .args(["--urls", "https://example.com/"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no output configured"));

    let output = scraper().args(["--concurrency", "many"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "usage errors come from clap");
}

#[test]
fn prints_the_effective_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("scraper.toml");
    std::fs::write(
        &config_path,
        "seeds = [\"https://example.com/\"]\n[crawl]\nmax_pages = 3\n[[extract.fields]]\nname = \"title\"\nselector = \"h1\"\n",
    )
    .unwrap();
    let output = scraper()
        .arg("--config")
        .arg(&config_path)
        .args(["--max-depth", "2", "--print-config"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed: rust_scraper::Config =
        toml::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    assert_eq!(printed.crawl.max_pages, 3);
    assert_eq!(printed.crawl.max_depth, 2, "CLI overrides the file");
    assert_eq!(printed.extract.fields[0].name, "title");
    assert_eq!(printed.crawl.max_frontier, 100_000, "defaults are printed");
    assert_eq!(printed.output.checkpoint_interval_secs, 10);
    assert_eq!(printed.output.stats_json, None);
    assert!(printed.http.cookies);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_seed_urls_from_a_file() {
    let site = MockSite::start().await;
    site.html("/", page("One", "<h1>One</h1><a href=\"/two\">two</a>"));
    site.html("/two", page("Two", "<h1>Two</h1>"));
    let dir = tempfile::tempdir().unwrap();
    let seeds = dir.path().join("seeds.txt");
    std::fs::write(
        &seeds,
        format!(
            "# both pages, plus a comment\n{}\n\n{}\n",
            site.url("/"),
            site.url("/two")
        ),
    )
    .unwrap();
    let jsonl = dir.path().join("items.jsonl");

    let mut command = scraper();
    command
        .arg("--urls-file")
        .arg(&seeds)
        .args([
            "--allow-ip",
            "127.0.0.1/32",
            "--delay-ms",
            "0",
            "--field",
            "title=h1",
        ])
        .arg("--output-jsonl")
        .arg(&jsonl);
    let output = run(command).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let records = read_jsonl(&jsonl);
    assert_eq!(records.len(), 2);
    // Seeds are fetched concurrently, so the record order is not fixed.
    let mut titles: Vec<&str> = records
        .iter()
        .map(|record| record["title"].as_str().unwrap())
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, ["One", "Two"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_stats_json_at_the_end_of_the_crawl() {
    let site = MockSite::start().await;
    site.html("/", page("Stats", "<h1>Stats</h1><a href=\"/two\">two</a>"));
    site.html("/two", page("Two", "<h1>Two</h1>"));
    let dir = tempfile::tempdir().unwrap();
    let jsonl = dir.path().join("items.jsonl");
    let stats_path = dir.path().join("stats.json");

    let mut command = scraper();
    command
        .args([
            "--urls",
            &site.url("/"),
            "--max-depth",
            "1",
            "--allow-ip",
            "127.0.0.1/32",
            "--delay-ms",
            "0",
            "--field",
            "title=h1",
        ])
        .arg("--output-jsonl")
        .arg(&jsonl)
        .arg("--stats-json")
        .arg(&stats_path);
    let output = run(command).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stats: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&stats_path).unwrap()).unwrap();
    assert_eq!(stats["status"], "completed");
    assert_eq!(stats["stats"]["pages_fetched"], 2);
    assert_eq!(stats["stats"]["records_extracted"], 2);
    assert_eq!(stats["resumed"], false);
    assert_eq!(stats["checkpoint_path"], serde_json::Value::Null);
    assert_eq!(read_jsonl(&jsonl).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_to_replace_outputs_without_overwrite() {
    let site = MockSite::start().await;
    site.html("/", page("Home", ""));
    let dir = tempfile::tempdir().unwrap();
    let jsonl = dir.path().join("items.jsonl");
    let args = || {
        let mut command = scraper();
        command
            .arg("--urls")
            .arg(site.url("/"))
            .args([
                "--allow-ip",
                "127.0.0.1/32",
                "--delay-ms",
                "0",
                "--field",
                "title=h1",
            ])
            .arg("--output-jsonl")
            .arg(&jsonl);
        command
    };

    let first = run(args()).await;
    assert!(first.status.success());
    let before = std::fs::read_to_string(&jsonl).unwrap();

    let second = run(args()).await;
    assert_eq!(second.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(stderr.contains("already exists"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&jsonl).unwrap(),
        before,
        "the existing file is untouched"
    );

    let mut overwrite = args();
    overwrite.arg("--overwrite");
    let third = run(overwrite).await;
    assert!(
        third.status.success(),
        "{}",
        String::from_utf8_lossy(&third.stderr)
    );
    assert_eq!(read_jsonl(&jsonl).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_jsonl_records_on_stdout() {
    let site = MockSite::start().await;
    site.html("/", page("Streamed", ""));
    let dir = tempfile::tempdir().unwrap();

    let mut command = scraper();
    command
        .arg("--urls")
        .arg(site.url("/"))
        .args([
            "--allow-ip",
            "127.0.0.1/32",
            "--delay-ms",
            "0",
            "--field",
            "title=h1",
            "--output-jsonl",
            "-",
        ])
        .arg("--failures")
        .arg(dir.path().join("failures.jsonl"));
    let output = run(command).await;

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let records: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("each stdout line is JSON"))
        .collect();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["title"], "Streamed");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("crawl summary"),
        "logs and summary go to stderr"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saves_page_html_when_asked() {
    let site = MockSite::start().await;
    site.html("/", page("One", r#"<a href="/two">two</a>"#));
    site.html("/two", page("Two", ""));
    let dir = tempfile::tempdir().unwrap();
    let jsonl = dir.path().join("items.jsonl");
    let pages = dir.path().join("pages");

    let mut command = scraper();
    command
        .arg("--urls")
        .arg(site.url("/"))
        .args([
            "--max-depth",
            "1",
            "--allow-ip",
            "127.0.0.1/32",
            "--delay-ms",
            "0",
            "--field",
            "title=h1",
        ])
        .arg("--output-jsonl")
        .arg(&jsonl)
        .arg("--save-html")
        .arg(&pages);
    let output = run(command).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut names: Vec<String> = std::fs::read_dir(&pages)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "one file per fetched page: {names:?}");
    assert!(names.iter().all(|name| name.ends_with(".html")));
    let mut html = String::new();
    for name in &names {
        html.push_str(&std::fs::read_to_string(pages.join(name)).unwrap());
    }
    assert!(html.contains("One") && html.contains("Two"), "{html}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fail_on_failures_sets_exit_code_3() {
    let site = MockSite::start().await;
    site.html("/", page("Home", ""));
    let dir = tempfile::tempdir().unwrap();
    let jsonl = dir.path().join("items.jsonl");

    let mut command = scraper();
    command
        .arg("--urls")
        .arg(site.url("/"))
        .arg(site.url("/missing"))
        .args([
            "--allow-ip",
            "127.0.0.1/32",
            "--delay-ms",
            "0",
            "--field",
            "title=h1",
            "--fail-on-failures",
        ])
        .arg("--output-jsonl")
        .arg(&jsonl);
    let output = run(command).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "stderr: {stderr}");
    assert!(stderr.contains("--fail-on-failures"), "{stderr}");

    // Without the flag, a failed page is reported but the exit code stays 0.
    let mut command = scraper();
    command
        .arg("--urls")
        .arg(site.url("/missing"))
        .args(["--allow-ip", "127.0.0.1/32", "--delay-ms", "0"])
        .arg("--output-jsonl")
        .arg(&jsonl)
        .arg("--overwrite");
    let output = run(command).await;
    assert_eq!(output.status.code(), Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fail_on_empty_sets_exit_code_4() {
    let site = MockSite::start().await;
    // No <h2>, so the field is missing and no record is written.
    site.html("/", page("Plain", ""));
    let dir = tempfile::tempdir().unwrap();
    let jsonl = dir.path().join("items.jsonl");

    let mut command = scraper();
    command
        .arg("--urls")
        .arg(site.url("/"))
        .args([
            "--allow-ip",
            "127.0.0.1/32",
            "--delay-ms",
            "0",
            "--field",
            "title=h2",
            "--fail-on-empty",
        ])
        .arg("--output-jsonl")
        .arg(&jsonl);
    let output = run(command).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(4), "stderr: {stderr}");
    assert!(stderr.contains("--fail-on-empty"), "{stderr}");

    // With a matching element the flag does not change the exit code.
    site.html("/full", "<html><body><h2>Full</h2></body></html>");
    let mut command = scraper();
    command
        .arg("--urls")
        .arg(site.url("/full"))
        .args([
            "--allow-ip",
            "127.0.0.1/32",
            "--delay-ms",
            "0",
            "--field",
            "title=h2",
            "--fail-on-empty",
        ])
        .arg("--output-jsonl")
        .arg(&jsonl)
        .arg("--overwrite");
    let output = run(command).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Sends the platform's interrupt to the child. Returns false if that is not
/// possible in this environment.
#[cfg(unix)]
fn send_interrupt(child: &Child) -> bool {
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(windows)]
fn send_interrupt(child: &Child) -> bool {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    // SAFETY: plain FFI call; the child was spawned as the leader of its own
    // process group, so the event reaches only that group.
    unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) != 0 }
}

#[cfg(not(any(unix, windows)))]
fn send_interrupt(_child: &Child) -> bool {
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_signal_saves_state_and_exits_130() {
    let site = MockSite::start().await;
    let paths: Vec<String> = (0..4).map(|n| format!("/slow/{n}")).collect();
    for path in &paths {
        site.route_delayed(path, Reply::Html(page(path, "")), Duration::from_secs(30));
    }
    let dir = tempfile::tempdir().unwrap();
    let jsonl = dir.path().join("items.jsonl");
    let state = dir.path().join("state.json");

    let mut command = scraper();
    command.arg("--urls");
    for path in &paths {
        command.arg(site.url(path));
    }
    command
        .args([
            "--allow-ip",
            "127.0.0.1/32",
            "--delay-ms",
            "0",
            "--concurrency",
            "2",
            "--field",
            "title=h1",
        ])
        .arg("--output-jsonl")
        .arg(&jsonl)
        .arg("--resume-state")
        .arg(&state)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = command.spawn().unwrap();
    let mut stderr_pipe = child.stderr.take().unwrap();
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr_pipe.read_to_string(&mut text);
        text
    });

    // Wait until pages are in flight, then interrupt.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !site.hits().iter().any(|hit| hit.path.starts_with("/slow/")) {
        assert!(
            Instant::now() < deadline,
            "the scraper never requested a page"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !send_interrupt(&child) {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("skipping: cannot deliver an interrupt to a child process in this environment");
        return;
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the scraper did not shut down within 15s of the interrupt");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let stderr = stderr_reader.join().unwrap();

    assert_eq!(status.code(), Some(130), "stderr: {stderr}");
    assert!(stderr.contains("interrupted (4 URLs pending)"), "{stderr}");
    assert!(
        stderr.contains("--resume-state"),
        "the summary explains how to resume: {stderr}"
    );
    let checkpoint = Checkpoint::load(&state)
        .unwrap()
        .expect("checkpoint written on shutdown");
    assert_eq!(checkpoint.pending.len(), 4);
    assert!(Path::new(&jsonl).exists());
}
