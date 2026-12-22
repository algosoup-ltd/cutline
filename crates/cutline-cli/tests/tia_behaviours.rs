#![allow(clippy::unwrap_used)]

use cutline_adapter_generic::GenericFallbackAdapter;
use cutline_adapter_go::GoAdapter;
use cutline_adapter_python::PythonAdapter;
use cutline_adapter_rust::RustAdapter;
use cutline_adapter_ts::TypeScriptAdapter;
use cutline_core::adapter_contract::{CommandBuildOptions, LanguageAdapter};
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::graph_ir::TestUnit;
use cutline_core::identifiers::{PackageId, RepoRelPath, TestId};
use cutline_core::selection_plan::{FallbackReason, SelectionMode};
use cutline_tia::{AnalyseRequest, analyse_impact};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_git_repo(dir: &Path) {
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.email", "test@cutline.dev"]);
    git(dir, &["config", "user.name", "Cutline Test"]);
}

fn commit_all(dir: &Path, msg: &str) -> String {
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn t1_and_t2_rust_same_file_symbol_isolation_and_comment_noop() {
    let dir = tempdir().unwrap();
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"math\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/lib.rs"),
        r#"
fn square(x: i32) -> i32 { x * x }
fn sqrt_int(x: i32) -> i32 { x / 2 }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_square() { assert_eq!(square(3), 9); }
    #[test]
    fn test_sqrt() { assert_eq!(sqrt_int(4), 2); }
}
"#,
    )
    .unwrap();
    let base = commit_all(dir.path(), "base");

    // T2: Comment-only edit selects 0 tests
    fs::write(
        dir.path().join("src/lib.rs"),
        r#"
// Clarifying comment about square
fn square(x: i32) -> i32 {
    /* still x * x */
    x * x
}
fn sqrt_int(x: i32) -> i32 { x / 2 }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_square() { assert_eq!(square(3), 9); }
    #[test]
    fn test_sqrt() { assert_eq!(sqrt_int(4), 2); }
}
"#,
    )
    .unwrap();
    let comment_rev = commit_all(dir.path(), "comment only");

    // T1: Edit `square()` only -> selects `test_square` and skips `test_sqrt`
    fs::write(
        dir.path().join("src/lib.rs"),
        r#"
fn square(x: i32) -> i32 { x * x + 1 }
fn sqrt_int(x: i32) -> i32 { x / 2 }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_square() { assert_eq!(square(3), 9); }
    #[test]
    fn test_sqrt() { assert_eq!(sqrt_int(4), 2); }
}
"#,
    )
    .unwrap();
    let edit_rev = commit_all(dir.path(), "edit square");

    let rust = RustAdapter;
    let generic = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&rust, &generic];
    let cfg = CutlineConfig::default();

    let comment_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &base,
        head_rev: &comment_rev,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(comment_plan.mode, SelectionMode::Selected);
    assert_eq!(comment_plan.selected_tests.len(), 0);
    assert_eq!(comment_plan.total_discovered_tests, 2);

    let edit_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &comment_rev,
        head_rev: &edit_rev,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(edit_plan.mode, SelectionMode::Selected);
    assert_eq!(edit_plan.selected_tests.len(), 1);
    assert_eq!(
        edit_plan.selected_tests[0].filter_token,
        "tests::test_square"
    );
}

#[test]
fn t3_and_t4_ts_barrel_aliases_and_fail_closed_triggers() {
    let dir = tempdir().unwrap();
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("src/services")).unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"demo","devDependencies":{"vitest":"^2.0.0"},"scripts":{"test":"vitest"}}"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("src/services/album.service.ts"),
        "export class AlbumService { rename(n: string) { return n; } }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/services/user.service.ts"),
        "export class UserService { fetch(id: string) { return id; } }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/services/index.ts"),
        "export * from './album.service';\nexport * from './user.service';\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/services/album.service.spec.ts"),
        "import { AlbumService } from '@/services';\ndescribe('Album', () => { it('renames', () => {}); });\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/services/user.service.spec.ts"),
        "import { UserService } from '@/services';\ndescribe('User', () => { it('fetches', () => {}); });\n",
    )
    .unwrap();
    let base = commit_all(dir.path(), "base");

    // T3: Edit AlbumService only -> traverses barrel & alias, skips user.service.spec.ts
    fs::write(
        dir.path().join("src/services/album.service.ts"),
        "export class AlbumService { rename(n: string) { return n.trim(); } }\n",
    )
    .unwrap();
    let head = commit_all(dir.path(), "edit album");

    let ts = TypeScriptAdapter;
    let generic = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&ts, &generic];
    let cfg = CutlineConfig::default();

    let plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &base,
        head_rev: &head,
        cache_path: Some(dir.path().join(".cutline/graph.bin.zst")),
        update_cache: true,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(plan.mode, SelectionMode::Selected);
    assert_eq!(plan.selected_tests.len(), 1);
    assert_eq!(
        plan.selected_tests[0].file.as_str(),
        "src/services/album.service.spec.ts"
    );

    // T4: Lockfile edit triggers FullFallback with explicit LockfileChanged reason
    fs::write(
        dir.path().join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\n",
    )
    .unwrap();
    let lock_rev = commit_all(dir.path(), "lockfile");
    let lock_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &head,
        head_rev: &lock_rev,
        cache_path: Some(dir.path().join(".cutline/graph.bin.zst")),
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(lock_plan.mode, SelectionMode::FullFallback);
    assert!(
        lock_plan
            .fallback_reasons
            .iter()
            .any(|r| matches!(r, FallbackReason::LockfileChanged { .. }))
    );

    // T4b: Unadapted extension (.sql) triggers fail-closed fallback instead of silent skip
    fs::write(dir.path().join("schema.sql"), "CREATE TABLE t(id INT);\n").unwrap();
    let sql_rev = commit_all(dir.path(), "sql change");
    let sql_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &lock_rev,
        head_rev: &sql_rev,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(sql_plan.mode, SelectionMode::FullFallback);
}

