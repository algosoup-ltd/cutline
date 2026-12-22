use crate::cutline_config::CutlineConfig;
use crate::graph_ir::{FileFragment, TestUnit, WorkspacePackageDeps};
use crate::identifiers::{PackageId, RepoRelPath};
use crate::optimise_plan::ProbeInjectionPoint;
use crate::scope_plan::ScopeTarget;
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

/// Outcome of comparing `base` vs `head` lockfile bytes inside a language adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockfileDiffOutcome {
    /// Exact external/workspace package names whose resolved version/graph changed (normalised lowercase).
    /// Set `includes_reverse_closure = true` ONLY when the lockfile parser walked transitive
    /// reverse dependencies inside the lockfile up to top-level/workspace dependents (e.g. `Cargo.lock`,
    /// `uv.lock`); when `false`, EVERY changed name must match a known workspace consumer or the
    /// graph engine fails closed.
    ChangedDeps {
        deps: BTreeSet<String>,
        includes_reverse_closure: bool,
    },
    /// Lockfile bytes differed only in non-dependency metadata/formatting.
    NoSemanticChange,
    /// Lockfile format unsupported, unparseable, or globally invalidating — caller must fail closed.
    FailClosed { reason: String },
}

/// Narrow plug-in contract isolating all language syntax, import resolution, and runner flags
/// from Cutline's language-agnostic acceleration modules (`graph`, `tia`, `scope`, `shard`, `matrix`).
pub trait LanguageAdapter: Send + Sync {
    /// Stable adapter identifier (`"rust"`, `"ts"`, `"generic"`).
    fn id(&self) -> &'static str;

    /// Detects all runnable packages/workspaces in `repo_root` owned by this adapter.
    fn detect(&self, repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError>;

    /// Returns true if this adapter owns parsing for `path` (based on extension/filename).
    fn owns_file(&self, path: &RepoRelPath) -> bool;

    /// Extracts a language-agnostic `FileFragment` from raw in-memory `source` bytes.
    /// Takes bytes directly so `cutline-graph` can analyse `base` and `head` git blobs without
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

    /// Extracts intra-repo workspace dependencies and direct external manifest dependencies for
    /// each workspace owned by this adapter (powers both `cutline scope` and lockfile dep-diff scoping).
    fn extract_workspace_deps(
        &self,
        _repo_root: &Path,
        _workspaces: &[AdapterMatch],
    ) -> Result<Vec<WorkspacePackageDeps>, AdapterError> {
        Ok(Vec::new())
    }

    /// Computes external package names modified between `base_bytes` and `head_bytes` for a
    /// lockfile owned by this ecosystem. Defaults to `FailClosed` so unimplemented lockfiles stay safe.
    fn diff_lockfile(
        &self,
        _path: &RepoRelPath,
        _base_bytes: Option<&[u8]>,
        _head_bytes: Option<&[u8]>,
    ) -> LockfileDiffOutcome {
        LockfileDiffOutcome::FailClosed {
            reason: "adapter does not implement lockfile diffing".to_owned(),
        }
    }

    /// Builds native build, lint, and typecheck commands for `cutline scope --exec`.
    /// When `run_all` is true (e.g. `ScopeMode::FullFallback`), implementations MUST emit
    /// whole-workspace commands even when `changed_files` and `affected_files` are empty.
    fn build_scope_commands(
        &self,
        _workspace: &AdapterMatch,
        _target: ScopeTarget,
        _changed_files: &[RepoRelPath],
        _affected_files: &[RepoRelPath],
        _run_all: bool,
        _config: &CutlineConfig,
    ) -> Result<Vec<ExecSpec>, AdapterError> {
        Ok(Vec::new())
    }

    /// Returns syntax-valid runtime fault injection points inside a non-test source file for
    /// `cutline optimise calibrate --probe`. Uses each adapter's own Tree-sitter grammar so core
    /// crates stay 100% grammar-free. Defaults to empty when unsupported.
    fn probe_injection_points(
        &self,
        _path: &RepoRelPath,
        _source: &[u8],
    ) -> Vec<ProbeInjectionPoint> {
        Vec::new()
    }
}

/// Coalesces sibling `cargo check -p <crate> ...` / `cargo clippy -p <crate> ...` specs sharing
/// the same `(working_dir, subcommand, tail_args, env)` into a single batched `cargo` invocation
/// (`cargo check -p c1 -p c2 ... --all-targets`), eliminating N× serial Cargo startup/metadata
/// overhead in multi-crate Rust workspaces while keeping all other specs untouched.
pub fn coalesce_scope_specs(specs: Vec<ExecSpec>) -> Vec<ExecSpec> {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct CargoGroupKey {
        working_dir: String,
        subcommand: String,
        tail: Vec<String>,
        env: BTreeMap<String, String>,
    }

    let mut out: Vec<ExecSpec> = Vec::with_capacity(specs.len());
    let mut cargo_groups: BTreeMap<CargoGroupKey, usize> = BTreeMap::new();

    for spec in specs {
        if spec.adapter_id == "rust"
            && spec.program == "cargo"
            && spec.args.len() >= 3
            && matches!(spec.args[0].as_str(), "check" | "clippy")
            && spec.args[1] == "-p"
        {
            let subcommand = spec.args[0].clone();
            let crate_name = spec.args[2].clone();
            let tail = spec.args[3..].to_vec();
            let key = CargoGroupKey {
                working_dir: spec.working_dir.as_str().to_owned(),
                subcommand,
                tail: tail.clone(),
                env: spec.env.clone(),
            };
            if let Some(&idx) = cargo_groups.get(&key) {
                let existing = &mut out[idx];
                let insert_at = existing.args.len().saturating_sub(tail.len());
                existing.args.insert(insert_at, crate_name);
                existing.args.insert(insert_at, "-p".to_owned());
                continue;
            }
            let idx = out.len();
            cargo_groups.insert(key, idx);
            out.push(spec);
        } else {
            out.push(spec);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guarded invariant: sibling Rust `cargo check -p` scope commands sharing a workspace root
    /// coalesce into a single batched `cargo check -p c1 -p c2 --all-targets` command so N crates
    /// never pay N× serial Cargo startup/metadata resolution overhead.
    #[test]
    fn coalesces_sibling_cargo_scope_specs_into_one_invocation() {
        let mk = |pkg: &str| ExecSpec {
            adapter_id: "rust".to_owned(),
            package_id: PackageId::new(pkg),
            working_dir: RepoRelPath::repo_root_marker(),
            program: "cargo".to_owned(),
            args: vec![
                "check".to_owned(),
                "-p".to_owned(),
                pkg.to_owned(),
                "--all-targets".to_owned(),
            ],
            env: BTreeMap::new(),
            selected_test_count: 0,
            coalesced_to_files: false,
        };
        let batched = coalesce_scope_specs(vec![mk("crate-a"), mk("crate-b"), mk("crate-c")]);
        assert_eq!(batched.len(), 1);
        assert_eq!(
            batched[0].args,
            vec![
                "check",
                "-p",
                "crate-a",
                "-p",
                "crate-b",
                "-p",
                "crate-c",
                "--all-targets"
            ]
        );
    }
}
