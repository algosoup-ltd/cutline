use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use thiserror::Error;

pub const DEFAULT_MAX_CLI_ARG_BYTES: usize = 24_000;
pub const DEFAULT_COALESCE_FILE_RATIO: f64 = 0.8;
pub const DEFAULT_COALESCE_MAX_NAMES: usize = 50;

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

impl Default for CutlineConfig {
    fn default() -> Self {
        Self {
            global_fail_closed_globs: Vec::new(),
            ignore_globs: Vec::new(),
            max_cli_arg_bytes: DEFAULT_MAX_CLI_ARG_BYTES,
            coalesce_file_ratio: DEFAULT_COALESCE_FILE_RATIO,
            coalesce_max_names: DEFAULT_COALESCE_MAX_NAMES,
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
