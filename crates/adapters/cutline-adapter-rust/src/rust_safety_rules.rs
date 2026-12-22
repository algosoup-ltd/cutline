use cutline_core::adapter_contract::AdapterMatch;
use cutline_core::graph_ir::SafetyTrigger;
use cutline_core::identifiers::RepoRelPath;

/// Evaluates Rust-specific fail-closed triggers (`build.rs`, proc-macro crates, `Cargo.toml`).
pub fn evaluate_rust_safety_triggers(
    workspace: &AdapterMatch,
    path: &RepoRelPath,
) -> Vec<SafetyTrigger> {
    let mut triggers = Vec::new();
    let file_name = path.file_name().unwrap_or("");

    if file_name == "build.rs" {
        triggers.push(SafetyTrigger::PackageInvalidation {
            package: workspace.package_id.clone(),
            reason: "Cargo build script (build.rs) modified".to_owned(),
        });
    }

    if file_name == "Cargo.toml" {
        if path.as_str() == "Cargo.toml" {
            triggers.push(SafetyTrigger::GlobalInvalidation {
                reason: "root workspace Cargo.toml modified".to_owned(),
            });
        } else {
            triggers.push(SafetyTrigger::PackageInvalidation {
                package: workspace.package_id.clone(),
                reason: "crate Cargo.toml manifest modified".to_owned(),
            });
        }
    }

    if workspace
        .metadata
        .get("proc_macro")
        .is_some_and(|v| v == "true")
    {
        triggers.push(SafetyTrigger::GlobalInvalidation {
            reason: format!(
                "proc-macro crate '{}' modified; macro expansion impact is global",
                workspace.package_id
            ),
        });
    }

    if let Some(boundary) = workspace.metadata.get("ffi_boundary") {
        triggers.push(SafetyTrigger::CrossLanguageBoundary {
            boundary: boundary.clone(),
            target_packages: Vec::new(),
        });
    }

    triggers
}
