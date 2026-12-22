//! Atomic persistence for `.cutline/profile.json` and safe `[optimise]` config writing into `cutline.toml`.

use crate::OptimiseError;
use cutline_core::cutline_config::CutlineConfig;
use cutline_core::optimise_plan::{
    OPTIMISE_PROFILE_SCHEMA_VERSION, OptimiseGoal, RepoOptimiseProfile,
};
use std::fs;
use std::path::Path;

pub const PROFILE_REL_PATH: &str = ".cutline/profile.json";

/// Loads `<repo>/.cutline/profile.json` if present and matching the current schema version.
/// Returns `Ok(None)` when missing or schema-mismatched (treating stale profiles cleanly as uncalibrated).
pub fn load_profile(repo_root: &Path) -> Result<Option<RepoOptimiseProfile>, OptimiseError> {
    let path = repo_root.join(PROFILE_REL_PATH);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)?;
    let parsed: RepoOptimiseProfile = match serde_json::from_str(&raw) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    if parsed.schema_version != OPTIMISE_PROFILE_SCHEMA_VERSION {
        return Ok(None);
    }
    Ok(Some(parsed))
}

/// Atomically writes `<repo>/.cutline/profile.json` via temporary file + rename.
pub fn save_profile(repo_root: &Path, profile: &RepoOptimiseProfile) -> Result<(), OptimiseError> {
    let path = repo_root.join(PROFILE_REL_PATH);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(profile)?;
    fs::write(&tmp, format!("{body}\n"))?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Safely creates or updates the `[optimise]` table inside `<repo>/cutline.toml` without dropping
/// existing user configuration keys. Validates the resulting `cutline.toml` strictly via `CutlineConfig`.
pub fn apply_optimise_config_to_toml(
    repo_root: &Path,
    goal: OptimiseGoal,
    profile: &RepoOptimiseProfile,
) -> Result<std::path::PathBuf, OptimiseError> {
    let toml_path = repo_root.join("cutline.toml");
    let mut doc: toml::Table = if toml_path.exists() {
        let raw = fs::read_to_string(&toml_path)?;
        toml::from_str::<toml::Table>(&raw).map_err(|e| {
            OptimiseError::Toml(format!("failed parsing existing cutline.toml: {e}"))
        })?
    } else {
        toml::Table::new()
    };

    let mut opt_tbl = doc
        .get("optimise")
        .and_then(|v| v.as_table())
        .cloned()
        .unwrap_or_else(toml::Table::new);

    // Preserve explicit manual exclusions from cutline.toml by unioning with calibrated exclusions.
    let mut disabled_set: std::collections::BTreeSet<String> = opt_tbl
        .get("disabled_modules")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    for m in cutline_core::optimise_plan::modules_for_goal(goal) {
        if profile
            .allowed_modules
            .get(&goal)
            .is_some_and(|allowed| !allowed.contains(&m))
        {
            disabled_set.insert(m.as_str().to_owned());
        }
    }
    let disabled: Vec<toml::Value> = disabled_set.into_iter().map(toml::Value::String).collect();

    opt_tbl.insert(
        "goal".to_owned(),
        toml::Value::String(goal.as_str().to_owned()),
    );
    opt_tbl.insert("disabled_modules".to_owned(), toml::Value::Array(disabled));
    opt_tbl
        .entry("target_seconds".to_owned())
        .or_insert_with(|| toml::Value::Integer((profile.target_shard_ms / 1000).max(1) as i64));
    doc.insert("optimise".to_owned(), toml::Value::Table(opt_tbl));

    let rendered = toml::to_string_pretty(&doc)
        .map_err(|e| OptimiseError::Toml(format!("failed serialising cutline.toml: {e}")))?;

    // Validate before touching disk so we never write a malformed cutline.toml.
    let _: CutlineConfig = toml::from_str(&rendered).map_err(|e| {
        OptimiseError::Toml(format!("generated cutline.toml failed validation: {e}"))
    })?;

    let tmp = repo_root.join("cutline.toml.tmp");
    fs::write(&tmp, rendered)?;
    fs::rename(&tmp, &toml_path)?;
    Ok(toml_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cutline_core::optimise_plan::{ModuleId, TiaTrustStatus};
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    #[test]
    fn roundtrips_profile_and_merges_cutline_toml_without_losing_user_keys() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("cutline.toml"),
            "ignore_globs = [\"docs/**\"]\n\n[optimise]\ndisabled_modules = [\"scope\"]\nmax_shards = 4\n",
        )
        .unwrap();

        let profile = RepoOptimiseProfile {
            schema_version: OPTIMISE_PROFILE_SCHEMA_VERSION,
            calibrated_at_utc: "2026-12-22T00:00:00Z".to_owned(),
            calibrated_rev: "deadbeef".to_owned(),
            default_goal: OptimiseGoal::Time,
            tia_trust: TiaTrustStatus::RequiresCoverage {
                reason: "missed dynamic route test".to_owned(),
            },
            scope_useful: true,
            total_packages: 3,
            skippable_pr_rate_pct: 15.0,
            boot_overhead_ms: 45_000,
            target_shard_ms: 120_000,
            allowed_modules: BTreeMap::from([(
                OptimiseGoal::Time,
                vec![ModuleId::Scope, ModuleId::Shard],
            )]),
        };

        save_profile(dir.path(), &profile).unwrap();
        assert_eq!(load_profile(dir.path()).unwrap(), Some(profile.clone()));

        apply_optimise_config_to_toml(dir.path(), OptimiseGoal::Time, &profile).unwrap();
        let reloaded = CutlineConfig::load_or_default(dir.path()).unwrap();
        assert_eq!(reloaded.ignore_globs, vec!["docs/**"]);
        assert_eq!(reloaded.optimise.goal, OptimiseGoal::Time);
        assert_eq!(
            reloaded.optimise.disabled_modules,
            vec![ModuleId::Scope, ModuleId::Tia]
        );
        assert_eq!(reloaded.optimise.max_shards, 4);
        assert_eq!(reloaded.optimise.target_seconds, 120);
    }
}
