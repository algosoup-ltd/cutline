use cutline_core::adapter_contract::AdapterMatch;
use cutline_core::graph_ir::SafetyTrigger;
use cutline_core::identifiers::RepoRelPath;

/// Evaluates Go fail-closed safety triggers:
/// - `go.mod`, `go.sum`, `go.work`, `go.work.sum` -> `GlobalInvalidation`
/// - `func init(`, `func TestMain(`, `//go:embed`, `//go:generate`, `import "C"` (cgo) ->
///   `DirectoryInvalidation` for the enclosing Go package directory (which taints all files in
///   the package and propagates to importers including blank `_` imports).
pub fn evaluate_go_safety_triggers(
    _workspace: &AdapterMatch,
    path: &RepoRelPath,
    source: &[u8],
) -> Vec<SafetyTrigger> {
    let mut triggers = Vec::new();
    let name = path.file_name().unwrap_or("");

    if matches!(name, "go.mod" | "go.sum" | "go.work" | "go.work.sum") {
        triggers.push(SafetyTrigger::GlobalInvalidation {
            reason: format!("Go module manifest/lockfile changed ({name})"),
        });
        return triggers;
    }

    if path.extension() == Some("go")
        && let Ok(text) = std::str::from_utf8(source)
    {
        let pkg_dir = path
            .parent_dir()
            .unwrap_or_else(RepoRelPath::repo_root_marker);
        for (needle, label) in [
            ("func init(", "Go init() side-effect function"),
            ("func TestMain(", "Go TestMain suite harness"),
            ("//go:embed", "Go embedded static asset directive"),
            ("//go:generate", "Go codegen directive"),
            ("import \"C\"", "Go cgo FFI boundary"),
        ] {
            if text.contains(needle) {
                triggers.push(SafetyTrigger::DirectoryInvalidation {
                    directory: pkg_dir.clone(),
                    reason: format!("{label} in {path}"),
                });
                break;
            }
        }
    }

    triggers
}
