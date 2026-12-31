//! Output: streaming JSON Lines / CSV record writers, the failures log and the
//! end-of-run summary.
//!
//! Every writer counts the exact number of bytes it has handed to the operating
//! system. A checkpoint stores those offsets right after an `fsync`; on resume
//! each file is truncated back to its recorded offset. Anything written after
//! the last checkpoint belongs to pages that are still pending in that
//! checkpoint and will be fetched again, so committed records are never lost
//! and never duplicated.
//!
//! Records are flushed to the OS after every page, so even a hard kill only
//! loses pages that were in flight; a graceful shutdown also `fsync`s.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};

use crate::config::{Settings, comparable_path};
use crate::parser::FieldValue;

/// Current time as RFC 3339 (UTC, second precision).
pub fn now_rfc3339() -> String {
    humantime::format_rfc3339_seconds(SystemTime::now()).to_string()
}

/// One extracted record.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub page_url: String,
    pub fetched_at: String,
    /// One value per configured field, in field order.
    pub values: Vec<FieldValue>,
}

/// Byte offset of an output file at a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMark {
    pub path: PathBuf,
    pub offset: u64,
}

/// Offsets of every output file at a checkpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputMarks {
    pub jsonl: Option<FileMark>,
    pub csv: Option<FileMark>,
    pub failures: Option<FileMark>,
}

/// Categories written to the failures log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// Timeouts, connection errors, DNS failures, truncated bodies.
    Network,
    /// Non-2xx responses (after retries, where applicable).
    HttpStatus,
    /// The page was fetched but the extraction rules produced no valid record.
    ParseMiss,
    /// Malformed seed URL or redirect `Location`.
    InvalidUrl,
    /// Refused by the network policy (SSRF protection).
    Blocked,
    BodyTooLarge,
    TooManyRedirects,
    /// robots.txt could not be fetched, so the origin is treated as disallowed.
    RobotsUnreachable,
    /// A worker task failed unexpectedly.
    Internal,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::HttpStatus => "http_status",
            Self::ParseMiss => "parse_miss",
            Self::InvalidUrl => "invalid_url",
            Self::Blocked => "blocked",
            Self::BodyTooLarge => "body_too_large",
            Self::TooManyRedirects => "too_many_redirects",
            Self::RobotsUnreachable => "robots_unreachable",
            Self::Internal => "internal",
        }
    }
}

/// One line of the failures log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureEntry {
    pub url: String,
    pub kind: FailureKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub reason: String,
    pub attempts: u32,
    pub depth: u32,
    /// The page that linked to (or redirected to) this URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub timestamp: String,
}

/// File writer that counts bytes handed to the OS.
#[derive(Debug)]
struct CountingFile {
    file: File,
    written: u64,
}

impl Write for CountingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[derive(Debug)]
struct LineFile {
    path: PathBuf,
    writer: BufWriter<CountingFile>,
}

impl LineFile {
    fn write_json<T: Serialize>(&mut self, value: &T) -> io::Result<()> {
        // Serialize first so a line is handed to the buffer in one piece.
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        self.writer.write_all(&line)
    }

    fn sync(&mut self) -> io::Result<FileMark> {
        self.writer.flush()?;
        let inner = self.writer.get_ref();
        inner.file.sync_data()?;
        Ok(FileMark {
            path: self.path.clone(),
            offset: inner.written,
        })
    }
}

#[derive(Debug)]
enum JsonlTarget {
    File(LineFile),
    Stdout(BufWriter<io::Stdout>),
}

#[derive(Debug)]
struct CsvFile {
    path: PathBuf,
    writer: csv::Writer<CountingFile>,
}

/// All output streams of a crawl.
#[derive(Debug)]
pub struct OutputSink {
    jsonl: Option<JsonlTarget>,
    csv: Option<CsvFile>,
    failures: LineFile,
    field_names: Vec<String>,
    list_separator: String,
    escape_formulas: bool,
}

