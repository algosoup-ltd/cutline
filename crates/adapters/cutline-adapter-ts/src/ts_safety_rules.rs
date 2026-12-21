use cutline_core::adapter_contract::AdapterMatch;
use cutline_core::graph_ir::SafetyTrigger;
use cutline_core::identifiers::RepoRelPath;

/// Evaluates TypeScript/JavaScript fail-closed triggers (configs, lockfiles, global setup, DI modules).
pub fn evaluate_ts_safety_triggers(
    workspace: &AdapterMatch,
    path: &RepoRelPath,
) -> Vec<SafetyTrigger> {
    let mut triggers = Vec::new();
    let file_name = path.file_name().unwrap_or("");
    let s = path.as_str();

    if matches!(
        file_name,
        "package.json" | "tsconfig.json" | "tsconfig.build.json" | "tsconfig.spec.json"
    ) || file_name.starts_with("vitest.config.")
        || file_name.starts_with("vite.config.")
        || file_name.starts_with("jest.config.")
        || file_name.starts_with("vitest.setup.")
        || file_name.starts_with("jest.setup.")
    {
        triggers.push(SafetyTrigger::PackageInvalidation {
            package: workspace.package_id.clone(),
            reason: format!("JS/TS workspace or runner config modified: {path}"),
        });
    }

    if let Some(setup_files) = workspace.metadata.get("setup_files") {
        let ws_prefix = if workspace.workspace_root.is_root_marker() {
            String::new()
        } else {
            format!("{}/", workspace.workspace_root.as_str())
        };
        let rel = path
            .as_str()
            .strip_prefix(&ws_prefix)
            .unwrap_or(path.as_str());
        if setup_files.split(';').any(|sf| !sf.is_empty() && sf == rel) {
            triggers.push(SafetyTrigger::PackageInvalidation {
                package: workspace.package_id.clone(),
                reason: format!("Vitest global setupFile modified: {path}"),
            });
        }
    }

    // NestJS DI container wiring (`*.module.ts`) can change runtime provider injection without
    // direct import changes in individual service specs.
    if file_name.ends_with(".module.ts") && !s.contains(".spec.") && !s.contains(".test.") {
        triggers.push(SafetyTrigger::PackageInvalidation {
            package: workspace.package_id.clone(),
            reason: format!("DI module wiring modified: {path}"),
        });
    }

    triggers
}
