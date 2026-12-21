use cutline_core::identifiers::RepoRelPath;
use std::path::Path;
use std::process::Command;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GitError {
    #[error("failed executing git {args}: {source}")]
    SpawnFailed {
        args: String,
        #[source]
        source: std::io::Error,
    },
    #[error("git {args} exited with {status}: {stderr}")]
    CommandFailed {
        args: String,
        status: i32,
        stderr: String,
    },
    #[error("missing git revision or shallow history for {rev}: {detail}")]
    MissingRevision { rev: String, detail: String },
    #[error("invalid repository path in git diff output: {0}")]
    InvalidPath(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed { from: RepoRelPath },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: RepoRelPath,
    pub kind: ChangeKind,
}

pub struct GitDiffReader;

impl GitDiffReader {
    /// Resolves a ref/SHA to its full 40-character commit hash, detecting shallow/missing history.
    pub fn resolve_commit(repo_root: &Path, rev: &str) -> Result<String, GitError> {
        let output = run_git(
            repo_root,
            &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
        );
        match output {
            Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).trim().to_owned()),
            Err(GitError::CommandFailed { stderr, .. }) => Err(GitError::MissingRevision {
                rev: rev.to_owned(),
                detail: stderr.trim().to_owned(),
            }),
            Err(other) => Err(other),
        }
    }

    /// Computes merge-base between `base` and `head` to verify history completeness.
    pub fn merge_base(repo_root: &Path, base: &str, head: &str) -> Result<String, GitError> {
        let output = run_git(repo_root, &["merge-base", base, head]);
        match output {
            Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).trim().to_owned()),
            Err(GitError::CommandFailed { stderr, .. }) => Err(GitError::MissingRevision {
                rev: format!("{base}..{head}"),
                detail: stderr.trim().to_owned(),
            }),
            Err(other) => Err(other),
        }
    }

    /// Lists files changed between `base` and `head` using NUL-delimited `git diff --name-status -z`.
    pub fn diff_files(
        repo_root: &Path,
        base: &str,
        head: &str,
    ) -> Result<Vec<ChangedFile>, GitError> {
        let range = format!("{base}..{head}");
        let raw = run_git(repo_root, &["diff", "--name-status", "-z", &range])?;
        parse_name_status_nul(&raw)
    }

    /// Reads raw file bytes at `rev:path` without touching the working tree.
    /// Returns `Ok(None)` when the file does not exist at `rev` (e.g. added/deleted files).
    pub fn read_blob(
        repo_root: &Path,
        rev: &str,
        path: &RepoRelPath,
    ) -> Result<Option<Vec<u8>>, GitError> {
        let spec = format!("{rev}:{}", path.as_str());
        let output = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["cat-file", "-p", &spec])
            .output()
            .map_err(|source| GitError::SpawnFailed {
                args: format!("cat-file -p {spec}"),
                source,
            })?;

        if output.status.success() {
            Ok(Some(output.stdout))
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("Not a valid object name")
                || stderr.contains("does not exist")
                || stderr.contains("exists on disk, but not in")
            {
                Ok(None)
            } else {
                Err(GitError::CommandFailed {
                    args: format!("cat-file -p {spec}"),
                    status: output.status.code().unwrap_or(-1),
                    stderr: stderr.into_owned(),
                })
            }
        }
    }

    /// Lists all tracked files at `rev` via `git ls-tree -r -z --name-only <rev>`.
    pub fn list_tracked_files(repo_root: &Path, rev: &str) -> Result<Vec<RepoRelPath>, GitError> {
        let raw = run_git(repo_root, &["ls-tree", "-r", "-z", "--name-only", rev])?;
        let mut files = Vec::new();
        for chunk in raw.split(|&b| b == 0) {
            if chunk.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(chunk);
            if let Ok(rel) = RepoRelPath::parse(text.as_ref()) {
                files.push(rel);
            }
        }
        Ok(files)
    }
}

fn run_git(repo_root: &Path, args: &[&str]) -> Result<Vec<u8>, GitError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .map_err(|source| GitError::SpawnFailed {
            args: args.join(" "),
            source,
        })?;

    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(GitError::CommandFailed {
            args: args.join(" "),
            status: output.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn parse_name_status_nul(raw: &[u8]) -> Result<Vec<ChangedFile>, GitError> {
    let tokens: Vec<&[u8]> = raw.split(|&b| b == 0).filter(|t| !t.is_empty()).collect();
    let mut result = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        let status = String::from_utf8_lossy(tokens[i]);
        let code = status.chars().next().unwrap_or('M');
        i += 1;

        match code {
            'R' | 'C' => {
                if i + 1 >= tokens.len() {
                    break;
                }
                let from_str = String::from_utf8_lossy(tokens[i]);
                let to_str = String::from_utf8_lossy(tokens[i + 1]);
                i += 2;
                let from = RepoRelPath::parse(from_str.as_ref())
                    .map_err(|e| GitError::InvalidPath(e.to_string()))?;
                let to = RepoRelPath::parse(to_str.as_ref())
                    .map_err(|e| GitError::InvalidPath(e.to_string()))?;
                result.push(ChangedFile {
                    path: to,
                    kind: ChangeKind::Renamed { from },
                });
            }
            'A' | 'M' | 'D' | 'T' => {
                if i >= tokens.len() {
                    break;
                }
                let path_str = String::from_utf8_lossy(tokens[i]);
                i += 1;
                let path = RepoRelPath::parse(path_str.as_ref())
                    .map_err(|e| GitError::InvalidPath(e.to_string()))?;
                let kind = match code {
                    'A' => ChangeKind::Added,
                    'D' => ChangeKind::Deleted,
                    _ => ChangeKind::Modified,
                };
                result.push(ChangedFile { path, kind });
            }
            _ => {
                if i < tokens.len() {
                    i += 1;
                }
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nul_delimited_modifies_and_renames() {
        let raw = b"M\0src/a.rs\0R100\0src/old.ts\0src/new.ts\0D\0src/gone.rs\0";
        let files = parse_name_status_nul(raw).unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].path.as_str(), "src/a.rs");
        assert_eq!(files[0].kind, ChangeKind::Modified);
        assert_eq!(files[1].path.as_str(), "src/new.ts");
        assert!(
            matches!(files[1].kind, ChangeKind::Renamed { ref from } if from.as_str() == "src/old.ts")
        );
        assert_eq!(files[2].kind, ChangeKind::Deleted);
    }
}