impl OutputSink {
    /// Opens (or, with `resume`, reopens and truncates) every output file.
    pub fn open(settings: &Settings, resume: Option<&OutputMarks>) -> Result<Self> {
        let output = &settings.config.output;
        let overwrite = output.overwrite;
        let marks = resume.cloned();
        let check = |what: &str, path: Option<&Path>, mark: Option<&FileMark>| -> Result<()> {
            if resume.is_none() {
                return Ok(());
            }
            match (path, mark) {
                (None, None) => Ok(()),
                (Some(path), Some(mark)) => {
                    ensure!(
                        comparable_path(path) == comparable_path(&mark.path),
                        "the {what} path changed since the checkpoint was written ({} -> {}); \
                         resume with the same outputs or delete the checkpoint",
                        mark.path.display(),
                        path.display()
                    );
                    Ok(())
                }
                (Some(path), None) => bail!(
                    "the {what} {} was not part of the checkpointed crawl; outputs cannot change on resume",
                    path.display()
                ),
                (None, Some(mark)) => bail!(
                    "the checkpointed crawl also wrote the {what} {}; pass the same outputs when resuming",
                    mark.path.display()
                ),
            }
        };

        let stdout = Path::new("-");
        let jsonl_path = output.jsonl.as_deref();
        let jsonl_mark = marks.as_ref().and_then(|m| m.jsonl.as_ref());
        let csv_mark = marks.as_ref().and_then(|m| m.csv.as_ref());
        let failures_mark = marks.as_ref().and_then(|m| m.failures.as_ref());
        check(
            "JSONL output",
            jsonl_path.filter(|p| *p != stdout),
            jsonl_mark,
        )?;
        check("CSV output", output.csv.as_deref(), csv_mark)?;
        check("failures log", Some(&settings.failures_path), failures_mark)?;

        let jsonl = match jsonl_path {
            None => None,
            Some(path) if path == stdout => Some(JsonlTarget::Stdout(BufWriter::new(io::stdout()))),
            Some(path) => Some(JsonlTarget::File(LineFile {
                path: path.to_path_buf(),
                writer: BufWriter::new(open_output(path, jsonl_mark, overwrite, "JSONL output")?),
            })),
        };
        let csv = match output.csv.as_deref() {
            None => None,
            Some(path) => {
                let file = open_output(path, csv_mark, overwrite, "CSV output")?;
                let needs_header = file.written == 0;
                let mut writer = csv::WriterBuilder::new()
                    .has_headers(false)
                    .from_writer(file);
                if needs_header {
                    writer
                        .write_record(&settings.csv_columns)
                        .with_context(|| {
                            format!("cannot write CSV header to {}", path.display())
                        })?;
                }
                Some(CsvFile {
                    path: path.to_path_buf(),
                    writer,
                })
            }
        };
        let failures = LineFile {
            path: settings.failures_path.clone(),
            writer: BufWriter::new(open_output(
                &settings.failures_path,
                failures_mark,
                overwrite,
                "failures log",
            )?),
        };

        Ok(Self {
            jsonl,
            csv,
            failures,
            field_names: settings.field_names(),
            list_separator: output.csv_list_separator.clone(),
            escape_formulas: output.csv_escape_formulas,
        })
    }

    /// Appends records to every record output.
    pub fn write_records(&mut self, records: &[Record]) -> io::Result<()> {
        for record in records {
            let json = JsonRecord {
                names: &self.field_names,
                record,
            };
            match &mut self.jsonl {
                Some(JsonlTarget::File(file)) => file.write_json(&json)?,
                Some(JsonlTarget::Stdout(out)) => {
                    let mut line = serde_json::to_vec(&json)?;
                    line.push(b'\n');
                    out.write_all(&line)?;
                }
                None => {}
            }
            if let Some(csv) = &mut self.csv {
                let row = csv_row(record, &self.list_separator, self.escape_formulas);
                csv.writer.write_record(&row)?;
            }
        }
        Ok(())
    }

    /// Appends one entry to the failures log.
    pub fn write_failure(&mut self, entry: &FailureEntry) -> io::Result<()> {
        self.failures.write_json(entry)
    }