#[test]
fn t6_command_builder_coalesces_above_arg_max_budget() {
    let ts = TypeScriptAdapter;
    let ws = cutline_core::adapter_contract::AdapterMatch {
        adapter_id: "ts".to_owned(),
        workspace_root: RepoRelPath::repo_root_marker(),
        package_id: PackageId::new("big-app"),
        runner: "vitest".to_owned(),
        metadata: std::collections::BTreeMap::from([(
            "package_manager".to_owned(),
            "pnpm".to_owned(),
        )]),
    };
    let tests: Vec<TestUnit> = (0..1000)
        .map(|i| {
            let file =
                RepoRelPath::parse(format!("src/modules/mod_{i}/feature_{i}.spec.ts")).unwrap();
            TestUnit {
                id: TestId::new("ts", &file, "works"),
                adapter: "ts".to_owned(),
                package: PackageId::new("big-app"),
                file,
                symbol_name: None,
                filter_token: "works".to_owned(),
            }
        })
        .collect();
    let cfg = CutlineConfig::default();
    let cmds = ts
        .build_run_command(&ws, &tests, &tests, &CommandBuildOptions::subset(), &cfg)
        .unwrap();
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].args, vec!["exec", "vitest", "run"]);
    assert!(cmds[0].coalesced_to_files);
}

#[test]
fn t8_diverged_base_branch_uses_merge_base_and_ignores_unrelated_main_lockfile_edits() {
    let dir = tempdir().unwrap();
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"math\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/lib.rs"),
        r#"
fn square(x: i32) -> i32 { x * x }
fn sqrt_int(x: i32) -> i32 { x / 2 }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_square() { assert_eq!(square(3), 9); }
    #[test]
    fn test_sqrt() { assert_eq!(sqrt_int(4), 2); }
}
"#,
    )
    .unwrap();
    let _fork_point = commit_all(dir.path(), "fork point");

    // PR branch edits only `square`
    git(dir.path(), &["checkout", "-b", "feat-pr"]);
    fs::write(
        dir.path().join("src/lib.rs"),
        r#"
fn square(x: i32) -> i32 { x * x + 2 }
fn sqrt_int(x: i32) -> i32 { x / 2 }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_square() { assert_eq!(square(3), 9); }
    #[test]
    fn test_sqrt() { assert_eq!(sqrt_int(4), 2); }
}
"#,
    )
    .unwrap();
    let pr_head = commit_all(dir.path(), "pr edit");

    // Meanwhile `main` advances with a `Cargo.lock` edit that the PR never touched
    git(dir.path(), &["checkout", "main"]);
    fs::write(dir.path().join("Cargo.lock"), "# lockfile bump on main\n").unwrap();
    let main_tip = commit_all(dir.path(), "main lockfile bump");

    git(dir.path(), &["checkout", "feat-pr"]);

    let rust = RustAdapter;
    let generic = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&rust, &generic];
    let cfg = CutlineConfig::default();

    let plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &main_tip,
        head_rev: &pr_head,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(plan.mode, SelectionMode::Selected);
    assert_eq!(plan.selected_tests.len(), 1);
    assert_eq!(plan.selected_tests[0].filter_token, "tests::test_square");
}

#[test]
fn m4_ts_class_methods_import_type_pruning_and_svelte_scripts() {
    let dir = tempdir().unwrap();
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"web","devDependencies":{"vitest":"^2.0.0"},"scripts":{"test":"vitest"}}"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("src/types.ts"),
        "export interface AlbumDto { id: string; }\nexport type AlbumKind = 'public' | 'private';\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/album.service.ts"),
        r#"
import type { AlbumDto } from './types';
export class AlbumService {
  rename(dto: AlbumDto, name: string) { return name; }
  archive(dto: AlbumDto) { return dto.id; }
}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("src/rename.spec.ts"),
        r#"
import { AlbumService } from './album.service';
describe('rename', () => { it('renames', () => { new AlbumService().rename({ id: '1' }, 'a'); }); });
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("src/archive.spec.ts"),
        r#"
import { AlbumService } from './album.service';
describe('archive', () => { it('archives', () => { new AlbumService().archive({ id: '1' }); }); });
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("src/Card.svelte"),
        r#"<script lang="ts">
import { AlbumService } from './album.service';
export function renderLabel() { return new AlbumService().rename({ id: '1' }, 'x'); }
</script>
<div>Album Card</div>
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("src/card.spec.ts"),
        r#"
