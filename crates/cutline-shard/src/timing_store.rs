use cutline_core::graph_ir::TestUnit;
use cutline_core::timing_report::TimingRecord;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use thiserror::Error;

pub const TIMING_STORE_MAGIC: &[u8; 4] = b"CTTM";
pub const TIMING_STORE_SCHEMA_VERSION: u32 = 1;
const ZSTD_COMPRESSION_LEVEL: i32 = 3;
const DEFAULT_COLD_TEST_MS: u64 = 1000;

#[derive(Debug, Error)]
pub enum TimingStoreError {
    #[error("failed writing timing store to {path}: {source}")]
    WriteFailed {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed serialising timing store: {0}")]
    SerialiseFailed(String),
    #[error("failed compressing timing store: {0}")]
    CompressFailed(String),
}

/// Exponentially weighted moving average (EWMA) execution telemetry for one test or test file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimingEntry {
    pub ewma_ms: u64,
    pub samples: u32,
    pub fail_count: u32,
    pub last_failed: bool,
}

/// Persistent compressed timing table cached in `.cutline/timings.bin.zst` (via `actions/cache`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimingStore {
    pub schema_version: u32,
    pub entries: BTreeMap<String, TimingEntry>,
}

#[derive(Debug)]
pub enum TimingLoadOutcome {
    Loaded(TimingStore),
    Missing,
    Invalidated { reason: String },
}

impl TimingStore {
    pub fn new() -> Self {
        Self {
            schema_version: TIMING_STORE_SCHEMA_VERSION,
            entries: BTreeMap::new(),
        }
    }

    /// Updates EWMA durations and failure history from normalised JUnit / CTRF / Go JSON records.
    pub fn ingest(&mut self, records: &[TimingRecord]) {
        self.schema_version = TIMING_STORE_SCHEMA_VERSION;
        for rec in records {
            let duration = rec.duration_ms.max(1);
            let mut keys = vec![rec.test_name.clone()];
            if let Some(ref cls) = rec.classname {
                keys.push(format!("{cls}::{}", rec.test_name));
                keys.push(format!("{cls} > {}", rec.test_name));
                keys.push(cls.clone());
            }
            for key in keys {
                self.entries
                    .entry(key)
                    .and_modify(|e| {
                        // EWMA with alpha = 0.3 weights recent runs without letting one outlier erase history.
                        e.ewma_ms =
                            ((e.ewma_ms as f64 * 0.7) + (duration as f64 * 0.3)).round() as u64;
                        e.samples = e.samples.saturating_add(1);
                        if rec.failed {
                            e.fail_count = e.fail_count.saturating_add(1);
                        }
                        e.last_failed = rec.failed;
                    })
                    .or_insert(TimingEntry {
                        ewma_ms: duration,
                        samples: 1,
                        fail_count: u32::from(rec.failed),
                        last_failed: rec.failed,
                    });
            }
        }
    }

    /// Computes p75 fallback duration so unseen/new tests receive a realistic conservative estimate
    /// rather than 0ms (which would stack brand-new slow tests onto Shard 1).
    pub fn p75_duration_ms(&self) -> u64 {
        if self.entries.is_empty() {
            return DEFAULT_COLD_TEST_MS;
        }
        let mut vals: Vec<u64> = self.entries.values().map(|e| e.ewma_ms.max(1)).collect();
        vals.sort_unstable();
        let idx = ((vals.len() - 1) * 3) / 4;
        vals[idx]
    }

