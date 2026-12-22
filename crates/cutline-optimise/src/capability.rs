//! Goal capability resolution intersecting the canonical Pareto table, optional Layer 1
//! `RepoOptimiseProfile`, and explicit `cutline.toml` overrides.

use cutline_core::cutline_config::CutlineConfig;
use cutline_core::optimise_plan::{
    ModuleDecision, ModuleId, OptimiseGoal, RepoOptimiseProfile, TiaTrustStatus, modules_for_goal,
};
use std::collections::BTreeSet;

/// Resolved repo-level candidate module pool before per-PR dynamic rules execute.
#[derive(Debug, Clone)]
pub struct CandidatePool {
    pub goal: OptimiseGoal,
    pub allowed: BTreeSet<ModuleId>,
    pub pre_pr_exclusions: Vec<ModuleDecision>,
}

impl CandidatePool {
    pub fn allows(&self, module: ModuleId) -> bool {
        self.allowed.contains(&module)
    }
}

/// Intersects `goal`'s Pareto capabilities with `config.optimise.disabled_modules` and an
/// optional Layer 1 `RepoOptimiseProfile`.
pub fn resolve_candidate_pool(
    goal: OptimiseGoal,
    config: &CutlineConfig,
    profile: Option<&RepoOptimiseProfile>,
) -> CandidatePool {
    let goal_modules: BTreeSet<ModuleId> = modules_for_goal(goal).into_iter().collect();
    let config_disabled: BTreeSet<ModuleId> =
        config.optimise.disabled_modules.iter().copied().collect();

    let mut allowed = BTreeSet::new();
    let mut pre_pr_exclusions = Vec::new();

    for &module in ModuleId::all() {
        if !goal_modules.contains(&module) {
            let reason = match (goal, module) {
                (OptimiseGoal::Compute, ModuleId::Shard) => {
                    "disabled for 'compute' goal (extra runner boot adds runner-minutes)".to_owned()
                }
                (OptimiseGoal::Safe, ModuleId::Scope) => {
                    "disabled for 'safe' goal (zero skipped packages)".to_owned()
                }
                (OptimiseGoal::Safe, ModuleId::Tia) => {
                    "disabled for 'safe' goal (zero skipped tests)".to_owned()
                }
                _ => format!("not part of '{}' goal", goal.as_str()),
            };
            pre_pr_exclusions.push(ModuleDecision {
                module,
                enabled: false,
                reason,
            });
            continue;
        }

        if config_disabled.contains(&module) {
            pre_pr_exclusions.push(ModuleDecision {
                module,
                enabled: false,
                reason: "disabled in cutline.toml [optimise].disabled_modules".to_owned(),
            });
            continue;
        }

        if let Some(prof) = profile {
            if module == ModuleId::Tia && !prof.tia_trust.allows_static_tia() {
                let detail = match &prof.tia_trust {
                    TiaTrustStatus::RequiresCoverage { reason } => {
                        format!("static TIA disabled (requires coverage): {reason}")
                    }
                    TiaTrustStatus::Disabled { reason } => {
                        format!("TIA disabled by repo profile: {reason}")
                    }
                    _ => "TIA disabled by repo profile".to_owned(),
                };
                pre_pr_exclusions.push(ModuleDecision {
                    module,
                    enabled: false,
                    reason: detail,
                });
                continue;
            }
            if let Some(prof_allowed) = prof.allowed_modules.get(&goal)
                && !prof_allowed.contains(&module)
            {
                pre_pr_exclusions.push(ModuleDecision {
                    module,
                    enabled: false,
                    reason: format!(
                        "excluded by calibrated repo profile for '{}' goal",
                        goal.as_str()
                    ),
                });
                continue;
            }
        }

        allowed.insert(module);
    }

    CandidatePool {
        goal,
        allowed,
        pre_pr_exclusions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cutline_core::optimise_plan::OPTIMISE_PROFILE_SCHEMA_VERSION;
    use std::collections::BTreeMap;

    #[test]
    fn resolves_pareto_goals_and_respects_profile_tia_disable() {
        let cfg = CutlineConfig::default();
        let time_pool = resolve_candidate_pool(OptimiseGoal::Time, &cfg, None);
        assert!(time_pool.allows(ModuleId::Scope));
        assert!(time_pool.allows(ModuleId::Tia));
        assert!(time_pool.allows(ModuleId::Shard));

        let compute_pool = resolve_candidate_pool(OptimiseGoal::Compute, &cfg, None);
        assert!(compute_pool.allows(ModuleId::Scope));
        assert!(compute_pool.allows(ModuleId::Tia));
        assert!(!compute_pool.allows(ModuleId::Shard));

        let safe_pool = resolve_candidate_pool(OptimiseGoal::Safe, &cfg, None);
        assert!(!safe_pool.allows(ModuleId::Scope));
        assert!(!safe_pool.allows(ModuleId::Tia));
        assert!(safe_pool.allows(ModuleId::Shard));

        // When Layer 1 calibration flags hidden dynamic coupling, TIA is blocked automatically.
        let profile = RepoOptimiseProfile {
            schema_version: OPTIMISE_PROFILE_SCHEMA_VERSION,
            calibrated_at_utc: "2026-12-22T00:00:00Z".to_owned(),
            calibrated_rev: "abc1234".to_owned(),
            default_goal: OptimiseGoal::Time,
            tia_trust: TiaTrustStatus::RequiresCoverage {
                reason: "fault probe missed tests/http_test.py".to_owned(),
            },
            scope_useful: true,
            total_packages: 4,
            skippable_pr_rate_pct: 10.0,
            boot_overhead_ms: 45_000,
            target_shard_ms: 180_000,
            allowed_modules: BTreeMap::from([(
                OptimiseGoal::Time,
                vec![ModuleId::Scope, ModuleId::Shard],
            )]),
        };
        let guarded = resolve_candidate_pool(OptimiseGoal::Time, &cfg, Some(&profile));
        assert!(!guarded.allows(ModuleId::Tia));
        assert!(guarded.allows(ModuleId::Scope));
        assert!(guarded.allows(ModuleId::Shard));
    }
}