    /// Hands all buffered data to the OS (survives a process crash).
    pub fn flush(&mut self) -> io::Result<()> {
        match &mut self.jsonl {
            Some(JsonlTarget::File(file)) => file.writer.flush()?,
            Some(JsonlTarget::Stdout(out)) => out.flush()?,
            None => {}
        }
        if let Some(csv) = &mut self.csv {
            csv.writer.flush()?;
        }
        self.failures.writer.flush()
    }

    /// Flushes and `fsync`s every file, returning their offsets.
    pub fn sync(&mut self) -> io::Result<OutputMarks> {
        self.flush()?;
        let jsonl = match &mut self.jsonl {
            Some(JsonlTarget::File(file)) => Some(file.sync()?),
            _ => None,
        };
        let csv = match &mut self.csv {
            Some(csv) => {
                csv.writer.flush()?;
                let inner = csv.writer.get_ref();
                inner.file.sync_data()?;
                Some(FileMark {
                    path: csv.path.clone(),
                    offset: inner.written,
                })
            }
            None => None,
        };
        let failures = Some(self.failures.sync()?);
        Ok(OutputMarks {
            jsonl,
            csv,
            failures,
        })
    }
}

/// Opens an output file for writing, either fresh or truncated to a checkpoint mark.
fn open_output(
    path: &Path,
    mark: Option<&FileMark>,
    overwrite: bool,
    what: &str,
) -> Result<CountingFile> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    match mark {
        Some(mark) => {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .with_context(|| {
                    format!("cannot reopen the {what} {} to resume", path.display())
                })?;
            let len = file.metadata()?.len();
            ensure!(
                len >= mark.offset,
                "the {what} {} is shorter ({len} bytes) than the checkpoint expects ({} bytes); \
                 it was modified or replaced, so the crawl cannot resume safely (delete the checkpoint to start over)",
                path.display(),
                mark.offset
            );
            if len > mark.offset {
                tracing::info!(
                    file = %path.display(),
                    discarded_bytes = len - mark.offset,
                    "discarding output written after the last checkpoint (those pages will be fetched again)"
                );
            }
            file.set_len(mark.offset)?;
            file.seek(SeekFrom::Start(mark.offset))?;
            Ok(CountingFile {
                file,
                written: mark.offset,
            })
        }
        None => {
            if !overwrite && let Ok(meta) = fs::metadata(path) {
                ensure!(
                    meta.len() == 0,
                    "the {what} {} already exists; pass --overwrite to replace it, \
                     or --resume-state to continue an earlier crawl",
                    path.display()
                );
            }
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)
                .with_context(|| format!("cannot create the {what} {}", path.display()))?;
            Ok(CountingFile { file, written: 0 })
        }
    }
}

/// Serializes a record as one flat JSON object with fields in configured order.
struct JsonRecord<'a> {
    names: &'a [String],
    record: &'a Record,
}

impl Serialize for JsonRecord<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2 + self.names.len()))?;
        map.serialize_entry("page_url", &self.record.page_url)?;
        map.serialize_entry("fetched_at", &self.record.fetched_at)?;
        for (name, value) in self.names.iter().zip(&self.record.values) {
            match value {
                FieldValue::Missing => map.serialize_entry(name, &Option::<&str>::None)?,
                FieldValue::Text(text) => map.serialize_entry(name, text)?,
                FieldValue::List(items) => map.serialize_entry(name, items)?,
            }
        }
        map.end()
    }
}

fn csv_row(record: &Record, list_separator: &str, escape_formulas: bool) -> Vec<String> {
    let mut row = Vec::with_capacity(2 + record.values.len());
    row.push(record.page_url.clone());
    row.push(record.fetched_at.clone());
    for value in &record.values {
        let cell = match value {
            FieldValue::Missing => String::new(),
            FieldValue::Text(text) => text.clone(),
            FieldValue::List(items) => items.join(list_separator),
        };
        row.push(if escape_formulas {
            escape_formula(cell)
        } else {
            cell
        });
    }
    row
}

