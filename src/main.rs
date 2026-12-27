//! CLI entry point: argument parsing, logging, shutdown signals and exit codes.
//!
//! Exit codes: `0` the crawl finished (see the summary and failures log),
//! `1` fatal error (bad configuration, unwritable output, ...), `2` invalid
//! command line, `3` the crawl finished but pages failed (`--fail-on-failures`),
//! `4` the crawl finished but no records were extracted (`--fail-on-empty`),
//! `130` interrupted by Ctrl+C / SIGTERM (state saved).

use std::io::IsTerminal;
use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use rust_scraper::config::{self, Cli, Settings};
use rust_scraper::output::CrawlStatus;
use rust_scraper::pipeline::Crawler;

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing(&cli);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("error: cannot start the async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let config = config::load(&cli)?;
    if cli.print_config {
        print!("{}", toml::to_string_pretty(&config)?);
        return Ok(ExitCode::SUCCESS);
    }
    let settings = Settings::from_config(config)?;

    let cancel = CancellationToken::new();
    tokio::spawn(watch_shutdown_signals(cancel.clone()));

    let crawler = Crawler::new(settings);
    let stats_path = crawler.settings().config.output.stats_json.clone();
    let report = crawler.run(cancel).await?;
    eprintln!("{}", report.summary());
    if let Some(path) = stats_path {
        rust_scraper::output::write_stats(&path, &report)?;
    }
    Ok(match report.status {
        CrawlStatus::Interrupted => ExitCode::from(130),
        CrawlStatus::Completed | CrawlStatus::PageBudgetReached
            if cli.fail_on_failures && report.stats.pages_failed > 0 =>
        {
            eprintln!(
                "error: {} failed (--fail-on-failures); see the failures log",
                report.stats.pages_failed
            );
            ExitCode::from(3)
        }
        CrawlStatus::Completed | CrawlStatus::PageBudgetReached
            if cli.fail_on_empty && report.stats.records_extracted == 0 =>
        {
            eprintln!("error: no records extracted (--fail-on-empty)");
            ExitCode::from(4)
        }
        CrawlStatus::Completed | CrawlStatus::PageBudgetReached => ExitCode::SUCCESS,
    })
}

/// Logs go to stderr so `--output-jsonl -` can stream records on stdout.
fn init_tracing(cli: &Cli) {
    let default_filter = match (cli.quiet, cli.verbose) {
        (true, _) => "warn",
        (false, 0) => "warn,rust_scraper=info",
        (false, 1) => "warn,rust_scraper=debug",
        (false, _) => "info,rust_scraper=trace",
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    // Colors only for interactive terminals (https://no-color.org is honored).
    let ansi = std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(ansi)
        .with_target(false);
    if cli.log_json {
        builder.json().init();
    } else {
        builder.compact().init();
    }
}

/// First signal: graceful shutdown (in-flight pages are re-queued, outputs are
/// flushed and synced, the checkpoint is saved). Second signal: exit now.
async fn watch_shutdown_signals(cancel: CancellationToken) {
    if let Err(err) = shutdown_signal().await {
        tracing::warn!("cannot listen for shutdown signals: {err}");
        return;
    }
    tracing::warn!("shutdown requested: saving state (press Ctrl+C again to quit immediately)");
    cancel.cancel();
    if shutdown_signal().await.is_ok() {
        eprintln!(
            "forced exit: pages in flight were not committed; resume from the last checkpoint"
        );
        std::process::exit(130);
    }
}

#[cfg(unix)]
async fn shutdown_signal() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(windows)]
async fn shutdown_signal() -> std::io::Result<()> {
    use tokio::signal::windows::{ctrl_break, ctrl_close};
    let mut ctrl_break = ctrl_break()?;
    let mut ctrl_close = ctrl_close()?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = ctrl_break.recv() => Ok(()),
        _ = ctrl_close.recv() => Ok(()),
    }
}

#[cfg(not(any(unix, windows)))]
async fn shutdown_signal() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}
