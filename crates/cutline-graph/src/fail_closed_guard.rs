use crate::git_diff_reader::GitDiffReader;
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::identifiers::RepoRelPath;
use cutline_core::selection_plan::FallbackReason;
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::collections::{BTreeSet, VecDeque};
use std::path::Path;

/// Outcome of classifying a workflow or CI action change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowCheckOutcome {
    /// Not a `.github/workflows/` or `.github/actions/` file.
    NotWorkflow,
    /// Modified workflow cannot affect the executing CI/PR pipeline (informational only).
    Unrelated(FallbackReason),
    /// Modified workflow affects the active pipeline (or cannot be proven unrelated) -> FullFallback.
    FailClosed(FallbackReason),
}

/// Evaluates global fail-closed triggers, active-workflow scoping, and non-runtime doc hygiene.
pub struct FailClosedGuard {
    user_global_globs: GlobSet,
    user_ignore_globs: GlobSet,
}

impl FailClosedGuard {
    pub fn from_config(config: &CutlineConfig) -> Self {
        Self {
            user_global_globs: compile_globs(&config.global_fail_closed_globs),
            user_ignore_globs: compile_globs(&config.ignore_globs),
        }
    }

    /// Returns true if `path` is a known dependency lockfile that may be scoped by adapter diffing
    /// or enclosing subdirectory workspace before escalating to global `FullFallback`.
    pub fn is_lockfile(&self, path: &RepoRelPath) -> bool {
        let name = path.file_name().unwrap_or("");
        matches!(
            name,
            "Cargo.lock"
                | "package-lock.json"
                | "pnpm-lock.yaml"
                | "yarn.lock"
                | "bun.lockb"
                | "bun.lock"
                | "poetry.lock"
                | "uv.lock"
                | "Pipfile.lock"
                | "go.sum"
                | "go.work.sum"
        )
    }

    /// Evaluates whether a `.github/workflows/` or `.github/actions/` edit impacts the active CI run.
    ///
    /// - When `active_workflow_ref` is supplied (e.g. from `$GITHUB_WORKFLOW_REF` or `--workflow-file`),
    ///   walks local `uses: ./.github/workflows/...` and `uses: ./.github/actions/...` references
    ///   recursively and only fails closed if `path` is in that active closure.
    /// - When unset (local CLI / replay), inspects the changed workflow's `on:` triggers and ignores
    ///   workflows triggered exclusively by non-PR/non-CI events (`release`, `schedule`,
    ///   `workflow_dispatch`, `issues`, etc.). Any PR/push/workflow_call trigger or unparseable YAML
    ///   fails closed.
    pub fn check_workflow_change(
        &self,
        repo_root: &Path,
        base_rev: &str,
        head_rev: &str,
        path: &RepoRelPath,
        active_workflow_ref: Option<&str>,
    ) -> WorkflowCheckOutcome {
        let s = path.as_str();
        let is_wf = s.starts_with(".github/workflows/");
        let is_action = s.starts_with(".github/actions/");
        if !is_wf && !is_action {
            return WorkflowCheckOutcome::NotWorkflow;
        }

        // If the caller told us which workflow is executing (live GitHub Actions), compute the exact
        // transitive closure of local workflows and composite actions it invokes.
        if let Some(raw_ref) = active_workflow_ref
            && let Some(active_wf) = normalise_workflow_ref(raw_ref)
        {
            if let Some(closure) = collect_active_workflow_closure(repo_root, head_rev, &active_wf)
            {
                let in_closure = closure.iter().any(|allowed| {
                    s == allowed
                        || (allowed.starts_with(".github/actions/")
                            && s.starts_with(&format!("{allowed}/")))
                });
                return if in_closure {
                    WorkflowCheckOutcome::FailClosed(FallbackReason::WorkflowChanged {
                        path: path.clone(),
                    })
                } else {
                    WorkflowCheckOutcome::Unrelated(FallbackReason::UnrelatedWorkflow {
                        path: path.clone(),
                    })
                };
            }
            // Could not read/parse active workflow -> fail closed.
            return WorkflowCheckOutcome::FailClosed(FallbackReason::WorkflowChanged {
                path: path.clone(),
            });
        }

        // Without active-workflow context, `.github/actions/` could be used by any CI workflow -> fail closed.
        if is_action {
            return WorkflowCheckOutcome::FailClosed(FallbackReason::WorkflowChanged {
                path: path.clone(),
            });
        }

        // Inspect both head and base workflow YAML (a workflow edited to remove or add `pull_request`
        // must fail closed if EITHER version triggers on PR/push/merge_group/workflow_call).
        let head_bytes = GitDiffReader::read_blob(repo_root, head_rev, path)
            .ok()
            .flatten();
        let base_bytes = GitDiffReader::read_blob(repo_root, base_rev, path)
            .ok()
            .flatten();

        let head_unrelated = match head_bytes.as_deref() {
            Some(bytes) => workflow_yaml_is_strictly_non_pr(bytes),
            None => true,
        };
        let base_unrelated = match base_bytes.as_deref() {
            Some(bytes) => workflow_yaml_is_strictly_non_pr(bytes),
            None => true,
        };

        if (head_bytes.is_some() || base_bytes.is_some()) && head_unrelated && base_unrelated {
            WorkflowCheckOutcome::Unrelated(FallbackReason::UnrelatedWorkflow {
                path: path.clone(),
            })
        } else {
            WorkflowCheckOutcome::FailClosed(FallbackReason::WorkflowChanged { path: path.clone() })
        }
    }

