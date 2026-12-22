use cutline_core::adapter_contract::{AdapterError, AdapterMatch};
use cutline_core::identifiers::{PackageId, RepoRelPath};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Discovers runnable TypeScript/JavaScript test workspaces (`vitest` or `jest`) under `repo_root`,
/// capturing package manager, runner config flags, and `tsconfig.json` path aliases.
pub fn detect_js_workspaces(repo_root: &Path) -> Result<Vec<AdapterMatch>, AdapterError> {
    let mut matches = Vec::new();
    walk_package_jsons(repo_root, repo_root, 0, &mut matches)?;
    matches.sort_by(|a, b| a.workspace_root.cmp(&b.workspace_root));
    Ok(matches)
}

fn walk_package_jsons(
    repo_root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<AdapterMatch>,
) -> Result<(), AdapterError> {
    if depth > 3 {
        return Ok(());
    }

    let pkg_json = dir.join("package.json");
    if pkg_json.exists()
        && let Some(matched) = inspect_package_json(repo_root, dir, &pkg_json)?
    {
        out.push(matched);
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            "node_modules"
                | ".git"
                | "dist"
                | "build"
                | "target"
                | ".next"
                | ".cutline"
                | "coverage"
                | "fixtures"
                | "benchmarks"
        ) {
            continue;
        }
        walk_package_jsons(repo_root, &path, depth + 1, out)?;
    }

    Ok(())
}