/// Neutralizes CSV/spreadsheet formula injection (CWE-1236) by prefixing `'`
/// to cells a spreadsheet would evaluate. Plain numbers such as `-5.00` are
/// left untouched.
pub fn escape_formula(cell: String) -> String {
    let risky = cell.starts_with(['=', '+', '-', '@', '\t', '\r']);
    if risky && !is_plain_number(&cell) {
        format!("'{cell}")
    } else {
        cell
    }
}

/// True when a cell is only a number (`-5.00`, `+12%`, `1,234.50`, `1e5`), which
/// a spreadsheet shows as a value and not as code. Anything else that starts
/// with a risky character (for example `-1+1`) is treated as a formula.
fn is_plain_number(cell: &str) -> bool {
    let trimmed = cell.trim();
    let unsigned = trimmed.strip_suffix('%').unwrap_or(trimmed).trim();
    let cleaned: String = unsigned
        .chars()
        .filter(|c| !matches!(c, ',' | ' '))
        .collect();
    !cleaned.is_empty() && cleaned.parse::<f64>().is_ok_and(f64::is_finite)
}

/// Counters for one crawl (cumulative across resumes).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunStats {
    pub pages_fetched: u64,
    pub pages_skipped: u64,
    pub pages_failed: u64,
    pub parse_misses: u64,
    pub records_extracted: u64,
    pub records_invalid: u64,
    pub redirects_followed: u64,
    pub links_enqueued: u64,
    pub links_invalid: u64,
    pub links_dropped: u64,
    pub retries: u64,
    /// URLs taken from sitemaps and added as seeds.
    pub sitemap_urls: u64,
    pub bytes_downloaded: u64,
    pub skipped_by_reason: BTreeMap<String, u64>,
    pub failed_by_kind: BTreeMap<String, u64>,
}

/// How a crawl ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrawlStatus {
    /// The frontier was exhausted.
    Completed,
    /// `max_pages` was reached with URLs still queued.
    PageBudgetReached,
    /// Shutdown was requested (Ctrl+C / SIGTERM); state was saved.
    Interrupted,
}

impl CrawlStatus {
    /// Stable identifier used in logs and the `--stats-json` file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::PageBudgetReached => "page_budget_reached",
            Self::Interrupted => "interrupted",
        }
    }
}

/// Final report of a crawl.
#[derive(Debug, Clone)]
pub struct CrawlReport {
    pub status: CrawlStatus,
    pub stats: RunStats,
    pub elapsed: Duration,
    /// URLs still queued (persisted in the checkpoint, if any).
    pub pending: usize,
    pub resumed: bool,
    pub failures_path: PathBuf,
    pub checkpoint_path: Option<PathBuf>,
}

impl CrawlReport {
    /// Human-readable end-of-run summary.
    pub fn summary(&self) -> String {
        let s = &self.stats;
        let status = match self.status {
            CrawlStatus::Completed => "completed".to_owned(),
            CrawlStatus::PageBudgetReached => format!(
                "page budget reached ({} left in the queue)",
                urls(self.pending)
            ),
            CrawlStatus::Interrupted => format!("interrupted ({} pending)", urls(self.pending)),
        };
        let mut lines = vec![
            "── crawl summary ───────────────────────────────".to_owned(),
            format!(
                "  status             {status}{}",
                if self.resumed { " (resumed)" } else { "" }
            ),
            format!("  pages fetched      {}", s.pages_fetched),
            format!(
                "  pages skipped      {}{}",
                s.pages_skipped,
                breakdown(&s.skipped_by_reason)
            ),
            format!(
                "  pages failed       {}{}",
                s.pages_failed,
                breakdown(&s.failed_by_kind)
            ),
            format!("  parse misses       {}", s.parse_misses),
            format!(
                "  records extracted  {}{}",
                s.records_extracted,
                if s.records_invalid > 0 {
                    format!(" ({} invalid items dropped)", s.records_invalid)
                } else {
                    String::new()
                }
            ),
            format!(
                "  links queued       {}{}{}",
                s.links_enqueued,
                if s.links_invalid > 0 {
                    format!(" ({} invalid skipped)", s.links_invalid)
                } else {
                    String::new()
                },
                if s.links_dropped > 0 {
                    format!(" ({} dropped at the frontier cap)", s.links_dropped)
                } else {
                    String::new()
                }
            ),
            format!("  redirects followed {}", s.redirects_followed),
            format!("  retries            {}", s.retries),
            format!("  downloaded         {}", human_bytes(s.bytes_downloaded)),
            format!("  elapsed            {}", human_duration(self.elapsed)),
        ];
        if s.sitemap_urls > 0 {
            lines.push(format!("  sitemap seeds      {}", s.sitemap_urls));
        }
        if s.pages_failed > 0 || s.parse_misses > 0 {
            lines.push(format!(
                "  failures log       {}",
                self.failures_path.display()
            ));
        }
        if let Some(checkpoint) = &self.checkpoint_path
            && self.pending > 0
        {
            lines.push(format!(
                "  resume with        --resume-state {} (same outputs)",
                checkpoint.display()
            ));
        }
        lines.join("\n")
    }
}

