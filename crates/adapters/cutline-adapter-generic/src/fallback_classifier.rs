use cutline_core::graph_ir::SafetyTrigger;
use cutline_core::identifiers::{PackageId, RepoRelPath};

/// Classifies files from unadapted languages or build configs into safe fail-closed triggers.
pub fn classify_unadapted_file(path: &RepoRelPath, package: &PackageId) -> Vec<SafetyTrigger> {
    let ext = path.extension().unwrap_or("");
    let file_name = path.file_name().unwrap_or("");

    // Known non-runtime documentation/visual assets do not require test execution.
    if matches!(
        ext,
        "md" | "txt" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "ico" | "pdf"
    ) && !path.as_str().contains("test")
        && !path.as_str().contains("fixture")
    {
        return Vec::new();
    }

    // Build/infrastructure/container/schema files widen globally fail-closed.
    if matches!(
        file_name,
        "Dockerfile"
            | "docker-compose.yml"
            | "docker-compose.yaml"
            | "Makefile"
            | "CMakeLists.txt"
            | "justfile"
    ) || matches!(ext, "proto" | "sql" | "graphql" | "gql")
    {
        return vec![SafetyTrigger::GlobalInvalidation {
            reason: format!("unadapted infrastructure/schema file modified: {path}"),
        }];
    }

    // Any other unadapted source or fixture file (C++, Dart, Python, Go, YAML, JSON, etc.)
    // fails closed to its enclosing package (or global if at root).
    if package.as_str() == "repo-root" {
        vec![SafetyTrigger::GlobalInvalidation {
            reason: format!("unadapted file modified at repository scope: {path}"),
        }]
    } else {
        vec![SafetyTrigger::PackageInvalidation {
            package: package.clone(),
            reason: format!("unadapted language/asset file modified: {path}"),
        }]
    }
}
