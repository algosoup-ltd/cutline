use cutline_core::cutline_config::CutlineConfig;
use cutline_core::identifiers::RepoRelPath;
use cutline_core::selection_plan::FallbackReason;
use globset::{Glob, GlobSet, GlobSetBuilder};

/// Evaluates global fail-closed rules and explicitly ignored non-code root paths.
pub struct FailClosedGuard {
    custom_global: GlobSet,
    custom_ignore: GlobSet,
}

impl FailClosedGuard {
    pub fn from_config(config: &CutlineConfig) -> Self {
        Self {
            custom_global: build_globset(&config.global_fail_closed_globs),
            custom_ignore: build_globset(&config.ignore_globs),
        }
    }

    /// Returns true if a path is explicitly ignored via `cutline.toml` or is a root-only
    /// human documentation / repo meta file that cannot alter runtime test behaviour.
    pub fn is_non_runtime_doc(&self, path: &RepoRelPath) -> bool {
        let s = path.as_str();
        if self.custom_ignore.is_match(s) {
            return true;
        }
        matches!(
            s,
            "README.md"
                | "LICENSE"
                | "LICENSE.md"
                | "CHANGELOG.md"
                | "CONTRIBUTING.md"
                | "CODE_OF_CONDUCT.md"
                | ".gitignore"
                | ".gitattributes"
                | ".editorconfig"
        ) || s.starts_with("docs/") && s.ends_with(".md")
    }

    /// Checks whether editing `path` forces a full-suite fail-closed fallback.
    pub fn check_global_trigger(&self, path: &RepoRelPath) -> Option<FallbackReason> {
        let s = path.as_str();
        let file_name = path.file_name().unwrap_or("");

        if self.custom_global.is_match(s) {
            return Some(FallbackReason::GlobalConfigChanged { path: path.clone() });
        }

        if s.starts_with(".github/workflows/") || s.starts_with(".github/actions/") {
            return Some(FallbackReason::WorkflowChanged { path: path.clone() });
        }

        if matches!(
            file_name,
            "Cargo.lock"
                | "pnpm-lock.yaml"
                | "package-lock.json"
                | "yarn.lock"
                | "poetry.lock"
                | "uv.lock"
                | "go.sum"
        ) {
            return Some(FallbackReason::LockfileChanged { path: path.clone() });
        }

        if s.contains("/migrations/") || s.starts_with("migrations/") {
            return Some(FallbackReason::MigrationChanged { path: path.clone() });
        }

        if file_name == "cutline.toml" {
            return Some(FallbackReason::GlobalConfigChanged { path: path.clone() });
        }

        None
    }
}

fn build_globset(patterns: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        if let Ok(glob) = Glob::new(pat) {
            builder.add(glob);
        }
    }
    builder.build().unwrap_or_else(|_| GlobSet::empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catches_lockfiles_workflows_and_migrations() {
        let guard = FailClosedGuard::from_config(&CutlineConfig::default());
        assert!(matches!(
            guard.check_global_trigger(&RepoRelPath::parse("Cargo.lock").unwrap()),
            Some(FallbackReason::LockfileChanged { .. })
        ));
        assert!(matches!(
            guard.check_global_trigger(&RepoRelPath::parse(".github/workflows/ci.yml").unwrap()),
            Some(FallbackReason::WorkflowChanged { .. })
        ));
        assert!(matches!(
            guard.check_global_trigger(
                &RepoRelPath::parse("server/src/migrations/001.sql").unwrap()
            ),
            Some(FallbackReason::MigrationChanged { .. })
        ));
        assert!(guard.is_non_runtime_doc(&RepoRelPath::parse("README.md").unwrap()));
        assert!(
            !guard.is_non_runtime_doc(&RepoRelPath::parse("server/test/fixture.json").unwrap())
        );
    }
}
