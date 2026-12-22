use crate::adapter_contract::AdapterMatch;
use crate::graph_ir::{FileFragment, WorkspacePackageDeps};
use crate::identifiers::{RepoRelPath, TestId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use thiserror::Error;

pub const SNAPSHOT_MAGIC: &[u8; 4] = b"CTLN";
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 3;
const ZSTD_COMPRESSION_LEVEL: i32 = 3;

#[derive(Debug, Error)]
pub enum SnapshotStoreError {
    #[error("failed writing snapshot to {path}: {source}")]
    WriteFailed {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed serialising snapshot: {0}")]
    SerialiseFailed(String),
    #[error("failed compressing snapshot: {0}")]
    CompressFailed(String),
}

/// Dynamic per-test line coverage span reserved for Gen 2 hybrid coverage (Issue #13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineCoverageSpan {
    pub start_line: u32,
    pub end_line: u32,
    pub test_ids: Vec<TestId>,
}

/// Optional dynamic coverage map cached alongside static AST fragments (`None` in Gen 1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageIndex {
    /// Git commit SHA the coverage report was collected against (used to prevent line-shift drift).
    #[serde(default)]
    pub coverage_rev: Option<String>,
    pub spans_by_file: BTreeMap<RepoRelPath, Vec<LineCoverageSpan>>,
}

/// Persistent graph state cached between runs (locally in `.cutline/graph.bin.zst` or via `actions/cache`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphSnapshot {
    pub schema_version: u32,
    pub git_rev: String,
    pub workspaces: Vec<AdapterMatch>,
    pub fragments: BTreeMap<RepoRelPath, FileFragment>,
    #[serde(default)]
    pub package_deps: Vec<WorkspacePackageDeps>,
    #[serde(default)]
    pub coverage_index: Option<CoverageIndex>,
}

/// Outcome of loading a cached snapshot. Corrupt or version-mismatched files never panic CI.
#[derive(Debug)]
pub enum CacheLoadOutcome {
    Loaded(GraphSnapshot),
    Missing,
    Invalidated { reason: String },
}

pub struct SnapshotStore;

