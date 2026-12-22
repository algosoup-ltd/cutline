//! Shared language-agnostic dependency graph, git diffing, smart fail-closed guard,
//! and incremental binary snapshot engine powering both `cutline-tia` and `cutline-scope`.
//!
//! INVARIANT: `cutline-graph` depends ONLY on `cutline-core` (zero Tree-sitter grammars and
//! zero language adapter dependencies — enforced by `just arch-check`).

pub mod blast_radius;
pub mod boundary_propagator;
pub mod dependency_graph;
pub mod fail_closed_guard;
pub mod git_diff_reader;
pub mod impact_engine;
pub mod symbol_differ;

pub use impact_engine::{GraphAnalyseRequest, GraphError, GraphImpact, GraphMode, analyse_graph};