import Card from './Card.svelte';
describe('Card', () => { it('renders', () => { expect(Card).toBeDefined(); }); });
"#,
    )
    .unwrap();
    let base = commit_all(dir.path(), "base");

    let ts = TypeScriptAdapter;
    let generic = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&ts, &generic];
    let cfg = CutlineConfig::default();

    // 1. Pure TypeScript interface/type edit -> 0 runtime tests selected
    fs::write(
        dir.path().join("src/types.ts"),
        "export interface AlbumDto { id: string; title?: string; }\nexport type AlbumKind = 'public' | 'private';\n",
    )
    .unwrap();
    let type_rev = commit_all(dir.path(), "edit interface only");
    let type_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &base,
        head_rev: &type_rev,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(type_plan.mode, SelectionMode::Selected);
    assert_eq!(type_plan.selected_tests.len(), 0);

    // 2. Method-level edit: editing `AlbumService.rename` selects `rename.spec.ts` + `card.spec.ts`
    // (via Card.svelte calling rename), while skipping `archive.spec.ts`!
    fs::write(
        dir.path().join("src/album.service.ts"),
        r#"
import type { AlbumDto } from './types';
export class AlbumService {
  rename(dto: AlbumDto, name: string) { return name.trim(); }
  archive(dto: AlbumDto) { return dto.id; }
}
"#,
    )
    .unwrap();
    let method_rev = commit_all(dir.path(), "edit rename method");
    let method_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &type_rev,
        head_rev: &method_rev,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(method_plan.mode, SelectionMode::Selected);
    let selected_files: std::collections::BTreeSet<&str> = method_plan
        .selected_tests
        .iter()
        .map(|t| t.file.as_str())
        .collect();
    assert!(selected_files.contains("src/rename.spec.ts"));
    assert!(selected_files.contains("src/card.spec.ts"));
    assert!(!selected_files.contains("src/archive.spec.ts"));

    // 3. Svelte template edit selects `card.spec.ts` cleanly without FullFallback!
    fs::write(
        dir.path().join("src/Card.svelte"),
        r#"<script lang="ts">
import { AlbumService } from './album.service';
export function renderLabel() { return new AlbumService().rename({ id: '1' }, 'x'); }
</script>
<div>Updated Album Card</div>
"#,
    )
    .unwrap();
    let svelte_rev = commit_all(dir.path(), "edit svelte template");
    let svelte_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &method_rev,
        head_rev: &svelte_rev,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(svelte_plan.mode, SelectionMode::Selected);
    assert_eq!(svelte_plan.selected_tests.len(), 1);
    assert_eq!(
        svelte_plan.selected_tests[0].file.as_str(),
        "src/card.spec.ts"
    );
}

#[test]
fn rust_impl_method_isolation_skips_unrelated_method_tests() {
    let dir = tempdir().unwrap();
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/lib.rs"),
        r#"
pub struct Calc;
impl Calc {
    pub fn add_one(x: i32) -> i32 { x + 1 }
    pub fn sub_one(x: i32) -> i32 { x - 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_add_one() { assert_eq!(Calc::add_one(1), 2); }
    #[test]
    fn test_sub_one() { assert_eq!(Calc::sub_one(1), 0); }
}
"#,
    )
    .unwrap();
    let base = commit_all(dir.path(), "base");

    fs::write(
        dir.path().join("src/lib.rs"),
        r#"
pub struct Calc;
impl Calc {
    pub fn add_one(x: i32) -> i32 { x + 2 }
    pub fn sub_one(x: i32) -> i32 { x - 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_add_one() { assert_eq!(Calc::add_one(1), 2); }
    #[test]
    fn test_sub_one() { assert_eq!(Calc::sub_one(1), 0); }
}
"#,
    )
    .unwrap();
    let head = commit_all(dir.path(), "edit add_one");

    let rust = RustAdapter;
    let generic = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&rust, &generic];
    let cfg = CutlineConfig::default();

    let plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &base,
        head_rev: &head,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(plan.mode, SelectionMode::Selected);
    assert_eq!(plan.selected_tests.len(), 1);
    assert_eq!(plan.selected_tests[0].filter_token, "tests::test_add_one");
}

#[test]
fn m1_and_m2_python_barrel_conftest_subtree_and_importlib_fail_closed() {
    let dir = tempdir().unwrap();
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("src/calc")).unwrap();
    fs::create_dir_all(dir.path().join("tests/sub")).unwrap();
    fs::create_dir_all(dir.path().join("tests/other")).unwrap();
    fs::write(
        dir.path().join("pyproject.toml"),
        "[project]\nname = \"calc\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/calc/__init__.py"),
        "from .ops import square, cube\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/calc/ops.py"),
        "def square(x):\n    return x * x\n\ndef cube(x):\n    return x * x * x\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("tests/sub/conftest.py"),
        "import pytest\n\n@pytest.fixture(autouse=True)\ndef seed():\n    return 1\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("tests/sub/test_square.py"),
        "from calc import square\n\ndef test_square():\n    assert square(3) == 9\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("tests/other/test_cube.py"),
        "from calc import cube\n\ndef test_cube():\n    assert cube(2) == 8\n",
    )
    .unwrap();
    let base = commit_all(dir.path(), "base");

    let py = PythonAdapter;
    let generic = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&py, &generic];
    let cfg = CutlineConfig::default();

    // M2a: Edit `square` via `__init__.py` barrel -> selects only `test_square.py`, skips `test_cube.py`
    fs::write(
        dir.path().join("src/calc/ops.py"),
        "def square(x):\n    return x * x + 1\n\ndef cube(x):\n    return x * x * x\n",
    )
    .unwrap();
    let sq_rev = commit_all(dir.path(), "edit square");
    let sq_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &base,
        head_rev: &sq_rev,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(sq_plan.mode, SelectionMode::Selected);
    assert_eq!(sq_plan.selected_tests.len(), 1);
    assert_eq!(
        sq_plan.selected_tests[0].file.as_str(),
        "tests/sub/test_square.py"
    );

    // M1: Edit `tests/sub/conftest.py` -> selects only tests under `tests/sub/**`, skips `tests/other/**`
    fs::write(
        dir.path().join("tests/sub/conftest.py"),
        "import pytest\n\n@pytest.fixture(autouse=True)\ndef seed():\n    return 2\n",
    )
    .unwrap();
    let conf_rev = commit_all(dir.path(), "edit conftest");
    let conf_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &sq_rev,
        head_rev: &conf_rev,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(conf_plan.mode, SelectionMode::Selected);
    assert_eq!(conf_plan.selected_tests.len(), 1);
    assert_eq!(
        conf_plan.selected_tests[0].file.as_str(),
        "tests/sub/test_square.py"
    );

    // M2b: Introduce `importlib.import_module` -> fails closed to PackageFallback (runs all tests)
    fs::write(
        dir.path().join("src/calc/ops.py"),
        "import importlib\ndef square(x):\n    importlib.import_module('calc')\n    return x * x\n\ndef cube(x):\n    return x * x * x\n",
    )
    .unwrap();
    let dyn_rev = commit_all(dir.path(), "add importlib");
    let dyn_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &conf_rev,
        head_rev: &dyn_rev,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(dyn_plan.mode, SelectionMode::PackageFallback);
    assert_eq!(dyn_plan.selected_tests.len(), 2);
}

