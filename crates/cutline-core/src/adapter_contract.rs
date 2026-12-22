use crate::cutline_config::CutlineConfig;
use crate::graph_ir::{FileFragment, TestUnit};
use crate::identifiers::{PackageId, RepoRelPath};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use thiserror::Error;

/// Options controlling adapter test-runner command generation.
///
/// INVARIANT: Any file present in `no_coalesce_files` (e.g. a boulder file split across multiple
/// shards by `cutline shard` Level 2) MUST emit exact per-test runner filters instead of
/// coalescing back to whole-file or whole-package execution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandBuildOptions {
    pub run_all: bool,
    pub no_coalesce_files: BTreeSet<RepoRelPath>,
    /// When true (e.g. multi-shard execution), adapters must never escalate subsets to
    /// whole-package, whole-crate, or whole-suite commands that would duplicate sibling shards.
    pub disable_coalescing: bool,
}

impl CommandBuildOptions {
    pub fn full_suite() -> Self {
        Self {
            run_all: true,
            no_coalesce_files: BTreeSet::new(),
            disable_coalescing: false,
        }
    }

    pub fn subset() -> Self {
        Self::default()
    }

    pub fn for_shard(
        split_boulder_files: impl IntoIterator<Item = RepoRelPath>,
        multi_shard: bool,
    ) -> Self {
        Self {
            run_all: false,
            no_coalesce_files: split_boulder_files.into_iter().collect(),
            disable_coalescing: multi_shard,
        }
    }

    pub fn with_no_coalesce(files: impl IntoIterator<Item = RepoRelPath>) -> Self {
        Self {
            run_all: false,
            no_coalesce_files: files.into_iter().collect(),
            disable_coalescing: true,
        }
    }
}

/// Error returned by a language adapter during detection, extraction, or command construction.
#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("I/O error in adapter '{adapter}': {message}")]
    Io { adapter: String, message: String },
    #[error("configuration parse error in adapter '{adapter}': {message}")]
    Config { adapter: String, message: String },
    #[error("command build error in adapter '{adapter}': {message}")]
    CommandBuild { adapter: String, message: String },
}

/// A detected workspace, crate, or test project handled by one language adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdapterMatch {
    pub adapter_id: String,
    pub workspace_root: RepoRelPath,
    pub package_id: PackageId,
    pub runner: String,
    pub metadata: BTreeMap<String, String>,
}

/// Concrete shell-free command specification produced by an adapter for `--exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecSpec {
    pub adapter_id: String,
    pub package_id: PackageId,
    pub working_dir: RepoRelPath,
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub selected_test_count: usize,
    pub coalesced_to_files: bool,
}

/// Narrow plug-in contract isolating all language syntax, import resolution, and runner flags
/// from Cutline's language-agnostic acceleration modules (`tia`, `shard`, `filter`, `matrix`).
pub trait LanguageAdapter: Send + Sync {
    /// Stable adapter identifier (`"rust"`, `"ts"`, `"generic"`).
    fn id(&self) -> &'static str;

    /// Detects all runnable packages/workspaces in `repo_root` owned by this adapter.
    fn detect(&self, repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError>;

    /// Returns true if this adapter owns parsing for `path` (based on extension/filename).
    fn owns_file(&self, path: &RepoRelPath) -> bool;

    /// Extracts a language-agnostic `FileFragment` from raw in-memory `source` bytes.
    /// Takes bytes directly so `cutline tia` can analyse `base` and `head` git blobs without
    /// mutating the working tree.
    fn extract_fragment(
        &self,
        repo_root: &Path,
        workspace: &AdapterMatch,
        path: &RepoRelPath,
        source: &[u8],
    ) -> Result<FileFragment, AdapterError>;

    /// Builds runner commands for either a selected subset or a full fallback run (`options.run_all`).
    /// Implementations must respect `config.max_cli_arg_bytes`, coalescing thresholds, and
    /// `options.no_coalesce_files` (chunking into multiple commands instead of coalescing).
    fn build_run_command(
        &self,
        workspace: &AdapterMatch,
        selected_tests: &[TestUnit],
        all_workspace_tests: &[TestUnit],
        options: &CommandBuildOptions,
        config: &CutlineConfig,
    ) -> Result<Vec<ExecSpec>, AdapterError>;
}
