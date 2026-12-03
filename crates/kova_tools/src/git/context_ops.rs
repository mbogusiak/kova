//! Commands used by the Git context submenu. Callers schedule these synchronous operations on
//! a background executor; command arguments are passed separately to avoid shell expansion.

use std::path::Path;
use std::process::{Command, Stdio};

use super::{GitError, GitRepository, GitResult};

/// A repository operation exposed by the Git context submenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitContextOperation {
    /// Stage a file or directory.
    Add(String),
    /// Discard local and staged edits to a tracked file or directory.
    Rollback(String),
    /// Push the current branch to its configured upstream.
    Push,
    /// Merge the named branch or commit into the current branch.
    Merge(String),
    /// Rebase the current branch onto the named branch or commit.
    Rebase(String),
    /// Stash working-tree changes with an optional message.
    Stash(String),
    /// Apply and remove the most recent stash entry.
    Unstash,
}

impl GitRepository {
    /// Executes one context-menu command and returns its output for the status bar.
    ///
    /// # Errors
    /// Returns an error when the command fails or its path/revision is invalid.
    pub fn run_context_operation(&self, operation: &GitContextOperation) -> GitResult<String> {
        match operation {
            GitContextOperation::Add(path) => {
                let path = self.relative_path(path)?;
                self.run_context_git("add", &["add", "--", &path])
            }
            GitContextOperation::Rollback(path) => {
                let path = self.relative_path(path)?;
                self.run_context_git(
                    "restore",
                    &[
                        "restore",
                        "--source=HEAD",
                        "--staged",
                        "--worktree",
                        "--",
                        &path,
                    ],
                )
            }
            GitContextOperation::Push => self.run_context_git("push", &["push"]),
            GitContextOperation::Merge(revision) => {
                validate_revision(revision)?;
                self.run_context_git("merge", &["merge", "--", revision])
            }
            GitContextOperation::Rebase(revision) => {
                validate_revision(revision)?;
                self.run_context_git("rebase", &["rebase", "--", revision])
            }
            GitContextOperation::Stash(message) => {
                if message.trim().is_empty() {
                    self.run_context_git("stash", &["stash", "push"])
                } else {
                    self.run_context_git("stash", &["stash", "push", "-m", message])
                }
            }
            GitContextOperation::Unstash => self.run_context_git("stash", &["stash", "pop"]),
        }
    }

    /// Resolves a revision to a full commit ID for compare and history actions.
    ///
    /// # Errors
    /// Returns an error if `revision` cannot resolve to a commit.
    pub fn resolve_revision(&self, revision: &str) -> GitResult<String> {
        validate_revision(revision)?;
        self.run_context_git(
            "rev-parse",
            &["rev-parse", "--verify", &format!("{revision}^{{commit}}")],
        )
    }

    /// Reads a file as stored in a commit, returning its exact bytes.
    ///
    /// # Errors
    /// Returns an error when the revision or file cannot be found.
    pub fn revision_contents(&self, revision: &str, path: impl AsRef<Path>) -> GitResult<Vec<u8>> {
        let revision = self.resolve_revision(revision)?;
        let path = self.relative_path(path)?;
        let output = Command::new("git")
            .args(["show", &format!("{revision}:{path}")])
            .current_dir(self.workdir())
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(GitError::RemoteCommandFailed {
                op: "show",
                message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(output.stdout)
    }

    /// Lists commit IDs touching a repository-relative path, newest first.
    ///
    /// # Errors
    /// Returns an error when the path is invalid or Git cannot read history.
    pub fn file_history(&self, path: impl AsRef<Path>, limit: usize) -> GitResult<Vec<String>> {
        self.file_history_for_selection(path, None, limit, 0)
    }

    /// Lists commit IDs touching a file, optionally restricted to changes in selected text.
    ///
    /// # Errors
    /// Returns an error when the path is invalid or Git cannot read history.
    pub fn file_history_for_selection(
        &self,
        path: impl AsRef<Path>,
        selection: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> GitResult<Vec<String>> {
        let path = self.relative_path(path)?;
        let count = limit.clamp(1, 1000).to_string();
        let skip = format!("--skip={offset}");
        let search = selection.map(|text| format!("-S{text}"));
        let mut args = vec!["log", "--format=%H", "-n", &count, &skip];
        if let Some(search) = search.as_deref() {
            args.push(search);
        }
        args.extend(["--", &path]);
        let output = self.run_context_git("log", &args)?;
        Ok(output.lines().map(str::to_owned).collect())
    }

    fn run_context_git(&self, op: &'static str, args: &[&str]) -> GitResult<String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(self.workdir())
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()
            .map_err(|error| GitError::RemoteCommandFailed {
                op,
                message: error.to_string(),
            })?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if !output.status.success() {
            return Err(GitError::RemoteCommandFailed {
                op,
                message: if stderr.is_empty() { stdout } else { stderr },
            });
        }
        Ok(if stdout.is_empty() { stderr } else { stdout })
    }
}

fn validate_revision(revision: &str) -> GitResult<()> {
    if revision.trim().is_empty()
        || revision.starts_with('-')
        || revision.contains(['\n', '\r', '\0'])
    {
        return Err(GitError::Gix("invalid Git revision".to_owned()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_option_like_revisions() {
        assert!(validate_revision("--delete").is_err());
        assert!(validate_revision("").is_err());
        assert!(validate_revision("main").is_ok());
    }
}