/// Writes the run statistics as one JSON object (`--stats-json`).
///
/// The file is replaced on every run; a crash before the final write leaves the
/// previous version in place, which is why it is written only once, at the end.
pub fn write_stats(path: &Path, report: &CrawlReport) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    let document = serde_json::json!({
        "tool_version": env!("CARGO_PKG_VERSION"),
        "status": report.status.as_str(),
        "resumed": report.resumed,
        "pending": report.pending,
        "elapsed_secs": report.elapsed.as_secs_f64(),
        "failures_path": report.failures_path.to_string_lossy(),
        "checkpoint_path": report
            .checkpoint_path
            .as_ref()
            .map(|path| path.to_string_lossy()),
        "stats": &report.stats,
    });
    let mut data = serde_json::to_vec_pretty(&document).context("cannot serialize statistics")?;
    data.push(b'\n');
    fs::write(path, &data)
        .with_context(|| format!("cannot write statistics file {}", path.display()))?;
    Ok(())
}

fn urls(count: usize) -> String {
    if count == 1 {
        "1 URL".to_owned()
    } else {
        format!("{count} URLs")
    }
}

fn breakdown(counts: &BTreeMap<String, u64>) -> String {
    if counts.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = counts
        .iter()
        .map(|(key, count)| format!("{key}: {count}"))
        .collect();
    format!(" ({})", parts.join(", "))
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in UNITS {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    // Rounding can push a value up to 1024.0 (for example 1 MiB - 1 byte), so
    // promote it to the next unit instead of printing "1024.0 KiB".
    if value >= 1023.95 && unit != "TiB" {
        value /= 1024.0;
        unit = match unit {
            "B" => "KiB",
            "KiB" => "MiB",
            "MiB" => "GiB",
            _ => "TiB",
        };
    }
    format!("{value:.1} {unit}")
}

fn human_duration(duration: Duration) -> String {
    let secs = duration.as_secs_f64();
    if secs < 1.0 {
        format!("{}ms", duration.as_millis())
    } else if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let total = duration.as_secs();
        let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
        if hours > 0 {
            format!("{hours}h {minutes}m {seconds}s")
        } else {
            format!("{minutes}m {seconds}s")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, FieldConfig};

    fn settings(dir: &Path, csv: bool) -> Settings {
        let mut config = Config::default();
        config.http.use_env_proxy = false;
        config.output.jsonl = Some(dir.join("items.jsonl"));
        if csv {
            config.output.csv = Some(dir.join("items.csv"));
        }
        config.extract.fields = vec![
            FieldConfig::new("title", "h1"),
            FieldConfig::new("tags", "li").multiple(),
        ];
        Settings::from_config(config).unwrap()
    }

    fn record(n: u32) -> Record {
        Record {
            page_url: format!("https://e.com/{n}"),
            fetched_at: "2026-01-01T00:00:00Z".into(),
            values: vec![
                FieldValue::Text(format!("Title, \"{n}\"")),
                FieldValue::List(vec!["a".into(), "b".into()]),
            ],
        }
    }

    #[test]
    fn writes_ordered_jsonl_and_quoted_csv() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path(), true);
        let mut sink = OutputSink::open(&settings, None).unwrap();
        let mut missing = record(2);
        missing.values[1] = FieldValue::Missing;
        sink.write_records(&[record(1), missing]).unwrap();
        sink.sync().unwrap();

        let jsonl = fs::read_to_string(dir.path().join("items.jsonl")).unwrap();
        let lines: Vec<&str> = jsonl.lines().collect();
        assert_eq!(
            lines[0],
            r#"{"page_url":"https://e.com/1","fetched_at":"2026-01-01T00:00:00Z","title":"Title, \"1\"","tags":["a","b"]}"#
        );
        assert!(lines[1].ends_with(r#""tags":null}"#));

        let csv = fs::read_to_string(dir.path().join("items.csv")).unwrap();
        let rows: Vec<&str> = csv.lines().collect();
        assert_eq!(rows[0], "page_url,fetched_at,title,tags");
        assert_eq!(
            rows[1],
            r#"https://e.com/1,2026-01-01T00:00:00Z,"Title, ""1""",a | b"#
        );
        assert_eq!(
            rows[2],
            r#"https://e.com/2,2026-01-01T00:00:00Z,"Title, ""2""","#
        );
    }

    #[test]
    fn refuses_to_clobber_existing_outputs() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("items.jsonl"), "precious\n").unwrap();
        let settings = settings(dir.path(), false);
        let err = OutputSink::open(&settings, None).unwrap_err().to_string();
        assert!(err.contains("already exists"), "{err}");

        let mut config = settings.config.clone();
        config.output.overwrite = true;
        let settings = Settings::from_config(config).unwrap();
        OutputSink::open(&settings, None).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("items.jsonl")).unwrap(),
            ""
        );
    }

    #[test]
    fn resume_truncates_to_checkpoint_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path(), true);
        let mut sink = OutputSink::open(&settings, None).unwrap();
        sink.write_records(&[record(1)]).unwrap();
        let marks = sink.sync().unwrap();
        // Written after the checkpoint: must disappear on resume.
        sink.write_records(&[record(2)]).unwrap();
        sink.flush().unwrap();
        drop(sink);

        let mut sink = OutputSink::open(&settings, Some(&marks)).unwrap();
        sink.write_records(&[record(3)]).unwrap();
        sink.sync().unwrap();

        let jsonl = fs::read_to_string(dir.path().join("items.jsonl")).unwrap();
        let urls: Vec<String> = jsonl
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["page_url"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(urls, ["https://e.com/1", "https://e.com/3"]);
        let csv = fs::read_to_string(dir.path().join("items.csv")).unwrap();
        assert_eq!(
            csv.lines().count(),
            3,
            "header + 2 rows, no duplicate header: {csv}"
        );
        assert!(!csv.contains("e.com/2"));
    }

    #[test]
    fn resume_rejects_modified_or_changed_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path(), false);
        let mut sink = OutputSink::open(&settings, None).unwrap();
        sink.write_records(&[record(1), record(2)]).unwrap();
        let marks = sink.sync().unwrap();
        drop(sink);

        fs::write(dir.path().join("items.jsonl"), "x\n").unwrap();
        let err = OutputSink::open(&settings, Some(&marks))
            .unwrap_err()
            .to_string();
        assert!(err.contains("shorter"), "{err}");

        let with_csv = self::settings(dir.path(), true);
        let err = OutputSink::open(&with_csv, Some(&marks))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("was not part of the checkpointed crawl"),
            "{err}"
        );
    }

    #[test]
    fn escapes_spreadsheet_formulas() {
        assert_eq!(
            escape_formula("=HYPERLINK(\"x\")".into()),
            "'=HYPERLINK(\"x\")"
        );
        assert_eq!(escape_formula("@SUM(A1)".into()), "'@SUM(A1)");
        assert_eq!(escape_formula("+1 (555) 0100".into()), "'+1 (555) 0100");
        assert_eq!(
            escape_formula("-cmd|' /C calc'!A0".into()),
            "'-cmd|' /C calc'!A0"
        );
        assert_eq!(escape_formula("-5.00".into()), "-5.00");
        assert_eq!(escape_formula("+12%".into()), "+12%");
        assert_eq!(escape_formula("-1,234.50".into()), "-1,234.50");
        assert_eq!(escape_formula("-1e5".into()), "-1e5");
        // Arithmetic that only looks numeric must still be neutralized.
        assert_eq!(escape_formula("-1+1".into()), "'-1+1");
        assert_eq!(escape_formula("+2*3".into()), "'+2*3");
        assert_eq!(escape_formula("-1-1".into()), "'-1-1");
        assert_eq!(escape_formula("-inf".into()), "'-inf");
        assert_eq!(escape_formula("plain text".into()), "plain text");
        assert_eq!(escape_formula("\t=1+1".into()), "'\t=1+1");
        assert_eq!(escape_formula("\r=1+1".into()), "'\r=1+1");
        assert_eq!(escape_formula("".into()), "");
    }

    #[test]
    fn writes_machine_readable_statistics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("stats.json");
        let report = CrawlReport {
            status: CrawlStatus::PageBudgetReached,
            stats: RunStats {
                pages_fetched: 3,
                records_extracted: 5,
                ..RunStats::default()
            },
            elapsed: Duration::from_millis(1500),
            pending: 7,
            resumed: true,
            failures_path: dir.path().join("failures.jsonl"),
            checkpoint_path: None,
        };
        write_stats(&path, &report).unwrap();
        let stats: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(stats["status"], "page_budget_reached");
        assert_eq!(stats["pending"], 7);
        assert_eq!(stats["resumed"], true);
        assert_eq!(stats["elapsed_secs"], 1.5);
        assert_eq!(stats["stats"]["pages_fetched"], 3);
        assert_eq!(stats["stats"]["records_extracted"], 5);
        assert!(stats["checkpoint_path"].is_null());
    }

    #[test]
    fn summary_reports_link_and_failure_counts() {
        let report = CrawlReport {
            status: CrawlStatus::Completed,
            stats: RunStats {
                pages_fetched: 4,
                links_enqueued: 9,
                links_invalid: 2,
                links_dropped: 1,
                pages_failed: 1,
                ..RunStats::default()
            },
            elapsed: Duration::from_secs(1),
            pending: 0,
            resumed: false,
            failures_path: PathBuf::from("out/failures.jsonl"),
            checkpoint_path: None,
        };
        let summary = report.summary();
        assert!(
            summary.contains("status             completed"),
            "{summary}"
        );
        assert!(
            summary.contains(
                "links queued       9 (2 invalid skipped) (1 dropped at the frontier cap)"
            ),
            "{summary}"
        );
        assert!(
            summary.contains("failures log       out/failures.jsonl"),
            "{summary}"
        );
    }

    #[test]
    fn formats_summary_values() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MiB");
        // Rounding must not print 1024.0 of the smaller unit.
        assert_eq!(human_bytes(1024 * 1024 - 1), "1.0 MiB");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024 * 1024 * 1024 - 1), "1.0 GiB");
        assert_eq!(human_bytes(1536 * 1024), "1.5 MiB");
        let tib = 1024_u64 * 1024 * 1024 * 1024;
        assert_eq!(human_bytes(tib), "1.0 TiB");
        assert_eq!(human_bytes(tib - 1), "1.0 TiB");
        assert_eq!(human_bytes(2 * tib), "2.0 TiB");
        assert_eq!(human_duration(Duration::from_millis(850)), "850ms");
        assert_eq!(human_duration(Duration::from_millis(12_340)), "12.3s");
        assert_eq!(human_duration(Duration::from_secs(59)), "59.0s");
        assert_eq!(human_duration(Duration::from_secs(60)), "1m 0s");
        assert_eq!(human_duration(Duration::from_secs(125)), "2m 5s");
        assert_eq!(human_duration(Duration::from_secs(3725)), "1h 2m 5s");
    }
}
