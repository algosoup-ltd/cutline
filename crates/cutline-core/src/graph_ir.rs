use crate::identifiers::{ContentHash, PackageId, RepoRelPath, SymbolId, TestId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Kind of declared language symbol captured in the language-agnostic Graph IR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Struct,
    Enum,
    Trait,
    Interface,
    TypeAlias,
    Constant,
    Module,
    Test,
}

/// A symbol declaration inside a file, keyed by normalised AST body hash (comments/whitespace stripped).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SymbolDecl {
    pub id: SymbolId,
    pub name: String,
    pub kind: SymbolKind,
    pub ast_body_hash: ContentHash,
    pub is_exported: bool,
    pub is_test: bool,
    pub start_line: u32,
    pub end_line: u32,
}

/// Directed import or re-export edge emitted by an adapter for a single file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImportEdge {
    pub target_path: Option<RepoRelPath>,
    pub raw_specifier: String,
    pub imported_names: Vec<String>,
    pub is_wildcard: bool,
    pub is_reexport: bool,
    pub is_unresolved: bool,
    /// True for compile-time-erased type imports (`import type { Foo }` / `export type { Foo }`).
    #[serde(default)]
    pub is_type_only: bool,
}

/// Directed intra-file or imported symbol reference (`from_symbol -> target_name`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SymbolRef {
    pub from_symbol: Option<SymbolId>,
    pub target_name: String,
}

/// Executable test unit discovered by an adapter.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct TestUnit {
    pub id: TestId,
    pub adapter: String,
    pub package: PackageId,
    pub file: RepoRelPath,
    pub symbol_name: Option<String>,
    pub filter_token: String,
}

/// Adapter-emitted safety signal forcing fail-closed widening.
/// Externally tagged (no `#[serde(tag = ...)]`) so binary `postcard` snapshots round-trip cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SafetyTrigger {
    GlobalInvalidation {
        reason: String,
    },
    PackageInvalidation {
        package: PackageId,
        reason: String,
    },
    FileInvalidation {
        path: RepoRelPath,
        reason: String,
    },
    DirectoryInvalidation {
        directory: RepoRelPath,
        reason: String,
    },
    CrossLanguageBoundary {
        boundary: String,
        target_packages: Vec<PackageId>,
    },
}

/// Language-agnostic AST and dependency summary extracted from one source file.
///
/// INVARIANT: `top_level_hash` hashes all non-trivia syntax tokens outside named `symbols`
/// (e.g. decorators, module attributes, top-level constants/statements) so edits outside named
/// functions fail closed to file-level invalidation rather than being silently ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileFragment {
    pub path: RepoRelPath,
    pub package: PackageId,
    pub language: String,
    pub file_hash: ContentHash,
    pub top_level_hash: ContentHash,
    pub is_test_file: bool,
    pub symbols: Vec<SymbolDecl>,
    pub tests: Vec<TestUnit>,
    pub imports: Vec<ImportEdge>,
    pub symbol_refs: Vec<SymbolRef>,
    pub safety_triggers: Vec<SafetyTrigger>,
    pub parse_degraded: bool,
}