    /// Estimates execution duration for `test`, returning `(duration_ms, cache_hit)`.
    /// Always checks file-qualified keys before bare test names so common titles like `"works"`
    /// across different spec files never collide.
    pub fn estimate_test_ms(&self, test: &TestUnit, fallback_ms: u64) -> (u64, bool) {
        if let Some(entry) = self.entries.get(test.id.as_str()) {
            return (entry.ewma_ms.max(1), true);
        }
        if let Some(ref sym) = test.symbol_name {
            let file_sym = format!("{}::{sym}", test.file.as_str());
            if let Some(entry) = self.entries.get(&file_sym) {
                return (entry.ewma_ms.max(1), true);
            }
            let file_gt = format!("{} > {sym}", test.file.as_str());
            if let Some(entry) = self.entries.get(&file_gt) {
                return (entry.ewma_ms.max(1), true);
            }
        }
        let file_tok = format!("{}::{}", test.file.as_str(), test.filter_token);
        if let Some(entry) = self.entries.get(&file_tok) {
            return (entry.ewma_ms.max(1), true);
        }
        if let Some(entry) = self.entries.get(test.file.as_str()) {
            return (entry.ewma_ms.max(1), true);
        }
        if let Some(entry) = self.entries.get(test.filter_token.as_str()) {
            return (entry.ewma_ms.max(1), true);
        }
        if let Some(ref sym) = test.symbol_name
            && let Some(entry) = self.entries.get(sym.as_str())
        {
            return (entry.ewma_ms.max(1), true);
        }
        (fallback_ms.max(1), false)
    }

    pub fn save(&self, path: &Path) -> Result<usize, TimingStoreError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| TimingStoreError::WriteFailed {
                path: parent.display().to_string(),
                source,
            })?;
        }
        let payload = postcard::to_allocvec(self)
            .map_err(|err| TimingStoreError::SerialiseFailed(err.to_string()))?;
        let compressed = zstd::stream::encode_all(payload.as_slice(), ZSTD_COMPRESSION_LEVEL)
            .map_err(|err| TimingStoreError::CompressFailed(err.to_string()))?;

        let mut bytes = Vec::with_capacity(8 + compressed.len());
        bytes.extend_from_slice(TIMING_STORE_MAGIC);
        bytes.extend_from_slice(&TIMING_STORE_SCHEMA_VERSION.to_le_bytes());
        bytes.extend_from_slice(&compressed);

        let tmp = path.with_extension("bin.zst.tmp");
        let mut f = fs::File::create(&tmp).map_err(|source| TimingStoreError::WriteFailed {
            path: tmp.display().to_string(),
            source,
        })?;
        f.write_all(&bytes)
            .and_then(|()| f.sync_all())
            .map_err(|source| TimingStoreError::WriteFailed {
                path: tmp.display().to_string(),
                source,
            })?;
        fs::rename(&tmp, path).map_err(|source| TimingStoreError::WriteFailed {
            path: path.display().to_string(),
            source,
        })?;
        Ok(bytes.len())
    }

    pub fn load(path: &Path) -> TimingLoadOutcome {
        let raw = match fs::read(path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return TimingLoadOutcome::Missing;
            }
            Err(err) => {
                return TimingLoadOutcome::Invalidated {
                    reason: format!("unreadable timing store: {err}"),
                };
            }
        };
        if raw.len() < 8 || &raw[0..4] != TIMING_STORE_MAGIC {
            return TimingLoadOutcome::Invalidated {
                reason: "timing store magic header mismatch".to_owned(),
            };
        }
        let ver = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        if ver != TIMING_STORE_SCHEMA_VERSION {
            return TimingLoadOutcome::Invalidated {
                reason: format!("timing store version {ver} != {TIMING_STORE_SCHEMA_VERSION}"),
            };
        }
        let decompressed = match zstd::stream::decode_all(&raw[8..]) {
            Ok(b) => b,
            Err(err) => {
                return TimingLoadOutcome::Invalidated {
                    reason: format!("zstd decompression failed: {err}"),
                };
            }
        };
        match postcard::from_bytes::<TimingStore>(&decompressed) {
            Ok(store) if store.schema_version == TIMING_STORE_SCHEMA_VERSION => {
                TimingLoadOutcome::Loaded(store)
            }
            Ok(_) => TimingLoadOutcome::Invalidated {
                reason: "inner timing store schema mismatch".to_owned(),
            },
            Err(err) => TimingLoadOutcome::Invalidated {
                reason: format!("postcard deserialisation failed: {err}"),
            },
        }
    }
}