#[test]
fn m3_go_packages_and_init_fail_closed() {
    let dir = tempdir().unwrap();
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("pkg/math")).unwrap();
    fs::create_dir_all(dir.path().join("pkg/api")).unwrap();
    fs::create_dir_all(dir.path().join("pkg/unrelated")).unwrap();
    fs::write(
        dir.path().join("go.mod"),
        "module example.com/cutline-demo\n\ngo 1.24\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pkg/math/math.go"),
        "package math\n\nfunc Square(x int) int { return x * x }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pkg/math/math_test.go"),
        "package math\n\nimport \"testing\"\n\nfunc TestSquare(t *testing.T) { if Square(3) != 9 { t.Fail() } }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pkg/api/api.go"),
        "package api\n\nimport \"example.com/cutline-demo/pkg/math\"\n\nfunc Handle(x int) int { return math.Square(x) }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pkg/api/api_test.go"),
        "package api\n\nimport \"testing\"\n\nfunc TestHandle(t *testing.T) { if Handle(2) != 4 { t.Fail() } }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pkg/unrelated/other.go"),
        "package unrelated\n\nfunc Ping() string { return \"pong\" }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pkg/unrelated/other_test.go"),
        "package unrelated\n\nimport \"testing\"\n\nfunc TestPing(t *testing.T) { if Ping() != \"pong\" { t.Fail() } }\n",
    )
    .unwrap();
    let base = commit_all(dir.path(), "base");

    let go = GoAdapter;
    let generic = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&go, &generic];
    let cfg = CutlineConfig::default();

    // Edit `pkg/math/math.go` -> runs `pkg/math` + `pkg/api`, skips `pkg/unrelated`
    fs::write(
        dir.path().join("pkg/math/math.go"),
        "package math\n\nfunc Square(x int) int { return x * x + 0 }\n",
    )
    .unwrap();
    let edit_rev = commit_all(dir.path(), "edit math");
    let plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &base,
        head_rev: &edit_rev,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(plan.mode, SelectionMode::Selected);
    let files: std::collections::BTreeSet<&str> = plan
        .selected_tests
        .iter()
        .map(|t| t.file.as_str())
        .collect();
    assert!(files.contains("pkg/math/math_test.go"));
    assert!(files.contains("pkg/api/api_test.go"));
    assert!(!files.contains("pkg/unrelated/other_test.go"));

    // Verify generated `go test` command actually runs and passes on real Go toolchain!
    assert_eq!(plan.commands.len(), 1);
    assert_eq!(plan.commands[0].program, "go");
    let status = Command::new(&plan.commands[0].program)
        .args(&plan.commands[0].args)
        .current_dir(dir.path())
        .status()
        .unwrap();
    assert!(status.success(), "generated go test command must pass");
}