impl SnapshotStore {
    /// Atomically serialises and zstd-compresses `snapshot` with a magic + version header.
    pub fn save(path: &Path, snapshot: &GraphSnapshot) -> Result<usize, SnapshotStoreError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| SnapshotStoreError::WriteFailed {
                path: parent.display().to_string(),
                source,
            })?;
        }

        let payload = postcard::to_allocvec(snapshot)
            .map_err(|err| SnapshotStoreError::SerialiseFailed(err.to_string()))?;
        let compressed = zstd::stream::encode_all(payload.as_slice(), ZSTD_COMPRESSION_LEVEL)
            .map_err(|err| SnapshotStoreError::CompressFailed(err.to_string()))?;

        let mut bytes = Vec::with_capacity(8 + compressed.len());
        bytes.extend_from_slice(SNAPSHOT_MAGIC);
        bytes.extend_from_slice(&SNAPSHOT_SCHEMA_VERSION.to_le_bytes());
        bytes.extend_from_slice(&compressed);

        let parent_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let unique_name = format!(
            ".{}.{}.{}.tmp",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("snapshot"),
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let tmp_path = parent_dir.join(unique_name);
        let mut file =
            fs::File::create(&tmp_path).map_err(|source| SnapshotStoreError::WriteFailed {
                path: tmp_path.display().to_string(),
                source,
            })?;
        if let Err(source) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
            let _ = fs::remove_file(&tmp_path);
            return Err(SnapshotStoreError::WriteFailed {
                path: tmp_path.display().to_string(),
                source,
            });
        }
        drop(file);
        if let Err(source) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(SnapshotStoreError::WriteFailed {
                path: path.display().to_string(),
                source,
            });
        }
        Ok(bytes.len())
    }

    /// Loads and validates a binary graph snapshot. Any corruption, truncation, or version
    /// mismatch returns `CacheLoadOutcome::Invalidated` so callers can rebuild or fail closed.
    pub fn load(path: &Path) -> CacheLoadOutcome {
        let raw = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return CacheLoadOutcome::Missing;
            }
            Err(err) => {
                return CacheLoadOutcome::Invalidated {
                    reason: format!("unreadable snapshot: {err}"),
                };
            }
        };

        if raw.len() < 8 {
            return CacheLoadOutcome::Invalidated {
                reason: "snapshot truncated (< 8 header bytes)".to_owned(),
            };
        }
        if &raw[0..4] != SNAPSHOT_MAGIC {
            return CacheLoadOutcome::Invalidated {
                reason: "snapshot magic header mismatch".to_owned(),
            };
        }

        let version = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        if version != SNAPSHOT_SCHEMA_VERSION {
            return CacheLoadOutcome::Invalidated {
                reason: format!(
                    "snapshot schema version {version} does not match expected {SNAPSHOT_SCHEMA_VERSION}"
                ),
            };
        }

        let decompressed = match zstd::stream::decode_all(&raw[8..]) {
            Ok(bytes) => bytes,
            Err(err) => {
                return CacheLoadOutcome::Invalidated {
                    reason: format!("zstd decompression failed: {err}"),
                };
            }
        };

        match postcard::from_bytes::<GraphSnapshot>(&decompressed) {
            Ok(snapshot) if snapshot.schema_version == SNAPSHOT_SCHEMA_VERSION => {
                CacheLoadOutcome::Loaded(snapshot)
            }
            Ok(snapshot) => CacheLoadOutcome::Invalidated {
                reason: format!(
                    "inner snapshot version {} mismatched header {}",
                    snapshot.schema_version, SNAPSHOT_SCHEMA_VERSION
                ),
            },
            Err(err) => CacheLoadOutcome::Invalidated {
                reason: format!("postcard deserialisation failed: {err}"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identifiers::ContentHash;
    use tempfile::tempdir;

    fn sample_snapshot() -> GraphSnapshot {
        GraphSnapshot {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            git_rev: "deadbeef".to_owned(),
            workspaces: Vec::new(),
            fragments: BTreeMap::from([(
                RepoRelPath::parse("src/lib.rs").unwrap(),
                FileFragment {
                    path: RepoRelPath::parse("src/lib.rs").unwrap(),
                    package: crate::identifiers::PackageId::new("root"),
                    language: "rust".to_owned(),
                    file_hash: ContentHash::hash_bytes(b"fn a() {}"),
                    top_level_hash: ContentHash::hash_bytes(b""),
                    is_test_file: false,
                    symbols: Vec::new(),
                    tests: Vec::new(),
                    imports: Vec::new(),
                    symbol_refs: Vec::new(),
                    safety_triggers: vec![
                        crate::graph_ir::SafetyTrigger::PackageInvalidation {
                            package: crate::identifiers::PackageId::new("root"),
                            reason: "build script".to_owned(),
                        },
                        crate::graph_ir::SafetyTrigger::DirectoryInvalidation {
                            directory: RepoRelPath::parse("tests").unwrap(),
                            reason: "conftest".to_owned(),
                        },
                    ],
                    parse_degraded: false,
                    parse_error_in_imports: false,
                },
            )]),
            package_deps: Vec::new(),
            coverage_index: None,
        }
    }

    #[test]
    fn round_trips_valid_snapshot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("graph.bin.zst");
        let original = sample_snapshot();
        let byte_len = SnapshotStore::save(&path, &original).unwrap();
        assert!(byte_len > 8);
        match SnapshotStore::load(&path) {
            CacheLoadOutcome::Loaded(loaded) => assert_eq!(loaded, original),
            other => panic!("expected Loaded, got {other:?}"),
        }
    }

    #[test]
    fn invalidates_corrupt_or_mismatched_snapshots_without_panicking() {
        let dir = tempdir().unwrap();

        let missing = dir.path().join("missing.bin.zst");
        assert!(matches!(
            SnapshotStore::load(&missing),
            CacheLoadOutcome::Missing
        ));

        let truncated = dir.path().join("truncated.bin.zst");
        fs::write(&truncated, b"CTLN").unwrap();
        assert!(matches!(
            SnapshotStore::load(&truncated),
            CacheLoadOutcome::Invalidated { .. }
        ));

        let bad_ver = dir.path().join("badver.bin.zst");
        let mut bytes = Vec::from(*SNAPSHOT_MAGIC);
        bytes.extend_from_slice(&999u32.to_le_bytes());
        bytes.extend_from_slice(b"garbage");
        fs::write(&bad_ver, bytes).unwrap();
        assert!(matches!(
            SnapshotStore::load(&bad_ver),
            CacheLoadOutcome::Invalidated { reason } if reason.contains("999")
        ));

        let corrupt_payload = dir.path().join("corrupt.bin.zst");
        let mut bytes = Vec::from(*SNAPSHOT_MAGIC);
        bytes.extend_from_slice(&SNAPSHOT_SCHEMA_VERSION.to_le_bytes());
        bytes.extend_from_slice(b"not-valid-zstd");
        fs::write(&corrupt_payload, bytes).unwrap();
        assert!(matches!(
            SnapshotStore::load(&corrupt_payload),
            CacheLoadOutcome::Invalidated { .. }
        ));
    }
}