    /// Returns `Some(FallbackReason)` when a non-lockfile, non-workflow change MUST force a
    /// global `FullFallback`.
    pub fn check_global_trigger(&self, path: &RepoRelPath) -> Option<FallbackReason> {
        let s = path.as_str();
        let name = path.file_name().unwrap_or("");

        if self.user_global_globs.is_match(s) {
            return Some(FallbackReason::GlobalConfigChanged { path: path.clone() });
        }

        if name == "cutline.toml" {
            return Some(FallbackReason::GlobalConfigChanged { path: path.clone() });
        }

        if matches!(
            name,
            "Dockerfile"
                | "docker-compose.yml"
                | "docker-compose.yaml"
                | ".env"
                | ".env.test"
                | ".env.ci"
        ) || name.starts_with("Dockerfile.")
        {
            return Some(FallbackReason::GlobalConfigChanged { path: path.clone() });
        }

        if s.starts_with("migrations/")
            || s.contains("/migrations/")
            || s.starts_with("prisma/")
            || s.contains("/prisma/")
            || s.ends_with(".sql")
        {
            return Some(FallbackReason::MigrationChanged { path: path.clone() });
        }

        None
    }

    /// Returns true for non-runtime documentation, metadata, or user-configured `ignore_globs`
    /// that cannot affect compiled builds, lints, or test execution.
    ///
    /// HARD SAFETY INVARIANT: Paths under any test/fixture/snapshot/golden/mock directory are
    /// NEVER treated as non-runtime docs (even if `.md`, `.txt`, `.json`, or under `docs/`).
    pub fn is_non_runtime_doc(&self, path: &RepoRelPath) -> bool {
        let s = path.as_str();
        if self.user_ignore_globs.is_match(s) {
            return true;
        }
        if has_test_or_fixture_segment(s) {
            return false;
        }

        let name = path.file_name().unwrap_or("");
        let ext = path.extension().unwrap_or("");
        let upper_name = name.to_ascii_uppercase();

        if matches!(
            name,
            ".gitignore"
                | ".gitattributes"
                | ".mailmap"
                | ".editorconfig"
                | ".prettierignore"
                | ".markdownlint.json"
                | ".markdownlint.yaml"
                | ".markdownlint.yml"
                | ".codespellrc"
                | "cliff.toml"
                | "spellcheck.dic"
                | "CODEOWNERS"
                | "FUNDING.yml"
                | "dependabot.yml"
        ) || name.starts_with(".prettierrc")
        {
            return true;
        }

        if s.starts_with(".github/ISSUE_TEMPLATE/")
            || s.starts_with(".github/PULL_REQUEST_TEMPLATE")
            || s == ".github/CODEOWNERS"
            || s == ".github/FUNDING.yml"
            || s == ".github/dependabot.yml"
        {
            return true;
        }

        if upper_name.starts_with("README")
            || upper_name.starts_with("CHANGELOG")
            || upper_name.starts_with("HISTORY")
            || upper_name.starts_with("CONTRIBUTING")
            || upper_name.starts_with("CODE_OF_CONDUCT")
            || upper_name.starts_with("SECURITY")
            || upper_name.starts_with("LICENSE")
            || upper_name.starts_with("COPYING")
            || upper_name.starts_with("NOTICE")
            || upper_name.starts_with("AUTHORS")
            || upper_name.starts_with("CONTRIBUTORS")
        {
            return true;
        }

        // Non-code docs/PDFs; image/SVG assets are only skipped outside source directories so
        // frontend-imported SVGs/PNGs under `src/`, `packages/`, `apps/`, `web/`, etc. stay tracked.
        if matches!(ext, "md" | "mdx" | "rst" | "pdf") {
            return true;
        }
        if matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "svg" | "ico" | "webp")
            && !is_under_source_tree(s)
        {
            return true;
        }

