pub mod fallback_classifier;

use crate::fallback_classifier::classify_unadapted_file;
use cutline_core::adapter_contract::{
    AdapterError, AdapterMatch, CommandBuildOptions, ExecSpec, LanguageAdapter,
};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::{FileFragment, TestUnit};
use cutline_core::identifiers::{ContentHash, PackageId, RepoRelPath};
use std::collections::BTreeMap;
use std::path::Path;

/// Fail-closed fallback adapter ensuring unadapted file extensions inside polyglot repos
/// never silently skip tests.
pub struct GenericFallbackAdapter;

impl LanguageAdapter for GenericFallbackAdapter {
    fn id(&self) -> &'static str {
        "generic"
    }

    fn detect(&self, _repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError> {
        Ok(vec![AdapterMatch {
            adapter_id: self.id().to_owned(),
            workspace_root: RepoRelPath::repo_root_marker(),
            package_id: PackageId::new("repo-root"),
            runner: "none".to_owned(),
            metadata: BTreeMap::new(),
        }])
    }

    fn owns_file(&self, _path: &RepoRelPath) -> bool {
        true
    }

    fn extract_fragment(
        &self,
        _repo_root: &Path,
        workspace: &AdapterMatch,
        path: &RepoRelPath,
        source: &[u8],
    ) -> Result<FileFragment, AdapterError> {
        let digest = ContentHash::hash_bytes(source);
        Ok(FileFragment {
            path: path.clone(),
            package: workspace.package_id.clone(),
            language: path.extension().unwrap_or("unknown").to_owned(),
            file_hash: digest.clone(),
            top_level_hash: digest,
            is_test_file: false,
            symbols: Vec::new(),
            tests: Vec::new(),
            imports: Vec::new(),
            symbol_refs: Vec::new(),
            safety_triggers: classify_unadapted_file(path, &workspace.package_id),
            parse_degraded: false,
            parse_error_in_imports: false,
        })
    }

    fn build_run_command(
        &self,
        _workspace: &AdapterMatch,
        _selected_tests: &[TestUnit],
        _all_workspace_tests: &[TestUnit],
        _options: &CommandBuildOptions,
        _config: &CutlineConfig,
    ) -> Result<Vec<ExecSpec>, AdapterError> {
        Ok(Vec::new())
    }
}
