//! Two-layer, goal-driven CI optimiser (`cutline optimise`, British spelling).
//!
//! - **Layer 1 (Repo Calibration):** Runs once at setup or on demand to prove whether static TIA
//!   is safe on the repository (via static triage + offline fault-injection probing + optional
//!   GitHub failed-PR history) and persists `.cutline/profile.json`.
//! - **Layer 2 (Per-PR Dynamic Planner):** Runs on every PR in `< 1 ms` on top of the shared
//!   `cutline-graph` snapshot and `.cutline/timings.bin.zst` store, dynamically activating only
//!   the modules (`scope`, `tia`, `shard`) that actually help *this* PR under `--goal <time|compute|safe>`.

pub mod calibrator;
pub mod capability;
pub mod fault_probe;
pub mod github_history;
pub mod pr_planner;
pub mod profile_store;

pub use calibrator::{CalibrateRequest, CalibrationReport, calibrate_repo};
pub use capability::{CandidatePool, resolve_candidate_pool};
pub use fault_probe::{FaultProbeFinding, FaultProbeOutcome, run_fault_probes};
pub use github_history::{GitHubHistoryOutcome, inspect_github_failed_prs};
pub use pr_planner::{PrOptimiseRequest, plan_pr_optimise, plan_pr_optimise_from_inputs};
pub use profile_store::{
    PROFILE_REL_PATH, apply_optimise_config_to_toml, load_profile, save_profile,
};

use cutline_core::adapter_contract::AdapterError;
use cutline_scope::ScopeError;
use cutline_tia::TiaError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum OptimiseError {
    #[error("TIA analysis error: {0}")]
    Tia(#[from] TiaError),
    #[error("scope analysis error: {0}")]
    Scope(#[from] ScopeError),
    #[error("adapter error: {0}")]
    Adapter(#[from] AdapterError),
    #[error("profile I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("profile JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cutline.toml error: {0}")]
    Toml(String),
    #[error("probe error: {0}")]
    Probe(String),
}