        // Plain `.txt` docs (excluding Python `requirements*.txt` and `CMakeLists.txt`).
        if ext == "txt" && !name.starts_with("requirements") && name != "CMakeLists.txt" {
            return true;
        }

        // Documentation site config/spec JSON/YAML strictly under `docs/` (test/fixture segments already rejected above).
        if (s.starts_with("docs/") || s.contains("/docs/"))
            && matches!(ext, "json" | "yaml" | "yml" | "toml" | "css" | "html")
        {
            return true;
        }

        // Standalone shell completion files outside source trees.
        if matches!(ext, "zsh" | "fish")
            && !s.starts_with("src/")
            && !s.starts_with("crates/")
            && !s.starts_with("pkg/")
        {
            return true;
        }

        false
    }
}

fn is_under_source_tree(path: &str) -> bool {
    path.split('/').any(|seg| {
        matches!(
            seg,
            "src"
                | "app"
                | "apps"
                | "packages"
                | "pkg"
                | "crates"
                | "web"
                | "client"
                | "components"
                | "lib"
                | "public"
        )
    })
}

fn has_test_or_fixture_segment(path: &str) -> bool {
    path.split('/').any(|seg| {
        let lower = seg.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "test"
                | "tests"
                | "__tests__"
                | "mdtest"
                | "mdtests"
                | "doctest"
                | "doctests"
                | "spec"
                | "specs"
                | "fixture"
                | "fixtures"
                | "snapshot"
                | "snapshots"
                | "__snapshots__"
                | "golden"
                | "__mocks__"
                | "testdata"
        ) || lower.starts_with("test_")
            || lower.starts_with("test-")
            || lower.ends_with("_test")
            || lower.ends_with("-test")
    })
}

/// Normalises `$GITHUB_WORKFLOW_REF` (`owner/repo/.github/workflows/ci.yml@refs/pull/1/merge`)
/// or a repo-relative workflow path (`.github/workflows/ci.yml`) into `.github/workflows/...`.
pub fn normalise_workflow_ref(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_ref = trimmed.split('@').next().unwrap_or(trimmed);
    if let Some(idx) = without_ref.find(".github/workflows/") {
        return Some(without_ref[idx..].to_owned());
    }
    if without_ref.starts_with(".github/workflows/") {
        return Some(without_ref.to_owned());
    }
    None
}

/// Walks local `uses: ./.github/workflows/...` and `uses: ./.github/actions/...` references
/// recursively (including nested composite action manifests `action.yml`/`action.yaml`) from
/// `root_workflow` at `head_rev`. Returns `None` on any unreadable local reference (fail closed).
fn collect_active_workflow_closure(
    repo_root: &Path,
    head_rev: &str,
    root_workflow: &str,
) -> Option<BTreeSet<String>> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    visited.insert(root_workflow.to_owned());
    queue.push_back(root_workflow.to_owned());

    while let Some(current) = queue.pop_front() {
        let bytes = if current.starts_with(".github/actions/") {
            let yml = RepoRelPath::parse(format!("{current}/action.yml")).ok()?;
            let yaml = RepoRelPath::parse(format!("{current}/action.yaml")).ok()?;
            read_blob_or_disk(repo_root, head_rev, &yml)
                .or_else(|| read_blob_or_disk(repo_root, head_rev, &yaml))?
        } else {
            let rel = RepoRelPath::parse(&current).ok()?;
            read_blob_or_disk(repo_root, head_rev, &rel)?
        };
        let text = String::from_utf8_lossy(&bytes);

        for local_ref in extract_local_github_uses(&text) {
            if visited.insert(local_ref.clone()) {
                queue.push_back(local_ref);
            }
        }
    }
    Some(visited)
}