fn inspect_package_json(
    repo_root: &Path,
    dir: &Path,
    pkg_json_path: &Path,
) -> Result<Option<AdapterMatch>, AdapterError> {
    let raw = fs::read_to_string(pkg_json_path).map_err(|err| AdapterError::Io {
        adapter: "ts".to_owned(),
        message: format!("failed reading {}: {err}", pkg_json_path.display()),
    })?;
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(None);
    };

    let has_dep = |dep_name: &str| {
        ["devDependencies", "dependencies"]
            .iter()
            .any(|section| val.get(*section).and_then(|d| d.get(dep_name)).is_some())
    };
    let test_script = val
        .get("scripts")
        .and_then(|s| s.get("test"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            val.get("scripts")
                .and_then(|s| s.get("test:unit"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("");

    let all_scripts_text: String = val
        .get("scripts")
        .and_then(|s| s.as_object())
        .map(|map| {
            map.values()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();

    let runner = if has_dep("vitest") || test_script.contains("vitest") {
        "vitest"
    } else if has_dep("jest") || test_script.contains("jest") {
        "jest"
    } else if has_dep("borp")
        || all_scripts_text.contains("node --test")
        || all_scripts_text.contains("borp")
    {
        "node-test"
    } else {
        return Ok(None);
    };

    let workspace_root = if dir == repo_root {
        RepoRelPath::repo_root_marker()
    } else {
        match RepoRelPath::from_fs_path(repo_root, dir) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        }
    };

    let pkg_name = val
        .get("name")
        .and_then(|n| n.as_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| workspace_root.as_str().to_owned());

    let pkg_manager = detect_package_manager(repo_root, dir);
    let mut metadata = BTreeMap::new();
    metadata.insert("package_manager".to_owned(), pkg_manager.to_owned());
    metadata.insert("test_script".to_owned(), test_script.to_owned());

    if let Some(config_arg) = extract_config_flag(test_script) {
        if let Some(include_globs) = extract_vitest_include_globs(dir, &config_arg) {
            metadata.insert("test_include_globs".to_owned(), include_globs.join(";"));
        }
        if let Some(setup_files) = extract_vitest_setup_files(dir, &config_arg) {
            metadata.insert("setup_files".to_owned(), setup_files.join(";"));
        }
        metadata.insert("runner_config".to_owned(), config_arg);
    } else {
        for default_cfg in [
            "vitest.config.ts",
            "vitest.config.mts",
            "vitest.config.mjs",
            "vitest.config.js",
            "vite.config.ts",
            "vite.config.mts",
            "vite.config.mjs",
            "vite.config.js",
        ] {
            if let Some(include_globs) = extract_vitest_include_globs(dir, default_cfg) {
                metadata.insert("test_include_globs".to_owned(), include_globs.join(";"));
                if let Some(setup_files) = extract_vitest_setup_files(dir, default_cfg) {
                    metadata.insert("setup_files".to_owned(), setup_files.join(";"));
                }
                break;
            }
        }
    }

    let mut path_pairs: Vec<String> = Vec::new();
    if let Some((base_url, paths_encoded)) = load_tsconfig_paths(dir) {
        if let Some(base) = base_url {
            metadata.insert("tsconfig_base_url".to_owned(), base);
        }
        if !paths_encoded.is_empty() {
            path_pairs.extend(paths_encoded.split(';').map(ToOwned::to_owned));
        }
    }

    // Standard Node.js package.json `"imports"` subpath mappings (e.g. `"#lib/*": "./src/lib/*"`)
    if let Some(imports_obj) = val.get("imports").and_then(|v| v.as_object()) {
        for (alias, target) in imports_obj {
            if let Some(target_str) = target.as_str() {
                path_pairs.push(format!("{alias}={target_str}"));
            }
        }
    }

    // Standard SvelteKit `$lib` alias when `@sveltejs/kit` is a dependency
    if has_dep("@sveltejs/kit") && dir.join("src/lib").is_dir() {
        path_pairs.push("$lib/*=./src/lib/*".to_owned());
        path_pairs.push("$lib=./src/lib/index".to_owned());
    }

    if !path_pairs.is_empty() {
        metadata.insert("tsconfig_paths".to_owned(), path_pairs.join(";"));
    }

    Ok(Some(AdapterMatch {
        adapter_id: "ts".to_owned(),
        workspace_root,
        package_id: PackageId::new(pkg_name),
        runner: runner.to_owned(),
        metadata,
    }))
}

fn detect_package_manager(repo_root: &Path, dir: &Path) -> &'static str {
    if dir.join("pnpm-lock.yaml").exists() || repo_root.join("pnpm-lock.yaml").exists() {
        "pnpm"
    } else if dir.join("yarn.lock").exists() || repo_root.join("yarn.lock").exists() {
        "yarn"
    } else {
        "npm"
    }
}

fn extract_config_flag(script: &str) -> Option<String> {
    let tokens: Vec<&str> = script.split_whitespace().collect();
    for (idx, token) in tokens.iter().enumerate() {
        if (*token == "--config" || *token == "-c")
            && let Some(val) = tokens.get(idx + 1)
        {
            return Some((*val).to_owned());
        }
        if let Some(rest) = token.strip_prefix("--config=") {
            return Some(rest.to_owned());
        }
    }
    None
}

/// Extracts top-level `test.include: [...]` glob patterns from a Vitest config file so unit
/// suites do not accidentally pull in sibling `medium` or `e2e` test directories.
fn extract_vitest_include_globs(dir: &Path, config_rel: &str) -> Option<Vec<String>> {
    let raw = fs::read_to_string(dir.join(config_rel)).ok()?;
    let test_idx = raw.find("test:")?;
    let after_test = &raw[test_idx..];
    // Stop before `coverage:` so coverage include globs are never mistaken for test include globs.
    let scope = match after_test.find("coverage:") {
        Some(cov_idx) => &after_test[..cov_idx],
        None => after_test,
    };
    extract_js_string_array_prop(scope, "include:")
}

fn extract_vitest_setup_files(dir: &Path, config_rel: &str) -> Option<Vec<String>> {
    let raw = fs::read_to_string(dir.join(config_rel)).ok()?;
    let test_idx = raw.find("test:")?;
    extract_js_string_array_prop(&raw[test_idx..], "setupFiles:")
}

fn extract_js_string_array_prop(scope: &str, key: &str) -> Option<Vec<String>> {
    let key_idx = scope.find(key)?;
    let after_key = &scope[key_idx..];
    let open = after_key.find('[')?;
    // Scan for the matching `]` while respecting string literals so glob character classes like
    // `'**/__tests__/**/*.spec.[tj]s'` do not prematurely terminate the JS array literal.
    let bytes = after_key.as_bytes();
    let mut quote: Option<u8> = None;
    let mut bracket_depth = 0usize;
    let mut close: Option<usize> = None;
    let mut i = open;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'\'' | b'"' | b'`' => quote = Some(b),
                b'[' => bracket_depth += 1,
                b']' => {
                    bracket_depth = bracket_depth.saturating_sub(1);
                    if bracket_depth == 0 {
                        close = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    let close = close?;
    let inner = &after_key[open + 1..close];
    let mut items = Vec::new();
    let mut current = String::new();
    let mut brace_depth = 0usize;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if let Some(q) = in_quote {
            if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            current.push(ch);
            continue;
        }
        match ch {
            '\'' | '"' | '`' => {
                in_quote = Some(ch);
                current.push(ch);
            }
            '{' => {
                brace_depth += 1;
                current.push(ch);
            }
            '}' => {
                brace_depth = brace_depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if brace_depth == 0 => {
                let cleaned = current
                    .trim()
                    .trim_matches(|c| matches!(c, '\'' | '"' | '`'))
                    .trim_start_matches("./");
                if !cleaned.is_empty() {
                    items.push(cleaned.to_owned());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let cleaned = current
        .trim()
        .trim_matches(|c| matches!(c, '\'' | '"' | '`'))
        .trim_start_matches("./");
    if !cleaned.is_empty() {
        items.push(cleaned.to_owned());
    }
    if items.is_empty() { None } else { Some(items) }
}

/// Parses `tsconfig.json` (tolerating JSONC `//` comments and trailing commas) for `baseUrl` & `paths`.
fn load_tsconfig_paths(dir: &Path) -> Option<(Option<String>, String)> {
    let tsconfig = dir.join("tsconfig.json");
    let raw = fs::read_to_string(tsconfig).ok()?;
    let stripped = strip_jsonc_comments_and_trailing_commas(&raw);
    let val: serde_json::Value = serde_json::from_str(&stripped).ok()?;
    let compiler = val.get("compilerOptions")?;
    let base_url = compiler
        .get("baseUrl")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);

    let mut pairs = Vec::new();
    if let Some(paths_obj) = compiler.get("paths").and_then(|v| v.as_object()) {
        for (alias, targets) in paths_obj {
            if let Some(arr) = targets.as_array() {
                for t in arr {
                    if let Some(target_str) = t.as_str() {
                        pairs.push(format!("{alias}={target_str}"));
                    }
                }
            }
        }
    }
    Some((base_url, pairs.join(";")))
}

fn strip_jsonc_comments_and_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        let ch = bytes[i] as char;
        if in_string {
            out.push(ch);
            if ch == '\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i] as char);
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        out.push(ch);
        i += 1;
    }

    // Remove trailing commas before `}` or `]`.
    let mut cleaned = String::with_capacity(out.len());
    let chars: Vec<char> = out.chars().collect();
    let mut idx = 0;
    while idx < chars.len() {
        if chars[idx] == ',' {
            let mut lookahead = idx + 1;
            while lookahead < chars.len() && chars[lookahead].is_whitespace() {
                lookahead += 1;
            }
            if lookahead < chars.len() && matches!(chars[lookahead], '}' | ']') {
                idx += 1;
                continue;
            }
        }
        cleaned.push(chars[idx]);
        idx += 1;
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    // Guards against JS glob character classes (`[tj]s`) truncating `include: [...]` parsing
    // and verifies native `node --test` / `borp` workspace detection.
    #[test]
    fn parses_glob_character_classes_and_detects_node_test_runner() {
        let globs = extract_js_string_array_prop(
            "test: { include: ['**/__tests__/**/*.spec.[tj]s', 'src/*.test.[jt]sx'] }",
            "include:",
        )
        .unwrap();
        assert_eq!(
            globs,
            vec!["**/__tests__/**/*.spec.[tj]s", "src/*.test.[jt]sx"]
        );

        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"fastify-like","devDependencies":{"borp":"^0.15.0"},"scripts":{"unit":"borp -p 'test/**/*.test.js'"}}"#,
        )
        .unwrap();
        let found = detect_js_workspaces(dir.path()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].runner, "node-test");
    }
}
