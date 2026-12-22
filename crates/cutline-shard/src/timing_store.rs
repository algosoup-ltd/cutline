use cutline_core::graph_ir::TestUnit;
use cutline_core::timing_report::TimingRecord;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use thiserror::Error;

pub const TIMING_STORE_MAGIC: &[u8; 4] = b"CTTM";
pub const TIMING_STORE_SCHEMA_VERSION: u32 = 2;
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

/// Source tier used to estimate a test's execution duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimingSource {
    Exact,
    FileMedian,
    DirectoryMedian,
    GlobalP75,
    ColdDefault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingEstimate {
    pub duration_ms: u64,
    pub source: TimingSource,
}

/// Exponentially weighted moving average (EWMA) execution telemetry for one test.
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
    #[serde(default)]
    pub file_medians: BTreeMap<String, u64>,
    #[serde(default)]
    pub dir_medians: BTreeMap<String, u64>,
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
            file_medians: BTreeMap::new(),
            dir_medians: BTreeMap::new(),
        }
    }

    /// Updates EWMA durations, failure history, and file/directory fallback medians from
    /// normalised JUnit / CTRF / Go JSON records.
    pub fn ingest(&mut self, records: &[TimingRecord]) {
        self.schema_version = TIMING_STORE_SCHEMA_VERSION;
        let mut by_file_samples: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let mut by_dir_samples: BTreeMap<String, Vec<u64>> = BTreeMap::new();

        for rec in records {
            let duration = rec.duration_ms.max(1);
            let mut keys = vec![rec.test_name.clone()];
            if let Some(ref cls) = rec.classname {
                keys.push(format!("{cls}::{}", rec.test_name));
                keys.push(format!("{cls} > {}", rec.test_name));
                by_file_samples
                    .entry(cls.clone())
                    .or_default()
                    .push(duration);
                if let Some((dir, _)) = cls.rsplit_once('/')
                    && !dir.is_empty()
                {
                    by_dir_samples
                        .entry(dir.to_owned())
                        .or_default()
                        .push(duration);
                }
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

        for (file, mut vals) in by_file_samples {
            vals.sort_unstable();
            let med = vals[vals.len() / 2].max(1);
            self.file_medians
                .entry(file)
                .and_modify(|prev| {
                    *prev = ((*prev as f64 * 0.7) + (med as f64 * 0.3)).round() as u64;
                })
                .or_insert(med);
        }
        for (dir, mut vals) in by_dir_samples {
            vals.sort_unstable();
            let med = vals[vals.len() / 2].max(1);
            self.dir_medians
                .entry(dir)
                .and_modify(|prev| {
                    *prev = ((*prev as f64 * 0.7) + (med as f64 * 0.3)).round() as u64;
                })
                .or_insert(med);
        }
    }

    /// Computes p75 fallback duration so unseen/new tests receive a realistic conservative estimate
    /// rather than 0ms (which would stack brand-new slow tests onto Shard 1).
    pub fn p75_duration_ms(&self) -> Option<u64> {
        if self.entries.is_empty() {
            return None;
        }
        let mut vals: Vec<u64> = self.entries.values().map(|e| e.ewma_ms.max(1)).collect();
        vals.sort_unstable();
        let idx = ((vals.len() - 1) * 3) / 4;
        Some(vals[idx])
    }

    /// Hierarchical duration lookup:
    /// 1. Exact per-test key (`test.id`, `file::symbol`, `file > symbol`, `file::filter_token`, bare token/symbol)
    /// 2. Same-file median (`file_medians`)
    /// 3. Same-directory median (`dir_medians`)
    /// 4. Global store `p75`
    /// 5. Cold default (`1000 ms`)
    pub fn estimate_test(&self, test: &TestUnit, global_p75: Option<u64>) -> TimingEstimate {
        if let Some(entry) = self.entries.get(test.id.as_str()) {
            return TimingEstimate {
                duration_ms: entry.ewma_ms.max(1),
                source: TimingSource::Exact,
            };
        }
        if let Some(ref sym) = test.symbol_name {
            let file_sym = format!("{}::{sym}", test.file.as_str());
            if let Some(entry) = self.entries.get(&file_sym) {
                return TimingEstimate {
                    duration_ms: entry.ewma_ms.max(1),
                    source: TimingSource::Exact,
                };
            }
            let file_gt = format!("{} > {sym}", test.file.as_str());
            if let Some(entry) = self.entries.get(&file_gt) {
                return TimingEstimate {
                    duration_ms: entry.ewma_ms.max(1),
                    source: TimingSource::Exact,
                };
            }
        }
        let file_tok = format!("{}::{}", test.file.as_str(), test.filter_token);
        if let Some(entry) = self.entries.get(&file_tok) {
            return TimingEstimate {
                duration_ms: entry.ewma_ms.max(1),
                source: TimingSource::Exact,
            };
        }
        if let Some(entry) = self.entries.get(test.filter_token.as_str()) {
            return TimingEstimate {
                duration_ms: entry.ewma_ms.max(1),
                source: TimingSource::Exact,
            };
        }
        if let Some(ref sym) = test.symbol_name
            && let Some(entry) = self.entries.get(sym.as_str())
        {
            return TimingEstimate {
                duration_ms: entry.ewma_ms.max(1),
                source: TimingSource::Exact,
            };
        }
        if let Some(&med) = self.file_medians.get(test.file.as_str()) {
            return TimingEstimate {
                duration_ms: med.max(1),
                source: TimingSource::FileMedian,
            };
        }
        if let Some(parent) = test.file.parent_dir()
            && let Some(&med) = self.dir_medians.get(parent.as_str())
        {
            return TimingEstimate {
                duration_ms: med.max(1),
                source: TimingSource::DirectoryMedian,
            };
        }
        if let Some(p75) = global_p75 {
            return TimingEstimate {
                duration_ms: p75.max(1),
                source: TimingSource::GlobalP75,
            };
        }
        TimingEstimate {
            duration_ms: DEFAULT_COLD_TEST_MS,
            source: TimingSource::ColdDefault,
        }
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

        let parent_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let unique_name = format!(
            ".{}.{}.{}.tmp",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("timings"),
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let tmp = parent_dir.join(unique_name);
        let mut f = fs::File::create(&tmp).map_err(|source| TimingStoreError::WriteFailed {
            path: tmp.display().to_string(),
            source,
        })?;
        if let Err(source) = f.write_all(&bytes).and_then(|()| f.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(TimingStoreError::WriteFailed {
                path: tmp.display().to_string(),
                source,
            });
        }
        drop(f);
        if let Err(source) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(TimingStoreError::WriteFailed {
                path: path.display().to_string(),
                source,
            });
        }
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
        if ver != TIMING_STORE_SCHEMA_VERSION && ver != 1 {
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
        if ver == 1 {
            #[derive(Deserialize)]
            struct TimingStoreV1 {
                schema_version: u32,
                entries: BTreeMap<String, TimingEntry>,
            }
            return match postcard::from_bytes::<TimingStoreV1>(&decompressed) {
                Ok(v1) if v1.schema_version == 1 => TimingLoadOutcome::Loaded(TimingStore {
                    schema_version: TIMING_STORE_SCHEMA_VERSION,
                    entries: v1.entries,
                    file_medians: BTreeMap::new(),
                    dir_medians: BTreeMap::new(),
                }),
                Ok(_) => TimingLoadOutcome::Invalidated {
                    reason: "inner v1 timing store schema mismatch".to_owned(),
                },
                Err(err) => TimingLoadOutcome::Invalidated {
                    reason: format!("v1 postcard deserialisation failed: {err}"),
                },
            };
        }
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
