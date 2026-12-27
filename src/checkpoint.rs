//! Crash-safe crawl checkpoints (`--resume-state`).
//!
//! A checkpoint is a single JSON document holding the de-duplication set, the
//! pending frontier (including pages that were in flight), counters, and the
//! byte offsets of every output file. It is written atomically: serialize to a
//! temporary file in the same directory, `fsync` it, then rename it over the
//! previous checkpoint. Outputs are `fsync`ed *before* their offsets are
//! recorded, so a checkpoint never points past durable data.
//!
//! Recovery is deterministic: outputs are truncated to the recorded offsets,
//! the frontier is restored in its original order, and only pages that were
//! not committed at checkpoint time are fetched again.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::output::{OutputMarks, RunStats};
use crate::pipeline::QueuedUrl;

/// Format version of the checkpoint file.
pub const CHECKPOINT_VERSION: u32 = 1;

/// Persisted crawl state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub version: u32,
    pub tool_version: String,
    /// Fingerprint of the output schema; resuming with different extraction
    /// settings would mix incompatible records.
    pub fingerprint: String,
    pub updated_at: String,
    pub seeds: Vec<String>,
    pub outputs: OutputMarks,
    pub stats: RunStats,
    /// Pages charged to the `max_pages` budget (in-flight pages excluded).
    pub pages_attempted: u64,
    pub next_seq: u64,
    /// Every URL ever queued (sorted).
    pub seen: Vec<String>,
    /// URLs still to fetch, in frontier order.
    pub pending: Vec<QueuedUrl>,
}

impl Checkpoint {
    /// Loads a checkpoint; `Ok(None)` if the file does not exist yet.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let data = match fs::read(path) {
            Ok(data) => data,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("cannot read checkpoint {}", path.display()));
            }
        };
        let checkpoint: Self = serde_json::from_slice(&data).with_context(|| {
            format!(
                "checkpoint {} is corrupt; delete it to start a fresh crawl",
                path.display()
            )
        })?;
        ensure!(
            checkpoint.version == CHECKPOINT_VERSION,
            "checkpoint {} has unsupported version {} (expected {CHECKPOINT_VERSION})",
            path.display(),
            checkpoint.version
        );
        Ok(Some(checkpoint))
    }

    /// True when the file was written by a different tool version. Resuming is
    /// still safe (the format version is checked), but the caller should warn.
    pub fn written_by_other_version(&self) -> bool {
        self.tool_version != env!("CARGO_PKG_VERSION")
    }

    /// Ensures the checkpoint was produced with the same output schema.
    pub fn verify(&self, fingerprint: &str, path: &Path) -> Result<()> {
        ensure!(
            self.fingerprint == fingerprint,
            "checkpoint {} was written with different extraction/output settings; \
             resume with the original settings or delete the checkpoint to start over",
            path.display()
        );
        Ok(())
    }

    /// Writes the checkpoint atomically (temp file + fsync + rename).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create directory {}", parent.display()))?;
        }
        let temp = temp_path(path);
        let data = serde_json::to_vec(self).context("cannot serialize checkpoint")?;
        {
            let mut file = File::create(&temp).with_context(|| {
                format!("cannot create temporary checkpoint {}", temp.display())
            })?;
            file.write_all(&data)?;
            file.sync_all()
                .with_context(|| format!("cannot sync temporary checkpoint {}", temp.display()))?;
        }
        replace_file(&temp, path)
            .with_context(|| format!("cannot replace checkpoint {}", path.display()))?;
        sync_parent_dir(path);
        Ok(())
    }
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Renames `from` over `to`. On Windows the target can be briefly locked by
/// virus scanners or indexers, so sharing violations are retried.
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err)
                if cfg!(windows)
                    && err.kind() == io::ErrorKind::PermissionDenied
                    && attempt < 5 =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(20 * attempt));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Makes the rename itself durable on POSIX systems (no-op elsewhere).
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Ok(dir) = File::open(dir) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::FileMark;
    use crate::pipeline::QueueKind;

    fn sample() -> Checkpoint {
        Checkpoint {
            version: CHECKPOINT_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").into(),
            fingerprint: "abc".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            seeds: vec!["https://e.com/".into()],
            outputs: OutputMarks {
                jsonl: Some(FileMark {
                    path: "out/items.jsonl".into(),
                    offset: 42,
                }),
                csv: None,
                failures: None,
            },
            stats: RunStats::default(),
            pages_attempted: 3,
            next_seq: 9,
            seen: vec!["https://e.com/".into(), "https://e.com/a".into()],
            pending: vec![QueuedUrl {
                url: "https://e.com/a".into(),
                depth: 1,
                seq: 8,
                kind: QueueKind::Link,
                pagination_hops: 0,
                redirect_hops: 0,
                parent: Some("https://e.com/".into()),
            }],
        }
    }

    #[test]
    fn round_trips_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("state.json");
        assert_eq!(Checkpoint::load(&path).unwrap(), None);

        let checkpoint = sample();
        checkpoint.save(&path).unwrap();
        let mut updated = checkpoint.clone();
        updated.next_seq = 10;
        updated.save(&path).unwrap();

        assert_eq!(Checkpoint::load(&path).unwrap(), Some(updated));
        assert!(
            !temp_path(&path).exists(),
            "temporary file must be renamed away"
        );
    }

    #[test]
    fn rejects_corrupt_and_mismatched_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(&path, b"{ not json").unwrap();
        let err = format!("{:#}", Checkpoint::load(&path).unwrap_err());
        assert!(err.contains("corrupt"), "{err}");

        let mut future = sample();
        future.version = 99;
        fs::write(&path, serde_json::to_vec(&future).unwrap()).unwrap();
        assert!(
            Checkpoint::load(&path)
                .unwrap_err()
                .to_string()
                .contains("version")
        );

        let checkpoint = sample();
        assert!(checkpoint.verify("abc", &path).is_ok());
        assert!(checkpoint.verify("other", &path).is_err());
    }

    #[test]
    fn flags_a_checkpoint_from_another_tool_version() {
        let mut checkpoint = sample();
        assert!(!checkpoint.written_by_other_version());
        checkpoint.tool_version = "0.0.0-old".into();
        assert!(checkpoint.written_by_other_version());
    }
}