#[test]
fn w1a_workspace_scoped_fallback_isolated_foreign_dir_and_ancestor_cache() {
    // Verifies Gen 1.5 invariants:
    // 1. Nested lockfile (`web/pnpm-lock.yaml`) or unadapted asset (`web/src/i18n/en.json`)
    //    widens ONLY `web` (PackageFallback), leaving `server` untouched.
    // 2. Editing an isolated foreign subproject (`mobile/pubspec.yaml` + `mobile/lib/app.dart`)
    //    records `UnadaptedDirectory` without nuking `web` or `server`.
    // 3. Ancestor-aware incremental cache hits across advancing commits and matches a cold build.
    let dir = tempdir().unwrap();
    init_git_repo(dir.path());

    fs::create_dir_all(dir.path().join("web/src/i18n")).unwrap();
    fs::create_dir_all(dir.path().join("server/src")).unwrap();
    fs::create_dir_all(dir.path().join("mobile/lib")).unwrap();

    fs::write(
        dir.path().join("web/package.json"),
        r#"{"name":"web","devDependencies":{"vitest":"^2.0.0"}}"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("web/pnpm-lock.yaml"),
        "lockfileVersion: 9\n",
    )
    .unwrap();
    fs::write(dir.path().join("web/src/i18n/en.json"), r#"{"ok":"OK"}"#).unwrap();
    fs::write(
        dir.path().join("web/src/math.ts"),
        "export function double(n: number) { return n * 2; }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("web/src/math.spec.ts"),
        "import { double } from './math';\nit('doubles', () => { expect(double(2)).toBe(4); });\n",
    )
    .unwrap();

    fs::write(
        dir.path().join("server/package.json"),
        r#"{"name":"server","devDependencies":{"vitest":"^2.0.0"}}"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("server/src/health.ts"),
        "export function healthy() { return true; }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("server/src/health.spec.ts"),
        "import { healthy } from './health';\nit('healthy', () => { expect(healthy()).toBe(true); });\n",
    )
    .unwrap();

    fs::write(dir.path().join("mobile/pubspec.yaml"), "name: mobile\n").unwrap();
    fs::write(dir.path().join("mobile/lib/app.dart"), "void main() {}\n").unwrap();

    let c0 = commit_all(dir.path(), "initial monorepo");

    // Commit 1: edit web/src/i18n/en.json -> PackageFallback on `web` ONLY (not `server`).
    fs::write(dir.path().join("web/src/i18n/en.json"), r#"{"ok":"Okay"}"#).unwrap();
    let c1 = commit_all(dir.path(), "update web i18n");

    // Commit 2: edit web/pnpm-lock.yaml -> PackageFallback on `web` ONLY (not FullFallback).
    fs::write(
        dir.path().join("web/pnpm-lock.yaml"),
        "lockfileVersion: 9\n# bumped\n",
    )
    .unwrap();
    let c2 = commit_all(dir.path(), "bump web lockfile");

    // Commit 3: edit mobile/lib/app.dart -> isolated foreign subproject, 0 TS tests selected.
    fs::write(
        dir.path().join("mobile/lib/app.dart"),
        "void main() { print('hi'); }\n",
    )
    .unwrap();
    let c3 = commit_all(dir.path(), "edit flutter app");

    // Commit 4: edit web/src/math.ts -> ancestor cache seeded at c0 MUST hit incrementally at c4!
    fs::write(
        dir.path().join("web/src/math.ts"),
        "export function double(n: number) { return n + n; }\n",
    )
    .unwrap();
    let c4 = commit_all(dir.path(), "edit web math");

    let ts = TypeScriptAdapter;
    let generic = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&ts, &generic];
    let cfg = CutlineConfig::default();
    let cache_path = dir.path().join(".cutline/graph.bin.zst");

    // Seed cache at c0..c1
    let p1 = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &c0,
        head_rev: &c1,
        cache_path: Some(cache_path.clone()),
        update_cache: true,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(p1.mode, SelectionMode::PackageFallback);
    assert_eq!(p1.fallback_packages, vec![PackageId::new("web")]);
    assert!(
        p1.selected_tests
            .iter()
            .all(|t| t.package.as_str() == "web")
    );
    assert!(!p1.cache_hit);

    // c1..c2 (nested lockfile): PackageFallback on `web` only + ancestor cache HIT!
    let p2 = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &c1,
        head_rev: &c2,
        cache_path: Some(cache_path.clone()),
        update_cache: true,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(p2.mode, SelectionMode::PackageFallback);
    assert_eq!(p2.fallback_packages, vec![PackageId::new("web")]);
    assert!(p2.cache_hit);

    // c2..c3 (Flutter mobile): isolated foreign subproject -> Selected with 0 TS tests + UnadaptedDirectory reason.
    let p3 = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &c2,
        head_rev: &c3,
        cache_path: Some(cache_path.clone()),
        update_cache: false, // deliberately keep cache at c2 to prove multi-commit ancestor jump to c4!
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(p3.mode, SelectionMode::Selected);
    assert!(p3.selected_tests.is_empty());
    assert!(p3.fallback_reasons.iter().any(|r| matches!(
        r,
        FallbackReason::UnadaptedDirectory { path } if path.as_str() == "mobile/lib/app.dart"
    )));

    // c3..c4 with cache still sitting at c2 (2 commits behind!): must hit incrementally and match cold build.
    let p4_warm = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &c3,
        head_rev: &c4,
        cache_path: Some(cache_path),
        update_cache: true,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    let p4_cold = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &c3,
        head_rev: &c4,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert!(p4_warm.cache_hit);
    assert!(p4_warm.cache_delta_files >= 2);
    assert_eq!(p4_warm.mode, SelectionMode::Selected);
    assert_eq!(p4_warm.selected_tests, p4_cold.selected_tests);
    assert_eq!(p4_warm.selected_tests.len(), 1);
    assert_eq!(
        p4_warm.selected_tests[0].file.as_str(),
        "web/src/math.spec.ts"
    );
}

#[test]
fn w1b_gen2_coverage_selects_http_e2e_test_only_on_covered_line_change() {
    use cutline_core::coverage_report::{merge_into_coverage_index, parse_coverage_py_json};
    use cutline_core::snapshot_store::{CacheLoadOutcome, CoverageIndex, SnapshotStore};

    let dir = tempdir().unwrap();
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("src/app")).unwrap();
    fs::create_dir_all(dir.path().join("tests")).unwrap();
    fs::write(
        dir.path().join("pyproject.toml"),
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/app/routes.py"),
        "def handle_albums():\n    return {'albums': []}\n\ndef handle_health():\n    return {'ok': True}\n",
    )
    .unwrap();
    // E2E test calls the HTTP server dynamically — ZERO static import of `routes.py`!
    fs::write(
        dir.path().join("tests/test_e2e.py"),
        "def test_albums_http():\n    assert True\n",
    )
    .unwrap();
    let base = commit_all(dir.path(), "base");

    let py = PythonAdapter;
    let generic = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&py, &generic];
    let cfg = CutlineConfig::default();
    let cache_dir = tempdir().unwrap();
    let cache_path = cache_dir.path().join("graph.bin.zst");

    // Seed graph cache at `base`, then ingest coverage.py JSON mapping lines 1-2 -> test_albums_http.
    let _ = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &base,
        head_rev: &base,
        cache_path: Some(cache_path.clone()),
        update_cache: true,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();

    let mut snap = match SnapshotStore::load(&cache_path) {
        CacheLoadOutcome::Loaded(s) => s,
        other => panic!("expected loaded snapshot, got {other:?}"),
    };
    let discovered: Vec<TestUnit> = snap
        .fragments
        .values()
        .flat_map(|f| f.tests.iter().cloned())
        .collect();
    let hits = parse_coverage_py_json(
        r#"{"files":{"src/app/routes.py":{"contexts":{"1":["tests/test_e2e.py::test_albums_http|run"],"2":["tests/test_e2e.py::test_albums_http|run"]}}}}"#,
    )
    .unwrap();
    let mut cov_idx = CoverageIndex {
        coverage_rev: Some(base.clone()),
        spans_by_file: std::collections::BTreeMap::new(),
    };
    let stats = merge_into_coverage_index(&mut cov_idx, &hits, &discovered);
    assert_eq!(stats.matched_hits, 2);
    snap.coverage_index = Some(cov_idx);
    SnapshotStore::save(&cache_path, &snap).unwrap();

    // Commit 1: edit UNCOVERED line 5 (`handle_health`) -> 0 coverage hits (base == coverage_rev!).
    fs::write(
        dir.path().join("src/app/routes.py"),
        "def handle_albums():\n    return {'albums': []}\n\ndef handle_health():\n    return {'ok': 'yes'}\n",
    )
    .unwrap();
    let c_uncovered = commit_all(dir.path(), "edit uncovered route");

    let miss_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &base,
        head_rev: &c_uncovered,
        cache_path: Some(cache_path.clone()),
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(miss_plan.coverage_hits, 0);
    assert!(miss_plan.selected_tests.is_empty());

    // Commit 2: insert 3 blank/comment lines ABOVE `handle_albums` AND edit `handle_albums`!
    // Base-side hunk alignment against `base` MUST still hit line 2 despite the +3 head shift.
    fs::write(
        dir.path().join("src/app/routes.py"),
        "# header 1\n# header 2\n# header 3\ndef handle_albums():\n    return {'albums': [1]}\n\ndef handle_health():\n    return {'ok': 'yes'}\n",
    )
    .unwrap();
    let c_covered = commit_all(dir.path(), "insert lines and edit covered route");

    let hit_plan = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &base,
        head_rev: &c_covered,
        cache_path: Some(cache_path),
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(hit_plan.coverage_hits, 1);
    assert_eq!(hit_plan.selected_tests.len(), 1);
    assert_eq!(
        hit_plan.selected_tests[0].symbol_name.as_deref(),
        Some("test_albums_http")
    );
}

