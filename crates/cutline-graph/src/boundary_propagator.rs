use cutline_core::graph_ir::{FileFragment, SafetyTrigger};
use cutline_core::identifiers::{PackageId, RepoRelPath};
use cutline_core::selection_plan::FallbackReason;
use std::collections::BTreeSet;

/// Outcome of evaluating adapter safety triggers and cross-language boundaries on changed fragments.
#[derive(Debug, Default)]
pub struct BoundaryOutcome {
    pub full_fallback_reasons: Vec<FallbackReason>,
    pub fallback_packages: BTreeSet<PackageId>,
    pub package_fallback_reasons: Vec<FallbackReason>,
    pub extra_tainted_files: BTreeSet<RepoRelPath>,
    pub extra_tainted_directories: BTreeSet<RepoRelPath>,
}

/// Evaluates `SafetyTrigger`s emitted by adapters as well as cross-language shared schema files
/// (OpenAPI, protobuf, GraphQL, SQL schemas) to propagate impact fail-closed across language seams.
pub fn evaluate_boundaries(
    changed_fragments: &[&FileFragment],
    all_packages: &[PackageId],
) -> BoundaryOutcome {
    let mut outcome = BoundaryOutcome::default();

    for fragment in changed_fragments {
        if fragment.parse_degraded {
            if fragment.is_test_file {
                // A syntax/grammar quirk inside a leaf test file cannot affect unrelated packages;
                // fail closed to that test file (and its package directory in Go).
                if fragment.language == "go" {
                    let dir = fragment
                        .path
                        .parent_dir()
                        .unwrap_or_else(RepoRelPath::repo_root_marker);
                    outcome.extra_tainted_directories.insert(dir);
                } else {
                    outcome.extra_tainted_files.insert(fragment.path.clone());
                }
            } else if fragment.parse_error_in_imports {
                // When import/export declarations themselves failed to parse, we cannot trust
                // dependency edges -> fail closed to PackageFallback.
                outcome.fallback_packages.insert(fragment.package.clone());
                outcome
                    .package_fallback_reasons
                    .push(FallbackReason::ParseDegraded {
                        path: fragment.path.clone(),
                    });
            } else {
                // Top-level imports parsed cleanly; isolated body-level syntax quirk stays safely
                // fail-closed at WholeFile taint (selecting every caller/importer of this file).
                outcome.extra_tainted_files.insert(fragment.path.clone());
            }
        }

        for trigger in &fragment.safety_triggers {
            match trigger {
                SafetyTrigger::GlobalInvalidation { reason } => {
                    outcome
                        .full_fallback_reasons
                        .push(FallbackReason::AdapterTrigger {
                            package: None,
                            detail: format!("{}: {reason}", fragment.path),
                        });
                }
                SafetyTrigger::PackageInvalidation { package, reason } => {
                    outcome.fallback_packages.insert(package.clone());
                    outcome
                        .package_fallback_reasons
                        .push(FallbackReason::AdapterTrigger {
                            package: Some(package.clone()),
                            detail: format!("{}: {reason}", fragment.path),
                        });
                }
                SafetyTrigger::FileInvalidation { path, .. } => {
                    outcome.extra_tainted_files.insert(path.clone());
                }
                SafetyTrigger::DirectoryInvalidation { directory, .. } => {
                    outcome.extra_tainted_directories.insert(directory.clone());
                }
                SafetyTrigger::CrossLanguageBoundary {
                    boundary,
                    target_packages,
                } => {
                    let targets: Vec<PackageId> = if target_packages.is_empty() {
                        all_packages.to_vec()
                    } else {
                        target_packages.clone()
                    };
                    for pkg in targets {
                        outcome.fallback_packages.insert(pkg.clone());
                        outcome
                            .package_fallback_reasons
                            .push(FallbackReason::AdapterTrigger {
                                package: Some(pkg),
                                detail: format!(
                                    "cross-language boundary '{boundary}' touched by {}",
                                    fragment.path
                                ),
                            });
                    }
                }
            }
        }

        if is_cross_language_schema(&fragment.path) {
            for pkg in all_packages {
                outcome.fallback_packages.insert(pkg.clone());
            }
            outcome
                .package_fallback_reasons
                .push(FallbackReason::AdapterTrigger {
                    package: None,
                    detail: format!("shared schema file changed: {}", fragment.path),
                });
        }
    }

    outcome
}

fn is_cross_language_schema(path: &RepoRelPath) -> bool {
    let ext = path.extension().unwrap_or("");
    let name = path.file_name().unwrap_or("");
    if matches!(ext, "proto" | "graphql" | "gql" | "fbs" | "thrift") {
        return true;
    }
    // Documentation-only rendered OpenAPI specs (e.g. `docs/redoc/.../openapi.json`) are not
    // cross-language codegen inputs, whereas root/spec OpenAPI schemas remain fail-closed.
    let in_docs_dir = path.as_str().starts_with("docs/") || path.as_str().contains("/docs/");
    !in_docs_dir && name.contains("openapi") && matches!(ext, "json" | "yaml" | "yml")
}