fn read_blob_or_disk(repo_root: &Path, head_rev: &str, rel: &RepoRelPath) -> Option<Vec<u8>> {
    GitDiffReader::read_blob(repo_root, head_rev, rel)
        .ok()
        .flatten()
        .or_else(|| std::fs::read(repo_root.join(rel.to_path_buf())).ok())
}

fn extract_local_github_uses(yaml_text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    for line in yaml_text.lines() {
        let stripped = line.split('#').next().unwrap_or("").trim();
        let rest = stripped
            .strip_prefix("- uses:")
            .or_else(|| stripped.strip_prefix("uses:"));
        let Some(val) = rest else {
            continue;
        };
        let cleaned = val
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .split('@')
            .next()
            .unwrap_or("")
            .trim_start_matches("./")
            .trim_end_matches('/');
        if cleaned.starts_with(".github/workflows/") || cleaned.starts_with(".github/actions/") {
            refs.push(cleaned.to_owned());
        }
    }
    refs
}

/// Returns true ONLY when the workflow YAML clearly declares an `on:` section whose triggers are
/// strictly non-PR/non-CI events (e.g. `release`, `schedule`, `workflow_dispatch`, `issues`).
/// Any ambiguous, empty, or PR/push/merge_group/workflow_call workflow returns `false` (fail closed).
pub fn workflow_yaml_is_strictly_non_pr(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let Some(triggers) = extract_workflow_on_triggers(text) else {
        return false;
    };
    if triggers.is_empty() {
        return false;
    }

    const NON_PR_TRIGGERS: &[&str] = &[
        "release",
        "schedule",
        "workflow_dispatch",
        "repository_dispatch",
        "issues",
        "issue_comment",
        "discussion",
        "discussion_comment",
        "label",
        "milestone",
        "project",
        "project_card",
        "project_column",
        "page_build",
        "deployment",
        "deployment_status",
        "watch",
        "fork",
        "gollum",
        "public",
        "registry_package",
        "workflow_run",
        "check_run",
        "check_suite",
        "status",
    ];

    triggers
        .iter()
        .all(|t| NON_PR_TRIGGERS.contains(&t.as_str()))
}

/// Parses top-level `on:` trigger names from a GitHub Actions workflow YAML without external YAML
/// parser dependencies (handles scalar `on: release`, inline array `on: [release, workflow_dispatch]`,
/// YAML block sequence `- schedule`, and YAML block mapping `schedule:`).
fn extract_workflow_on_triggers(yaml: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = yaml.lines().collect();
    let mut on_idx: Option<usize> = None;
    for (idx, line) in lines.iter().enumerate() {
        // Must be a top-level key (zero leading indentation).
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let clean = line.split('#').next().unwrap_or("").trim_end();
        if clean == "on:"
            || clean.starts_with("on: ")
            || clean == "\"on\":"
            || clean.starts_with("\"on\": ")
            || clean == "'on':"
            || clean.starts_with("'on': ")
        {
            on_idx = Some(idx);
            break;
        }
    }

    let idx = on_idx?;
    let header = lines[idx].split('#').next().unwrap_or("").trim();
    let after_colon = header.split_once(':')?.1.trim();

    if !after_colon.is_empty() {
        if after_colon.starts_with('[') && after_colon.ends_with(']') {
            let inner = &after_colon[1..after_colon.len() - 1];
            let items: Vec<String> = inner
                .split(',')
                .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            return Some(items);
        }
        if after_colon.starts_with('{') {
            // Inline object mapping: fail closed rather than guessing nested YAML syntax.
            return None;
        }
        let scalar = after_colon.trim_matches('"').trim_matches('\'').to_owned();
        return if scalar.is_empty() {
            None
        } else {
            Some(vec![scalar])
        };
    }

    // Block body under `on:`: find the indentation level of its direct children.
    let mut triggers = Vec::new();
    let mut child_indent: Option<usize> = None;
    for raw_line in lines.iter().skip(idx + 1) {
        let stripped_comment = raw_line.split('#').next().unwrap_or("");
        if stripped_comment.trim().is_empty() {
            continue;
        }
        let indent = raw_line.bytes().take_while(|&b| b == b' ').count();
        if indent == 0 {
            break;
        }
        let target_indent = match child_indent {
            Some(ci) => ci,
            None => {
                child_indent = Some(indent);
                indent
            }
        };
        if indent != target_indent {
            continue;
        }
        let trimmed = stripped_comment.trim();
        if let Some(item) = trimmed.strip_prefix('-') {
            let token = item
                .trim()
                .trim_end_matches(':')
                .trim_matches('"')
                .trim_matches('\'')
                .to_owned();
            if !token.is_empty() {
                triggers.push(token);
            }
        } else if let Some((key, _)) = trimmed.split_once(':') {
            let token = key.trim().trim_matches('"').trim_matches('\'').to_owned();
            if !token.is_empty() {
                triggers.push(token);
            }
        } else {
            return None;
        }
    }

    Some(triggers)
}