#[test]
fn w1c_boulder_split_commands_never_coalesce_to_whole_file_in_ts_or_python() {
    use cutline_core::adapter_contract::AdapterMatch;
    use std::collections::BTreeMap;

    let boulder_ts = RepoRelPath::parse("web/src/boulder.spec.ts").unwrap();
    let ts_ws = AdapterMatch {
        adapter_id: "ts".to_owned(),
        workspace_root: RepoRelPath::parse("web").unwrap(),
        package_id: PackageId::new("web"),
        runner: "vitest".to_owned(),
        metadata: BTreeMap::from([("package_manager".to_owned(), "pnpm".to_owned())]),
    };
    let all_ts: Vec<TestUnit> = (0..60)
        .map(|i| TestUnit {
            id: TestId::new("ts", &boulder_ts, &format!("Suite > handles case ({i})")),
            adapter: "ts".to_owned(),
            package: PackageId::new("web"),
            file: boulder_ts.clone(),
            symbol_name: Some(format!("Suite > handles case ({i})")),
            filter_token: format!("Suite > handles case ({i})"),
        })
        .collect();
    let shard1_ts = &all_ts[0..30];
    let ts = TypeScriptAdapter;
    let opts = CommandBuildOptions::with_no_coalesce([boulder_ts]);
    let specs = ts
        .build_run_command(&ts_ws, shard1_ts, &all_ts, &opts, &CutlineConfig::default())
        .unwrap();
    assert!(!specs.is_empty());
    assert!(specs.iter().all(|s| !s.coalesced_to_files));
    assert!(specs[0].args.iter().any(|a| a == "-t"));
    // Matches both Jest/Vitest <5 (`Suite handles case (0)`) and Vitest v5 (`Suite > handles case (0)`).
    let regex_arg = specs[0]
        .args
        .windows(2)
        .find(|w| w[0] == "-t")
        .map(|w| w[1].as_str())
        .unwrap();
    assert!(regex_arg.contains(r"Suite\s+(?:>\s+)?handles case \(0\)"));
    assert!(!regex_arg.contains(r"handles case \(59\)"));

    // Verify Python adapter never coalesces a boulder file even when > coalesce_max_names (50).
    let boulder_py = RepoRelPath::parse("tests/test_boulder.py").unwrap();
    let py_ws = AdapterMatch {
        adapter_id: "python".to_owned(),
        workspace_root: RepoRelPath::repo_root_marker(),
        package_id: PackageId::new("app"),
        runner: "pytest".to_owned(),
        metadata: BTreeMap::new(),
    };
    let all_py: Vec<TestUnit> = (0..80)
        .map(|i| TestUnit {
            id: TestId::new("python", &boulder_py, &format!("test_case_{i}")),
            adapter: "python".to_owned(),
            package: PackageId::new("app"),
            file: boulder_py.clone(),
            symbol_name: Some(format!("test_case_{i}")),
            filter_token: format!("tests/test_boulder.py::test_case_{i}"),
        })
        .collect();
    let shard1_py = &all_py[0..60]; // 60 > default coalesce_max_names (50)!
    let py = PythonAdapter;
    let py_opts = CommandBuildOptions::with_no_coalesce([boulder_py]);
    let py_specs = py
        .build_run_command(
            &py_ws,
            shard1_py,
            &all_py,
            &py_opts,
            &CutlineConfig::default(),
        )
        .unwrap();
    assert!(!py_specs.is_empty());
    assert!(py_specs.iter().all(|s| !s.coalesced_to_files));
    assert!(
        py_specs[0]
            .args
            .iter()
            .any(|a| a == "tests/test_boulder.py::test_case_0")
    );
    assert!(
        !py_specs
            .iter()
            .flat_map(|s| s.args.iter())
            .any(|a| a == "tests/test_boulder.py")
    );
}

