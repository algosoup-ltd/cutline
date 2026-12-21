use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Error returned when a raw path violates repository-relative invariants.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PathValidationError {
    #[error("path cannot be empty")]
    Empty,
    #[error("path cannot be absolute: {0}")]
    Absolute(String),
    #[error("path cannot escape repository root via '..': {0}")]
    ParentTraversal(String),
    #[error("path cannot contain NUL bytes")]
    ContainsNul,
}

/// Normalised POSIX repository-relative path (forward slashes, no leading `./` or `/`, no `..`).
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct RepoRelPath(String);

impl RepoRelPath {
    /// Parses and normalises a raw path string into a guaranteed repo-relative POSIX path.
    ///
    /// Edge behaviour: rejects empty paths, absolute paths, `..` traversal, and NUL bytes.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, PathValidationError> {
        let raw = raw.as_ref();
        if raw.contains('\0') {
            return Err(PathValidationError::ContainsNul);
        }
        let replaced = raw.replace('\\', "/");
        if replaced.starts_with('/') {
            return Err(PathValidationError::Absolute(replaced));
        }

        let mut parts: Vec<&str> = Vec::new();
        for segment in replaced.split('/') {
            match segment {
                "" | "." => continue,
                ".." => return Err(PathValidationError::ParentTraversal(replaced)),
                other => parts.push(other),
            }
        }
        if parts.is_empty() {
            return Err(PathValidationError::Empty);
        }
        Ok(Self(parts.join("/")))
    }

    /// Creates a `RepoRelPath` from a filesystem path located under `repo_root`.
    pub fn from_fs_path(repo_root: &Path, abs_path: &Path) -> Result<Self, PathValidationError> {
        let stripped = abs_path
            .strip_prefix(repo_root)
            .map_err(|_| PathValidationError::Absolute(abs_path.display().to_string()))?;
        let text = stripped.to_string_lossy();
        Self::parse(text)
    }

    /// Represents the repository root itself when a workspace sits at `.`.
    pub fn repo_root_marker() -> Self {
        Self(".".to_owned())
    }

    pub fn is_root_marker(&self) -> bool {
        self.0 == "."
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn to_path_buf(&self) -> PathBuf {
        if self.is_root_marker() {
            PathBuf::from(".")
        } else {
            PathBuf::from(&self.0)
        }
    }

    pub fn extension(&self) -> Option<&str> {
        Path::new(&self.0).extension().and_then(|ext| ext.to_str())
    }

    pub fn file_name(&self) -> Option<&str> {
        Path::new(&self.0)
            .file_name()
            .and_then(|name| name.to_str())
    }

    pub fn parent_dir(&self) -> Option<Self> {
        if self.is_root_marker() {
            return None;
        }
        let parent = Path::new(&self.0).parent()?;
        let text = parent.to_string_lossy();
        if text.is_empty() {
            Some(Self::repo_root_marker())
        } else {
            Self::parse(text).ok()
        }
    }

    /// Resolves a relative import path (`./foo`, `../bar`) against this file's directory.
    /// Returns `None` if the resolved path would escape the repository root.
    pub fn resolve_relative(&self, relative_spec: &str) -> Option<Self> {
        let mut stack: Vec<String> = if self.is_root_marker() {
            Vec::new()
        } else {
            let mut segs: Vec<String> = self.0.split('/').map(ToOwned::to_owned).collect();
            segs.pop(); // drop current filename
            segs
        };

        for segment in relative_spec.replace('\\', "/").split('/') {
            match segment {
                "" | "." => continue,
                ".." => {
                    stack.pop()?;
                }
                other => stack.push(other.to_owned()),
            }
        }
        if stack.is_empty() {
            return None;
        }
        Self::parse(stack.join("/")).ok()
    }
}

impl fmt::Display for RepoRelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Canonical identifier for a workspace package, Cargo crate, or monorepo application.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct PackageId(String);

impl PackageId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PackageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Canonical symbol identifier scoped by repository-relative file path (`path::symbol`).
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct SymbolId(String);

impl SymbolId {
    pub fn new(path: &RepoRelPath, symbol_path: &str) -> Self {
        Self(format!("{}::{}", path.as_str(), symbol_path))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SymbolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Canonical test identifier (`adapter::path::test_name`).
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct TestId(String);

impl TestId {
    pub fn new(adapter: &str, file: &RepoRelPath, test_name: &str) -> Self {
        Self(format!("{adapter}::{}::{test_name}", file.as_str()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// BLAKE3 digest stored as a lowercase 64-char hex string for clean JSON + postcard serialisation.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct ContentHash(String);

impl ContentHash {
    pub fn hash_bytes(bytes: &[u8]) -> Self {
        Self(blake3::hash(bytes).to_hex().to_string())
    }

    pub fn hash_tokens<'a>(tokens: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut hasher = blake3::Hasher::new();
        for token in tokens {
            hasher.update(token);
            hasher.update(&[0x1f]); // unit separator avoids token-boundary collisions
        }
        Self(hasher.finalize().to_hex().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_posix_and_windows_separators() {
        let p = RepoRelPath::parse("./src\\services//album.service.ts").unwrap();
        assert_eq!(p.as_str(), "src/services/album.service.ts");
    }

    #[test]
    fn rejects_invalid_paths() {
        assert!(matches!(
            RepoRelPath::parse(""),
            Err(PathValidationError::Empty)
        ));
        assert!(matches!(
            RepoRelPath::parse("/etc/passwd"),
            Err(PathValidationError::Absolute(_))
        ));
        assert!(matches!(
            RepoRelPath::parse("src/../../secret"),
            Err(PathValidationError::ParentTraversal(_))
        ));
        assert!(matches!(
            RepoRelPath::parse("src/foo\0bar"),
            Err(PathValidationError::ContainsNul)
        ));
    }

    #[test]
    fn resolves_relative_imports_and_blocks_escape() {
        let file = RepoRelPath::parse("server/src/services/album.service.ts").unwrap();
        let resolved = file
            .resolve_relative("../repositories/album.repository")
            .unwrap();
        assert_eq!(
            resolved.as_str(),
            "server/src/repositories/album.repository"
        );
        assert!(file.resolve_relative("../../../../outside").is_none());
    }

    #[test]
    fn token_hashing_separates_boundaries() {
        let a = ContentHash::hash_tokens([b"ab".as_slice(), b"c".as_slice()]);
        let b = ContentHash::hash_tokens([b"a".as_slice(), b"bc".as_slice()]);
        assert_ne!(a, b);
    }
}
