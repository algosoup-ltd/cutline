use cutline_core::adapter_contract::AdapterMatch;
use cutline_core::identifiers::RepoRelPath;
use std::path::Path;

const PROBE_EXTENSIONS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".svelte",
];

/// Outcome of resolving a TypeScript/JavaScript import specifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TsImportResolution {
    Resolved(RepoRelPath),
    External,
    UnresolvedLocal,
}

/// Resolves TypeScript/JavaScript import specifiers (relative paths, `.js`->`.ts` ESM mapping,
/// `index.ts` barrel files, and `tsconfig.json` `paths` / `baseUrl` aliases) to a repository path.
pub fn resolve_ts_import(
    repo_root: &Path,
    workspace: &AdapterMatch,
    importer: &RepoRelPath,
    specifier: &str,
) -> TsImportResolution {
    let spec = specifier.trim();
    if spec.is_empty() || spec.starts_with("node:") {
        return TsImportResolution::External;
    }

    // 1. Relative specifier (`./foo`, `../bar`, `.`)
    if spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../") {
        let base_target = if spec == "." {
            importer.parent_dir()
        } else {
            importer.resolve_relative(spec)
        };
        if let Some(candidate) = base_target
            && let Some(resolved) = probe_ts_candidates(repo_root, &candidate)
        {
            return TsImportResolution::Resolved(resolved);
        }
        return TsImportResolution::UnresolvedLocal;
    }

    // 2. Match `tsconfig.json` `paths` aliases (e.g. `src/*=src/*`, `@/*=src/*`)
    let ws_prefix = if workspace.workspace_root.is_root_marker() {
        String::new()
    } else {
        format!("{}/", workspace.workspace_root.as_str())
    };
    let base_url_prefix = workspace
        .metadata
        .get("tsconfig_base_url")
        .map(|b| b.trim_start_matches("./").trim_matches('/').to_owned())
        .unwrap_or_default();

    if let Some(encoded_paths) = workspace.metadata.get("tsconfig_paths") {
        for pair in encoded_paths.split(';').filter(|p| !p.is_empty()) {
            let Some((alias_pat, target_pat)) = pair.split_once('=') else {
                continue;
            };
            if let Some(matched_tail) = match_tsconfig_pattern(alias_pat, spec) {
                let substituted = substitute_tsconfig_target(target_pat, &matched_tail);
                let full_rel = join_prefixes(&ws_prefix, &base_url_prefix, &substituted);
                if let Ok(cand) = RepoRelPath::parse(&full_rel)
                    && let Some(resolved) = probe_ts_candidates(repo_root, &cand)
                {
                    return TsImportResolution::Resolved(resolved);
                }
            }
        }
    }

    // 3. Bare `baseUrl`-relative local import (e.g. `src/services/album.service` in NestJS/Immich)
    if spec.starts_with("src/") || spec.starts_with("test/") || !base_url_prefix.is_empty() {
        let full_rel = join_prefixes(&ws_prefix, &base_url_prefix, spec);
        if let Ok(cand) = RepoRelPath::parse(&full_rel)
            && let Some(resolved) = probe_ts_candidates(repo_root, &cand)
        {
            return TsImportResolution::Resolved(resolved);
        }
    }

    // Bare npm package specifier (e.g. `@nestjs/common`, `vitest`, `lodash`)
    TsImportResolution::External
}

fn match_tsconfig_pattern(pattern: &str, spec: &str) -> Option<String> {
    if let Some((prefix, suffix)) = pattern.split_once('*') {
        if spec.starts_with(prefix)
            && spec.ends_with(suffix)
            && spec.len() >= prefix.len() + suffix.len()
        {
            return Some(spec[prefix.len()..spec.len() - suffix.len()].to_owned());
        }
        None
    } else if pattern == spec {
        Some(String::new())
    } else {
        None
    }
}

fn substitute_tsconfig_target(target: &str, captured: &str) -> String {
    if target.contains('*') {
        target.replace('*', captured)
    } else {
        target.to_owned()
    }
}

fn join_prefixes(ws_prefix: &str, base_url: &str, rel: &str) -> String {
    let clean_rel = rel.trim_start_matches("./");
    if base_url.is_empty() || base_url == "." {
        format!("{ws_prefix}{clean_rel}")
    } else {
        format!("{ws_prefix}{base_url}/{clean_rel}")
    }
}

fn probe_ts_candidates(repo_root: &Path, base: &RepoRelPath) -> Option<RepoRelPath> {
    let s = base.as_str();

    // Direct file match
    if repo_root.join(s).is_file() {
        return Some(base.clone());
    }

    // ESM TypeScript convention: import `./foo.js` resolves to `./foo.ts` / `./foo.tsx`
    for (js_ext, ts_exts) in [
        (".js", &[".ts", ".tsx"][..]),
        (".mjs", &[".mts"][..]),
        (".cjs", &[".cts"][..]),
    ] {
        if let Some(stem) = s.strip_suffix(js_ext) {
            for ts_ext in ts_exts {
                let candidate = format!("{stem}{ts_ext}");
                if repo_root.join(&candidate).is_file() {
                    return RepoRelPath::parse(candidate).ok();
                }
            }
        }
    }

    // Extensionless file match (`./album.service` -> `./album.service.ts`)
    for ext in PROBE_EXTENSIONS {
        let candidate = format!("{s}{ext}");
        if repo_root.join(&candidate).is_file() {
            return RepoRelPath::parse(candidate).ok();
        }
    }

    // Barrel directory match (`./services` -> `./services/index.ts`)
    for ext in PROBE_EXTENSIONS {
        let candidate = format!("{s}/index{ext}");
        if repo_root.join(&candidate).is_file() {
            return RepoRelPath::parse(candidate).ok();
        }
    }

    None
}
