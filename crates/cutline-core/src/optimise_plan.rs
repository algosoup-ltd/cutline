//! Core contracts for two-layer `cutline optimise` (British spelling throughout):
//! Layer 1 repository calibration (`RepoOptimiseProfile`) and Layer 2 per-PR dynamic module
//! selection (`PrOptimisePlan`), plus the canonical `ModuleCapability` table.

use crate::scope_plan::ScopePlan;
use crate::selection_plan::SelectionPlan;
use crate::shard_plan::ShardPlan;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

pub const OPTIMISE_PROFILE_SCHEMA_VERSION: u32 = 1;
pub const OPTIMISE_PLAN_SCHEMA_VERSION: u32 = 1;

/// Optimisation objective across the CI Pareto frontier.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum OptimiseGoal {
    /// Minimise PR wall-clock wait time (time to developer feedback).
    Time,
    /// Minimise total CI runner compute minutes (CI bill).
    Compute,
    /// Zero skipped tests and zero skipped packages; accelerate only via lossless modules.
    Safe,
}

impl OptimiseGoal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Time => "time",
            Self::Compute => "compute",
            Self::Safe => "safe",
        }
    }

    pub fn all() -> &'static [Self] {
        &[Self::Time, Self::Compute, Self::Safe]
    }
}

impl fmt::Display for OptimiseGoal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OptimiseGoal {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "time" => Ok(Self::Time),
            "compute" => Ok(Self::Compute),
            "safe" => Ok(Self::Safe),
            other => Err(format!(
                "unknown optimise goal '{other}' (expected 'time', 'compute', or 'safe')"
            )),
        }
    }
}

/// Standalone Cutline acceleration module identifier.
/// Future modules (`Filter`, `Cache`) append one variant and one capability row without `2^k` sprawl.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ModuleId {
    Scope,
    Tia,
    Shard,
}

impl ModuleId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scope => "scope",
            Self::Tia => "tia",
            Self::Shard => "shard",
        }
    }

    pub fn all() -> &'static [Self] {
        &[Self::Scope, Self::Tia, Self::Shard]
    }
}

impl fmt::Display for ModuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ModuleId {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "scope" => Ok(Self::Scope),
            "tia" => Ok(Self::Tia),
            "shard" => Ok(Self::Shard),
            other => Err(format!(
                "unknown module '{other}' (expected 'scope', 'tia', or 'shard')"
            )),
        }
    }
}

/// Declares which optimisation goals a module participates in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModuleCapability {
    pub module: ModuleId,
    pub supports_time: bool,
    pub supports_compute: bool,
    pub supports_safe: bool,
}

impl ModuleCapability {
    pub fn supports(self, goal: OptimiseGoal) -> bool {
        match goal {
            OptimiseGoal::Time => self.supports_time,
            OptimiseGoal::Compute => self.supports_compute,
            OptimiseGoal::Safe => self.supports_safe,
        }
    }
}

/// Canonical capability matrix shared by `cutline optimise`, `cutline matrix`, and `action.yml`.
pub const MODULE_CAPABILITIES: &[ModuleCapability] = &[
    ModuleCapability {
        module: ModuleId::Scope,
        supports_time: true,
        supports_compute: true,
        supports_safe: false,
    },
    ModuleCapability {
        module: ModuleId::Tia,
        supports_time: true,
        supports_compute: true,
        supports_safe: false,
    },
    ModuleCapability {
        module: ModuleId::Shard,
        supports_time: true,
        supports_compute: false,
        supports_safe: true,
    },
];

/// Returns the modules eligible for `goal` before repo-level or per-PR pruning.
pub fn modules_for_goal(goal: OptimiseGoal) -> Vec<ModuleId> {
    MODULE_CAPABILITIES
        .iter()
        .filter(|cap| cap.supports(goal))
        .map(|cap| cap.module)
        .collect()
}

/// Syntax-valid runtime fault injection point discovered inside a non-test source file.
/// Returned by language adapters for `cutline optimise calibrate --probe` without leaking grammars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProbeInjectionPoint {
    /// Byte offset inside the source file right after the function body opening delimiter (or colon+newline).
    pub byte_offset: usize,
    /// Syntax-valid runtime fault snippet to inject (e.g. `panic!("cutline_probe");`).
    pub snippet: String,
    /// Human-readable symbol name for diagnostics.
    pub symbol_name: String,
}

/// Verification status of static TIA safety on a repository (Layer 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TiaTrustStatus {
    /// Proven against real failing tests (local fault-injection probe or failed GitHub Actions PRs).
    ProvenSafe {
        method: String,
        caught_failures: usize,
        total_failures: usize,
    },
    /// Only static history triage ran (co-edited recall + fallback rate); no live failure probe yet.
    UnverifiedStatic {
        coedited_recall_pct: Option<f64>,
        fallback_rate_pct: f64,
    },
    /// Static TIA missed a real failing test due to dynamic runtime coupling; coverage ingestion needed.
    RequiresCoverage { reason: String },
    /// Explicitly disabled by calibration or user configuration.
    Disabled { reason: String },
}

impl TiaTrustStatus {
    /// Returns true if static TIA (without runtime coverage data) is allowed to skip tests.
    pub fn allows_static_tia(&self) -> bool {
        matches!(
            self,
            Self::ProvenSafe { .. } | Self::UnverifiedStatic { .. }
        )
    }
}

/// Layer 1 repository calibration profile persisted at `<repo>/.cutline/profile.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RepoOptimiseProfile {
    pub schema_version: u32,
    pub calibrated_at_utc: String,
    pub calibrated_rev: String,
    pub default_goal: OptimiseGoal,
    pub tia_trust: TiaTrustStatus,
    pub scope_useful: bool,
    pub total_packages: usize,
    pub skippable_pr_rate_pct: f64,
    pub boot_overhead_ms: u64,
    pub target_shard_ms: u64,
    pub allowed_modules: BTreeMap<OptimiseGoal, Vec<ModuleId>>,
}

/// Per-module activation decision emitted by Layer 2 for a single PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModuleDecision {
    pub module: ModuleId,
    pub enabled: bool,
    pub reason: String,
}

/// Layer 2 per-PR dynamic plan emitted by `cutline optimise --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PrOptimisePlan {
    pub schema_version: u32,
    pub goal: OptimiseGoal,
    pub base_rev: String,
    pub head_rev: String,
    pub should_run_ci: bool,
    pub active_modules: Vec<ModuleId>,
    pub decisions: Vec<ModuleDecision>,
    pub decision_summary: String,
    pub scope_plan: Option<ScopePlan>,
    pub selection_plan: Option<SelectionPlan>,
    pub shard_plan: Option<ShardPlan>,
    pub analysis_ms: u64,
    /// Strictly Layer 2 routing decision overhead in milliseconds (target `< 1 ms`).
    pub decision_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_capability_table_matches_pareto_contract() {
        assert_eq!(
            modules_for_goal(OptimiseGoal::Time),
            vec![ModuleId::Scope, ModuleId::Tia, ModuleId::Shard]
        );
        assert_eq!(
            modules_for_goal(OptimiseGoal::Compute),
            vec![ModuleId::Scope, ModuleId::Tia]
        );
        assert_eq!(modules_for_goal(OptimiseGoal::Safe), vec![ModuleId::Shard]);
    }
}
