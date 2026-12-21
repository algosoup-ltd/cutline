use crate::cutline_config::CutlineConfig;
use crate::graph_ir::{FileFragment, TestUnit};
use crate::identifiers::{PackageId, RepoRelPath};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use thiserror::Error;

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

    /// Builds runner commands for either a selected subset or a full fallback run (`run_all = true`).
    /// Implementations must respect `config.max_cli_arg_bytes` and coalescing thresholds.
    fn build_run_command(
        &self,
        workspace: &AdapterMatch,
        selected_tests: &[TestUnit],
        all_workspace_tests: &[TestUnit],
        run_all: bool,
        config: &CutlineConfig,
    ) -> Result<Vec<ExecSpec>, AdapterError>;
}
