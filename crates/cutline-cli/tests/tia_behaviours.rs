#![allow(clippy::unwrap_used)]

use cutline_adapter_generic::GenericFallbackAdapter;
use cutline_adapter_go::GoAdapter;
use cutline_adapter_python::PythonAdapter;
use cutline_adapter_rust::RustAdapter;
use cutline_adapter_ts::TypeScriptAdapter;
use cutline_core::adapter_contract::LanguageAdapter;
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
        .build_run_command(&ws, &tests, &tests, false, &cfg)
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
