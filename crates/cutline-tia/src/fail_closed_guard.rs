use cutline_core::cutline_config::CutlineConfig;
use cutline_core::identifiers::RepoRelPath;
use cutline_core::selection_plan::FallbackReason;
use globset::{Glob, GlobSet, GlobSetBuilder};

/// Evaluates global fail-closed rules, lockfile triggers, and non-runtime docs/meta paths.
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

    /// Returns true if a path is explicitly ignored via `cutline.toml` or is a non-runtime
    /// documentation/media/community-meta file that cannot alter test behaviour.
    ///
    /// INVARIANT: Any file under a test/fixture/snapshot/golden directory returns `false`
    /// so text/markdown/image test fixtures are never silently skipped.
    pub fn is_non_runtime_doc(&self, path: &RepoRelPath) -> bool {
        let s = path.as_str();
        if self.custom_ignore.is_match(s) {
            return true;
        }
        if matches!(
            s,
            "README.md"
                | "LICENSE"
                | "LICENSE.md"
                | "LICENSE.txt"
                | "CHANGELOG.md"
                | "CONTRIBUTING.md"
                | "CODE_OF_CONDUCT.md"
                | "SECURITY.md"
                | ".gitignore"
                | ".gitattributes"
                | ".editorconfig"
                | ".github/CODEOWNERS"
                | ".github/FUNDING.yml"
                | ".github/dependabot.yml"
                | ".github/dependabot.yaml"
        ) || s.starts_with(".github/ISSUE_TEMPLATE/")
            || s.starts_with(".github/PULL_REQUEST_TEMPLATE")
            || s.starts_with(".cutline/")
        {
            return true;
        }

        let lower = s.to_ascii_lowercase();
        let is_test_asset = lower.contains("test")
            || lower.contains("fixture")
            || lower.contains("snapshot")
            || lower.contains("golden")
            || lower.contains("__mocks__");
        if is_test_asset {
            return false;
        }

        let ext = path.extension().unwrap_or("");
        matches!(
            ext,
            "md" | "mdx" | "rst" | "txt" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "ico" | "pdf"
        )
    }

    /// Returns true when `path` is a recognised package-manager lockfile.
    /// Callers scope lockfiles under a subdirectory workspace to that workspace, while repo-root
    /// lockfiles fail closed globally.
    pub fn is_lockfile(&self, path: &RepoRelPath) -> bool {
        matches!(
            path.file_name().unwrap_or(""),
            "Cargo.lock"
                | "pnpm-lock.yaml"
                | "package-lock.json"
                | "yarn.lock"
                | "poetry.lock"
                | "uv.lock"
                | "go.sum"
        )
    }

    /// Checks whether editing `path` forces an unconditional repo-wide fail-closed fallback.
    pub fn check_global_trigger(&self, path: &RepoRelPath) -> Option<FallbackReason> {
        let s = path.as_str();
        let file_name = path.file_name().unwrap_or("");

        if self.custom_global.is_match(s) {
            return Some(FallbackReason::GlobalConfigChanged { path: path.clone() });
        }

        if s.starts_with(".github/workflows/") || s.starts_with(".github/actions/") {
            return Some(FallbackReason::WorkflowChanged { path: path.clone() });
        }

        // Repo-root lockfiles affect the whole workspace graph; nested workspace lockfiles are
        // scoped to their enclosing workspace by the caller.
        if self.is_lockfile(path) && !s.contains('/') {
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
    fn catches_global_triggers_and_scopes_nested_lockfiles() {
        let guard = FailClosedGuard::from_config(&CutlineConfig::default());
        assert!(matches!(
            guard.check_global_trigger(&RepoRelPath::parse("Cargo.lock").unwrap()),
            Some(FallbackReason::LockfileChanged { .. })
        ));
        // Nested workspace lockfile is recognised as a lockfile but handled at workspace scope.
        let nested_lock = RepoRelPath::parse("web/pnpm-lock.yaml").unwrap();
        assert!(guard.is_lockfile(&nested_lock));
        assert!(guard.check_global_trigger(&nested_lock).is_none());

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
        assert!(guard.is_non_runtime_doc(&RepoRelPath::parse("web/README.md").unwrap()));
        assert!(
            guard.is_non_runtime_doc(&RepoRelPath::parse(".github/ISSUE_TEMPLATE/bug.md").unwrap())
        );
        assert!(
            !guard.is_non_runtime_doc(&RepoRelPath::parse("server/test/fixture.json").unwrap())
        );
        assert!(
            !guard
                .is_non_runtime_doc(&RepoRelPath::parse("server/tests/readme_fixture.md").unwrap())
        );
    }
}