fn compile_globs(patterns: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        if let Ok(glob) = Glob::new(pat) {
            builder.add(glob);
        }
    }
    builder.build().unwrap_or_else(|_| {
        GlobSetBuilder::new()
            .build()
            .unwrap_or_else(|_| GlobSet::empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_runtime_doc_never_ignores_test_or_fixture_paths() {
        let guard = FailClosedGuard::from_config(&CutlineConfig::default());
        assert!(guard.is_non_runtime_doc(&RepoRelPath::parse("AUTHORS").unwrap()));
        assert!(guard.is_non_runtime_doc(&RepoRelPath::parse("docs/docs.json").unwrap()));
        assert!(guard.is_non_runtime_doc(&RepoRelPath::parse("cliff.toml").unwrap()));
        assert!(guard.is_non_runtime_doc(&RepoRelPath::parse("complete/rg.zsh").unwrap()));

        // Hard safety invariant: test/fixture/snapshot/golden paths are NEVER ignored.
        assert!(
            !guard.is_non_runtime_doc(&RepoRelPath::parse("tests/fixtures/docs.json").unwrap())
        );
        assert!(!guard.is_non_runtime_doc(&RepoRelPath::parse("docs/tests/sample.md").unwrap()));
        assert!(!guard.is_non_runtime_doc(
            &RepoRelPath::parse("crates/ty_python_semantic/resources/mdtest/narrow.md").unwrap()
        ));
        assert!(!guard.is_non_runtime_doc(&RepoRelPath::parse("tests/snapshots/out.txt").unwrap()));
        assert!(!guard.is_non_runtime_doc(&RepoRelPath::parse("requirements.txt").unwrap()));
    }

    #[test]
    fn workflow_trigger_parser_distinguishes_release_vs_pr_ci() {
        let release_wf = b"name: Release\non:\n  release:\n    types: [published]\n  workflow_dispatch:\njobs:\n  pub: {}\n";
        assert!(workflow_yaml_is_strictly_non_pr(release_wf));

        let pr_wf =
            b"name: CI\non:\n  pull_request:\n  push:\n    branches: [main]\njobs:\n  test: {}\n";
        assert!(!workflow_yaml_is_strictly_non_pr(pr_wf));

        let inline_pr = b"on: [workflow_dispatch, pull_request]\n";
        assert!(!workflow_yaml_is_strictly_non_pr(inline_pr));

        let reusable = b"on:\n  workflow_call:\n";
        assert!(!workflow_yaml_is_strictly_non_pr(reusable));

        let invalid = b"not valid workflow yaml at all";
        assert!(!workflow_yaml_is_strictly_non_pr(invalid));
    }

    #[test]
    fn normalises_github_workflow_ref_formats() {
        assert_eq!(
            normalise_workflow_ref(
                "algosoup-ltd/cutline/.github/workflows/ci.yml@refs/pull/5/merge"
            ),
            Some(".github/workflows/ci.yml".to_owned())
        );
        assert_eq!(
            normalise_workflow_ref(".github/workflows/release.yml"),
            Some(".github/workflows/release.yml".to_owned())
        );
    }
}
