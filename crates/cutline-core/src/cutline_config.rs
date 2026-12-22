use crate::optimise_plan::{ModuleId, OptimiseGoal};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use thiserror::Error;

pub const DEFAULT_MAX_CLI_ARG_BYTES: usize = 24_000;
pub const DEFAULT_COALESCE_FILE_RATIO: f64 = 0.8;
pub const DEFAULT_COALESCE_MAX_NAMES: usize = 50;
pub const DEFAULT_SHARD_BOOT_SECONDS: u64 = 45;
pub const DEFAULT_SHARD_BOULDER_RATIO: f64 = 1.25;
pub const DEFAULT_SHARD_MIN_MARGINAL_GAIN_PCT: f64 = 10.0;
pub const DEFAULT_CACHE_MAX_DELTA_FILES: usize = 500;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed reading config file {path}: {source}")]
    ReadFailed {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid cutline.toml ({path}): {detail}")]
    InvalidSyntax { path: String, detail: String },
    #[error("invalid cutline.toml value ({field}): {detail}")]
    InvalidValue { field: &'static str, detail: String },
}

/// Optional repository configuration loaded from `cutline.toml` (zero-config by default).
/// Rejects unknown keys strictly (`deny_unknown_fields`) so typos fail fast with exit code 64.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CutlineConfig {
    #[serde(default)]
    pub global_fail_closed_globs: Vec<String>,
    #[serde(default)]
    pub ignore_globs: Vec<String>,
    #[serde(default = "default_max_cli_arg_bytes")]
    pub max_cli_arg_bytes: usize,
    #[serde(default = "default_coalesce_file_ratio")]
    pub coalesce_file_ratio: f64,
    #[serde(default = "default_coalesce_max_names")]
    pub coalesce_max_names: usize,
    #[serde(default = "default_shard_boot_seconds")]
    pub shard_boot_seconds: u64,
    #[serde(default = "default_shard_boulder_ratio")]
    pub shard_boulder_ratio: f64,
    #[serde(default = "default_shard_min_marginal_gain_pct")]
    pub shard_min_marginal_gain_pct: f64,
    #[serde(default = "default_cache_max_delta_files")]
    pub cache_max_delta_files: usize,
    #[serde(default)]
    pub optimise: OptimiseConfig,
}

/// Optional `[optimise]` section in `cutline.toml` configuring default goal and guardrails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OptimiseConfig {
    #[serde(default = "default_optimise_goal")]
    pub goal: OptimiseGoal,
    #[serde(default)]
    pub disabled_modules: Vec<ModuleId>,
    #[serde(default = "default_optimise_target_seconds")]
    pub target_seconds: u64,
    #[serde(default = "default_optimise_min_shards")]
    pub min_shards: usize,
    #[serde(default = "default_optimise_max_shards")]
    pub max_shards: usize,
}

fn default_optimise_goal() -> OptimiseGoal {
    OptimiseGoal::Time
}

fn default_optimise_target_seconds() -> u64 {
    180
}

fn default_optimise_min_shards() -> usize {
    1
}

fn default_optimise_max_shards() -> usize {
    8
}

impl Default for OptimiseConfig {
    fn default() -> Self {
        Self {
            goal: default_optimise_goal(),
            disabled_modules: Vec::new(),
            target_seconds: default_optimise_target_seconds(),
            min_shards: default_optimise_min_shards(),
            max_shards: default_optimise_max_shards(),
        }
    }
}

fn default_max_cli_arg_bytes() -> usize {
    DEFAULT_MAX_CLI_ARG_BYTES
}

fn default_coalesce_file_ratio() -> f64 {
    DEFAULT_COALESCE_FILE_RATIO
}

fn default_coalesce_max_names() -> usize {
    DEFAULT_COALESCE_MAX_NAMES
}

fn default_shard_boot_seconds() -> u64 {
    DEFAULT_SHARD_BOOT_SECONDS
}

fn default_shard_boulder_ratio() -> f64 {
    DEFAULT_SHARD_BOULDER_RATIO
}

fn default_shard_min_marginal_gain_pct() -> f64 {
    DEFAULT_SHARD_MIN_MARGINAL_GAIN_PCT
}

