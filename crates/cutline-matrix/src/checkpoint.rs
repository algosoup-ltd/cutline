//! Per-PR atomic JSONL checkpointing (`--checkpoint-file`) and real-time NDJSON progress streaming
//! (`--stream-events`) for `cutline matrix`.
//!
//! Safety invariants:
//! - Matches resumed PRs strictly by resolved full `(base_sha, head_sha)` AND a fingerprint of
//!   repo ID, mode, targets, package filter, shard settings, and calibrated profile — never stale refs.
//! - Truncates any torn trailing line from an earlier hard kill back to the last valid record
//!   boundary before appending, and propagates `sync_data()` errors.

use crate::MatrixError;
use cutline_core::matrix_report::{MatrixMode, PrMatrixRecord};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

const CHECKPOINT_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CheckpointLine {
    Meta {
        schema_version: u32,
        repo_id: String,
        mode: MatrixMode,
        targets: Vec<String>,
        fingerprint: String,
    },
    Pr {
        index: usize,
        total: usize,
        record: PrMatrixRecord,
    },
}

#[derive(Debug, Serialize)]
struct StreamEvent<'a> {
    event: &'static str,
    repo_id: &'a str,
    index: usize,
    total: usize,
    resumed: bool,
    record: &'a PrMatrixRecord,
}

/// Manages durable per-PR JSONL checkpoint read/append and live stderr NDJSON event emission.
pub struct CheckpointWriter {
    path: Option<PathBuf>,
    repo_id: String,
    stream_events: bool,
    resumed_by_sha: BTreeMap<(String, String), PrMatrixRecord>,
}

impl CheckpointWriter {
    /// Opens an existing matching checkpoint file (loading completed PRs by resolved SHA pair and
    /// truncating any torn trailing line) or creates a fresh checkpoint file with its metadata header.
    pub fn open(
        path: Option<&Path>,
        repo_id: &str,
        mode: MatrixMode,
        targets: &[String],
        fingerprint: &str,
        stream_events: bool,
    ) -> Result<Self, MatrixError> {
        let mut resumed_by_sha = BTreeMap::new();

        if let Some(cp_path) = path {
            if let Some(parent) = cp_path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)
                    .map_err(|e| MatrixError::Checkpoint(format!("mkdir failed: {e}")))?;
            }

            let mut matched_meta = false;
            let mut valid_byte_len: u64 = 0;
            let mut had_torn_tail = false;

            if cp_path.exists()
                && let Ok(file) = File::open(cp_path)
            {
                let mut reader = BufReader::new(file);
                let mut line = String::new();
                let mut line_idx = 0usize;
                loop {
                    line.clear();
                    let read_bytes = match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => {
                            had_torn_tail = true;
                            break;
                        }
                    };
                    if line.trim().is_empty() {
                        valid_byte_len += read_bytes as u64;
                        line_idx += 1;
                        continue;
                    }
                    let Ok(parsed) = serde_json::from_str::<CheckpointLine>(&line) else {
                        had_torn_tail = true;
                        break;
                    };
                    match parsed {
                        CheckpointLine::Meta {
                            schema_version,
                            repo_id: saved_repo,
                            mode: saved_mode,
                            targets: saved_targets,
                            fingerprint: saved_fp,
                        } if line_idx == 0 => {
                            if schema_version == CHECKPOINT_SCHEMA_VERSION
                                && saved_repo == repo_id
                                && saved_mode == mode
                                && saved_targets == targets
                                && saved_fp == fingerprint
                            {
                                matched_meta = true;
                                valid_byte_len += read_bytes as u64;
                            } else {
                                break;
                            }
                        }
                        CheckpointLine::Pr { record, .. } if matched_meta => {
                            resumed_by_sha
                                .insert((record.base_sha.clone(), record.head_sha.clone()), record);
                            valid_byte_len += read_bytes as u64;
                        }
                        _ => {
                            had_torn_tail = true;
                            break;
                        }
                    }
                    line_idx += 1;
                }
            }

            if matched_meta {
                if had_torn_tail {
                    // Truncate torn trailing line cleanly so future resumes read past this point.
                    let file = OpenOptions::new().write(true).open(cp_path).map_err(|e| {
                        MatrixError::Checkpoint(format!("truncate open failed: {e}"))
                    })?;
                    file.set_len(valid_byte_len)
                        .map_err(|e| MatrixError::Checkpoint(format!("truncate failed: {e}")))?;
                    file.sync_data().map_err(|e| {
                        MatrixError::Checkpoint(format!("truncate sync failed: {e}"))
                    })?;
                }
            } else {
                let mut file = File::create(cp_path).map_err(|e| {
                    MatrixError::Checkpoint(format!("failed creating checkpoint: {e}"))
                })?;
                let meta = CheckpointLine::Meta {
                    schema_version: CHECKPOINT_SCHEMA_VERSION,
                    repo_id: repo_id.to_owned(),
                    mode,
                    targets: targets.to_vec(),
                    fingerprint: fingerprint.to_owned(),
                };
                let json = serde_json::to_string(&meta)
                    .map_err(|e| MatrixError::Checkpoint(format!("meta json error: {e}")))?;
                writeln!(file, "{json}")
                    .map_err(|e| MatrixError::Checkpoint(format!("write meta failed: {e}")))?;
                file.flush()
                    .map_err(|e| MatrixError::Checkpoint(format!("flush meta failed: {e}")))?;
                file.sync_data()
                    .map_err(|e| MatrixError::Checkpoint(format!("sync meta failed: {e}")))?;
            }
        }

        Ok(Self {
            path: path.map(Path::to_path_buf),
            repo_id: repo_id.to_owned(),
            stream_events,
            resumed_by_sha,
        })
    }

    /// Returns a previously checkpointed `PrMatrixRecord` ONLY when the exact resolved
    /// `(base_sha, head_sha)` pair matches a valid checkpointed record.
    pub fn find_resumed(&self, base_sha: &str, head_sha: &str) -> Option<PrMatrixRecord> {
        self.resumed_by_sha
            .get(&(base_sha.to_owned(), head_sha.to_owned()))
            .cloned()
    }

    /// Persists one newly finished PR atomically to the checkpoint JSONL file and emits a
    /// real-time NDJSON event to stderr when `--stream-events` is active.
    pub fn record_pr(
        &self,
        index: usize,
        total: usize,
        record: &PrMatrixRecord,
        resumed: bool,
    ) -> Result<(), MatrixError> {
        if !resumed && let Some(ref cp_path) = self.path {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(cp_path)
                .map_err(|e| MatrixError::Checkpoint(format!("open checkpoint failed: {e}")))?;
            let line = CheckpointLine::Pr {
                index,
                total,
                record: record.clone(),
            };
            let json = serde_json::to_string(&line)
                .map_err(|e| MatrixError::Checkpoint(format!("pr json error: {e}")))?;
            writeln!(file, "{json}")
                .map_err(|e| MatrixError::Checkpoint(format!("write pr failed: {e}")))?;
            file.flush()
                .map_err(|e| MatrixError::Checkpoint(format!("flush pr failed: {e}")))?;
            file.sync_data()
                .map_err(|e| MatrixError::Checkpoint(format!("sync pr failed: {e}")))?;
        }

        if self.stream_events {
            let evt = StreamEvent {
                event: "pr_done",
                repo_id: &self.repo_id,
                index,
                total,
                resumed,
                record,
            };
            if let Ok(json) = serde_json::to_string(&evt) {
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(stderr, "{json}");
                let _ = stderr.flush();
            }
        }

        Ok(())
    }
}