#[test]
fn w2_matrix_exec_and_replay_ablation_with_100pct_bug_recall_and_worktree_cleanup() {
    use cutline_core::matrix_report::MatrixMode;
    use cutline_matrix::{MatrixModule, MatrixRequest, MatrixTargetSpec, PrSpec, run_matrix};
    use cutline_shard::{ShardPackOptions, ShardSizing};

    let dir = tempdir().unwrap();
    init_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("pkg/math")).unwrap();
    fs::create_dir_all(dir.path().join("pkg/other")).unwrap();
    fs::write(
        dir.path().join("go.mod"),
        "module example.com/matrixdemo\n\ngo 1.24\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pkg/math/math.go"),
        "package math\n\nfunc Double(x int) int { return x * 2 }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pkg/math/math_test.go"),
        "package math\n\nimport \"testing\"\n\nfunc TestDouble(t *testing.T) { if Double(3) != 6 { t.Fatal(\"bad\") } }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pkg/other/other.go"),
        "package other\n\nfunc One() int { return 1 }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pkg/other/other_test.go"),
        "package other\n\nimport \"testing\"\n\nfunc TestOne(t *testing.T) { if One() != 1 { t.Fatal(\"bad\") } }\n",
    )
    .unwrap();
    let c0 = commit_all(dir.path(), "base");

    // PR 1: passing localised change to `pkg/math/math.go`
    fs::write(
        dir.path().join("pkg/math/math.go"),
        "package math\n\nfunc Double(x int) int { return x + x }\n",
    )
    .unwrap();
    let c1 = commit_all(dir.path(), "passing localised edit");

    // PR 2: 0-test-file bug regression in `pkg/math/math.go` (Double returns x * 3!)
    fs::write(
        dir.path().join("pkg/math/math.go"),
        "package math\n\nfunc Double(x int) int { return x * 3 }\n",
    )
    .unwrap();
    let c2 = commit_all(dir.path(), "buggy regression");

    let go = GoAdapter;
    let generic = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&go, &generic];
    let cfg = CutlineConfig::default();
    let cache_dir = tempdir().unwrap();
    let cache_path = cache_dir.path().join("graph.bin.zst");

    let prs = vec![
        PrSpec {
            base_rev: c0.clone(),
            head_rev: c1.clone(),
            label: "PR1 passing".to_owned(),
        },
        PrSpec {
            base_rev: c1,
            head_rev: c2,
            label: "PR2 bug regression".to_owned(),
        },
    ];

    // 1. Live `exec` mode across `2^2 = 4` combos!
    let exec_report = run_matrix(&MatrixRequest {
        repo_root: dir.path(),
        repo_id: "matrixdemo".to_owned(),
        prs: prs.clone(),
        modules: vec![MatrixModule::Tia, MatrixModule::Shard],
        target_spec: MatrixTargetSpec::PowerSet,
        mode: MatrixMode::Exec,
        package_filter: None,
        cache_path: Some(cache_path.clone()),
        timings_path: None,
        checkpoint_path: None,
        stream_events: false,
        shard_sizing: ShardSizing::Fixed(2),
        shard_options: ShardPackOptions::default(),
        max_runs: 50,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();

    assert_eq!(exec_report.summary_rows.len(), 4);
    assert!(exec_report.disqualified_combos.is_empty());
    let tia_row = exec_report
        .summary_rows
        .iter()
        .find(|r| r.combo == "tia")
        .unwrap();
    assert_eq!(tia_row.failing_prs_total, 1);
    assert_eq!(tia_row.failing_prs_caught, 1);
    assert_eq!(tia_row.failing_pr_recall_pct, Some(100.0));
    assert!(tia_row.avg_reduction_pct >= 49.0);
    // Every live combo must record exact subprocess commands executed.
    assert!(!exec_report.prs[0].cells["tia"].commands_executed.is_empty());
    // RAII worktree cleanup check: only the main working tree may remain.
    let wt_list = git(dir.path(), &["worktree", "list", "--porcelain"]);
    assert_eq!(
        wt_list.matches("worktree ").count(),
        1,
        "leaked git worktree: {wt_list}"
    );

    // 2. Fast `replay` mode must reuse the cached graph incrementally!
    let replay_report = run_matrix(&MatrixRequest {
        repo_root: dir.path(),
        repo_id: "matrixdemo".to_owned(),
        prs,
        modules: vec![MatrixModule::Tia, MatrixModule::Shard],
        target_spec: MatrixTargetSpec::PowerSet,
        mode: MatrixMode::Replay,
        package_filter: None,
        cache_path: Some(cache_path),
        timings_path: None,
        checkpoint_path: None,
        stream_events: false,
        shard_sizing: ShardSizing::Fixed(2),
        shard_options: ShardPackOptions::default(),
        max_runs: 50,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(replay_report.summary_rows.len(), 4);
    assert!(replay_report.prs[1].cells["tia"].cache_hit);
    assert_eq!(
        replay_report.timing_provenance,
        cutline_core::matrix_report::TimingProvenance::StaticOnly
    );
    assert_eq!(replay_report.safe_winner, None);
    assert_eq!(replay_report.prs[0].cells["tia"].wall_clock_ms, None);
    assert_eq!(
        replay_report.prs[0].cells["tia+shard"].predicted_skew_ratio,
        None
    );
}

// Guarded invariant: `cutline scope` computes transitive workspace packages via manifest deps,
// skips untouched sibling crates, gates doc-only PRs (`should_run_ci = false`), and stays
// completely independent of `cutline tia`.
#[test]
fn cutline_scope_and_smart_fallbacks_end_to_end() {
    use cutline_core::scope_plan::{ScopeMode, ScopeTarget};
    use cutline_scope::{ScopeRequest, analyse_scope};

    let dir = tempdir().unwrap();
    git(dir.path(), &["init"]);
    git(dir.path(), &["config", "user.email", "test@cutline.dev"]);
    git(dir.path(), &["config", "user.name", "Cutline Test"]);

    fs::create_dir_all(dir.path().join("crates/core/src")).unwrap();
    fs::create_dir_all(dir.path().join("crates/api/src")).unwrap();
    fs::create_dir_all(dir.path().join("crates/unrelated/src")).unwrap();
    fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
    fs::create_dir_all(dir.path().join("crates/core/tests")).unwrap();

    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/core\", \"crates/api\", \"crates/unrelated\"]\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("crates/core/Cargo.toml"),
        "[package]\nname = \"ws-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("crates/api/Cargo.toml"),
        "[package]\nname = \"ws-api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nws-core = { path = \"../core\" }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("crates/unrelated/Cargo.toml"),
        "[package]\nname = \"ws-unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("crates/core/src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[cfg(test)]\nmod t { #[test] fn ok() { assert_eq!(super::add(1, 2), 3); } }\n",
    )
    .unwrap();
    // Macro-only integration test (reproduces ripgrep `tests/feature.rs` `rgtest!(...);` class!)
    fs::write(
        dir.path().join("crates/core/tests/macro_it.rs"),
        "macro_rules! mytest { ($name:ident) => { #[test] fn $name() {} }; }\nmytest!(first_case);\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("crates/api/src/lib.rs"),
        "pub fn call() -> i32 { ws_core::add(2, 3) }\n#[cfg(test)]\nmod t { #[test] fn ok() { assert_eq!(super::call(), 5); } }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("crates/unrelated/src/lib.rs"),
        "pub fn solo() -> i32 { 42 }\n#[cfg(test)]\nmod t { #[test] fn ok() { assert_eq!(super::solo(), 42); } }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join(".github/workflows/release.yml"),
        "name: Release\non:\n  release:\n    types: [published]\n  workflow_dispatch:\njobs:\n  pub:\n    runs-on: ubuntu-latest\n",
    )
    .unwrap();
    fs::write(dir.path().join("README.md"), "# Demo\n").unwrap();

    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-m", "initial"]);
    let c0 = git(dir.path(), &["rev-parse", "HEAD"]);

    // Commit 1: edit ws-core -> scope must select ws-core + ws-api and skip ws-unrelated!
    fs::write(
        dir.path().join("crates/core/src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b + 0 }\n#[cfg(test)]\nmod t { #[test] fn ok() { assert_eq!(super::add(1, 2), 3); } }\n",
    )
    .unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-m", "edit ws-core"]);
    let c1 = git(dir.path(), &["rev-parse", "HEAD"]);

    // Commit 2: edit release.yml (non-PR workflow) + README.md -> zero fallback, should_run_ci = false!
    fs::write(
        dir.path().join(".github/workflows/release.yml"),
        "name: Release v2\non:\n  release:\n    types: [published]\n  workflow_dispatch:\njobs:\n  pub:\n    runs-on: ubuntu-latest\n",
    )
    .unwrap();
    fs::write(dir.path().join("README.md"), "# Demo updated\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(
        dir.path(),
        &["commit", "-m", "update release workflow and readme"],
    );
    let c2 = git(dir.path(), &["rev-parse", "HEAD"]);

    // Commit 3: edit macro-only integration test `crates/core/tests/macro_it.rs` (ripgrep class!)
    fs::write(
        dir.path().join("crates/core/tests/macro_it.rs"),
        "macro_rules! mytest { ($name:ident) => { #[test] fn $name() {} }; }\nmytest!(first_case);\nmytest!(second_case);\n",
    )
    .unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-m", "add macro integration test"]);
    let c3 = git(dir.path(), &["rev-parse", "HEAD"]);

    let rust_adapter = RustAdapter;
    let generic_adapter = GenericFallbackAdapter;
    let adapters: Vec<&dyn LanguageAdapter> = vec![&rust_adapter, &generic_adapter];
    let cfg = CutlineConfig::default();

    // 1. Scope on c0..c1 selects ws-core + ws-api and skips ws-unrelated.
    let scope1 = analyse_scope(&ScopeRequest {
        repo_root: dir.path(),
        base_rev: &c0,
        head_rev: &c1,
        target: ScopeTarget::Build,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(scope1.mode, ScopeMode::Scoped);
    assert!(scope1.should_run_ci);
    assert_eq!(scope1.total_packages, 3);
    assert_eq!(scope1.affected_packages.len(), 2);
    assert!(
        scope1
            .affected_packages
            .iter()
            .any(|p| p.as_str() == "ws-core")
    );
    assert!(
        scope1
            .affected_packages
            .iter()
            .any(|p| p.as_str() == "ws-api")
    );
    assert!(
        !scope1
            .affected_packages
            .iter()
            .any(|p| p.as_str() == "ws-unrelated")
    );

    // 2. Unrelated release workflow + README triggers zero fallback and gates CI off.
    let scope2 = analyse_scope(&ScopeRequest {
        repo_root: dir.path(),
        base_rev: &c1,
        head_rev: &c2,
        target: ScopeTarget::All,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(scope2.mode, ScopeMode::Scoped);
    assert!(!scope2.should_run_ci);
    assert!(scope2.affected_packages.is_empty());

    let tia2 = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &c1,
        head_rev: &c2,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(tia2.mode, SelectionMode::Selected);
    assert!(tia2.selected_tests.is_empty());

    // 3. Macro-only Rust integration test edit is NEVER marked no-op (fixes ripgrep 3e85c6c1 class).
    let tia3 = analyse_impact(&AnalyseRequest {
        repo_root: dir.path(),
        base_rev: &c2,
        head_rev: &c3,
        cache_path: None,
        update_cache: false,
        package_filter: None,
        workflow_file: None,
        config: &cfg,
        adapters: &adapters,
    })
    .unwrap();
    assert_eq!(tia3.mode, SelectionMode::Selected);
    assert!(
        tia3.selected_tests
            .iter()
            .any(|t| t.file.as_str() == "crates/core/tests/macro_it.rs"),
        "macro-only integration test must be selected, got: {:?}",
        tia3.selected_tests
    );
}