fn default_cache_max_delta_files() -> usize {
    DEFAULT_CACHE_MAX_DELTA_FILES
}

impl Default for CutlineConfig {
    fn default() -> Self {
        Self {
            global_fail_closed_globs: Vec::new(),
            ignore_globs: Vec::new(),
            max_cli_arg_bytes: DEFAULT_MAX_CLI_ARG_BYTES,
            coalesce_file_ratio: DEFAULT_COALESCE_FILE_RATIO,
            coalesce_max_names: DEFAULT_COALESCE_MAX_NAMES,
            shard_boot_seconds: DEFAULT_SHARD_BOOT_SECONDS,
            shard_boulder_ratio: DEFAULT_SHARD_BOULDER_RATIO,
            shard_min_marginal_gain_pct: DEFAULT_SHARD_MIN_MARGINAL_GAIN_PCT,
            cache_max_delta_files: DEFAULT_CACHE_MAX_DELTA_FILES,
            optimise: OptimiseConfig::default(),
        }
    }
}

impl CutlineConfig {
    /// Loads `cutline.toml` from `repo_root` if present, or returns zero-config defaults.
    pub fn load_or_default(repo_root: &Path) -> Result<Self, ConfigError> {
        let config_path = repo_root.join("cutline.toml");
        if !config_path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&config_path).map_err(|source| ConfigError::ReadFailed {
            path: config_path.display().to_string(),
            source,
        })?;
        let parsed: Self = toml::from_str(&raw).map_err(|err| ConfigError::InvalidSyntax {
            path: config_path.display().to_string(),
            detail: err.to_string(),
        })?;
        parsed.validate()?;
        Ok(parsed)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if !(0.0..=1.0).contains(&self.coalesce_file_ratio) {
            return Err(ConfigError::InvalidValue {
                field: "coalesce_file_ratio",
                detail: "must be between 0.0 and 1.0".to_owned(),
            });
        }
        if self.max_cli_arg_bytes < 512 {
            return Err(ConfigError::InvalidValue {
                field: "max_cli_arg_bytes",
                detail: "must be at least 512 bytes".to_owned(),
            });
        }
        if !self.shard_boulder_ratio.is_finite() || self.shard_boulder_ratio <= 1.0 {
            return Err(ConfigError::InvalidValue {
                field: "shard_boulder_ratio",
                detail: "must be finite and > 1.0".to_owned(),
            });
        }
        if !self.shard_min_marginal_gain_pct.is_finite()
            || !(0.0..=100.0).contains(&self.shard_min_marginal_gain_pct)
        {
            return Err(ConfigError::InvalidValue {
                field: "shard_min_marginal_gain_pct",
                detail: "must be between 0.0 and 100.0".to_owned(),
            });
        }
        if self.cache_max_delta_files == 0 {
            return Err(ConfigError::InvalidValue {
                field: "cache_max_delta_files",
                detail: "must be >= 1".to_owned(),
            });
        }
        if self.optimise.target_seconds == 0 {
            return Err(ConfigError::InvalidValue {
                field: "optimise.target_seconds",
                detail: "must be >= 1".to_owned(),
            });
        }
        if self.optimise.min_shards == 0 || self.optimise.min_shards > self.optimise.max_shards {
            return Err(ConfigError::InvalidValue {
                field: "optimise.min_shards",
                detail: "must be >= 1 and <= optimise.max_shards".to_owned(),
            });
        }
        for glob in self
            .global_fail_closed_globs
            .iter()
            .chain(self.ignore_globs.iter())
        {
            globset::Glob::new(glob).map_err(|err| ConfigError::InvalidValue {
                field: "globs",
                detail: format!("invalid glob '{glob}': {err}"),
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn defaults_when_missing() {
        let dir = tempdir().unwrap();
        let cfg = CutlineConfig::load_or_default(dir.path()).unwrap();
        assert_eq!(cfg, CutlineConfig::default());
    }

    #[test]
    fn rejects_unknown_keys_strictly() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("cutline.toml"),
            "non_existent_flag = true\n",
        )
        .unwrap();
        let err = CutlineConfig::load_or_default(dir.path()).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidSyntax { .. }));
    }
}
