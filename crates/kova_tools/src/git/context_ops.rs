//! Commands used by the Git context submenu. Callers schedule these synchronous operations on
//! a background executor; command arguments are passed separately to avoid shell expansion.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use kova_config::{ChildProcessEnvironment, WorktreePathBoundary, redact_sensitive_text};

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

impl GitContextOperation {
    /// Returns `true` when executing this operation against a dirty worktree risks losing local
    /// changes unless explicitly confirmed by the caller.
    #[must_use]
    pub const fn is_destructive(&self) -> bool {
        matches!(
            self,
            Self::Rollback(_) | Self::Merge(_) | Self::Rebase(_) | Self::Unstash
        )
    }
}

impl GitRepository {
    /// Executes one context-menu command and returns its output for the status bar.
    ///
    /// Destructive operations against a dirty worktree fail with
    /// [`GitError::ConfirmationRequired`]; call [`Self::run_context_operation_with_confirmation`]
    /// with `confirmed = true` after explicit user confirmation.
    ///
    /// # Errors
    /// Returns an error when the command fails, its path/revision is invalid, or explicit
    /// confirmation is required for a dirty worktree.
    pub fn run_context_operation(&self, operation: &GitContextOperation) -> GitResult<String> {
        self.run_context_operation_with_confirmation(operation, false)
    }

    /// Executes one context-menu command, allowing destructive operations against a dirty worktree
    /// only when `confirmed` is `true`.
    ///
    /// # Errors
    /// Returns an error when the command fails, its path/revision is invalid, or `confirmed` is
    /// `false` while the worktree has uncommitted changes that could be lost.
    pub fn run_context_operation_with_confirmation(
        &self,
        operation: &GitContextOperation,
        confirmed: bool,
    ) -> GitResult<String> {
        if operation.is_destructive() && !confirmed {
            self.require_clean_worktree_or_confirm(operation)?;
        }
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

    fn require_clean_worktree_or_confirm(&self, operation: &GitContextOperation) -> GitResult<()> {
        let status = self.status()?;
        let affected: Vec<String> = match operation {
            GitContextOperation::Rollback(path) => {
                let target = self.relative_path(path)?;
                let prefix = format!("{target}/");
                status
                    .into_iter()
                    .filter(|entry| {
                        target == "." || entry.path == target || entry.path.starts_with(&prefix)
                    })
                    .map(|entry| entry.path)
                    .collect()
            }
            GitContextOperation::Merge(_)
            | GitContextOperation::Rebase(_)
            | GitContextOperation::Unstash => status.into_iter().map(|entry| entry.path).collect(),
            GitContextOperation::Add(_)
            | GitContextOperation::Push
            | GitContextOperation::Stash(_) => Vec::new(),
        };
        if !affected.is_empty() {
            return Err(GitError::ConfirmationRequired { files: affected });
        }
        Ok(())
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
        let (working_dir, child_env) = self.git_process_boundary("show")?;
        let output = Command::new("git")
            .args(["show", &format!("{revision}:{path}")])
            .env_clear()
            .envs(child_env.variables())
            .current_dir(working_dir)
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(GitError::RemoteCommandFailed {
                op: "show",
                message: redact_sensitive_text(String::from_utf8_lossy(&output.stderr).trim()),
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

    fn git_process_boundary(
        &self,
        op: &'static str,
    ) -> GitResult<(std::path::PathBuf, ChildProcessEnvironment)> {
        let boundary = WorktreePathBoundary::new(self.workdir(), &[]).map_err(|error| {
            GitError::RemoteCommandFailed {
                op,
                message: format!("invalid worktree root: {error}"),
            }
        })?;
        let mut overrides = BTreeMap::new();
        overrides.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
        let child_env = ChildProcessEnvironment::from_process(&overrides).map_err(|error| {
            GitError::RemoteCommandFailed {
                op,
                message: format!("git child environment rejected: {error}"),
            }
        })?;
        Ok((boundary.root().to_path_buf(), child_env))
    }

    fn run_context_git(&self, op: &'static str, args: &[&str]) -> GitResult<String> {
        let (working_dir, child_env) = self.git_process_boundary(op)?;
        let output = Command::new("git")
            .args(args)
            .env_clear()
            .envs(child_env.variables())
            .current_dir(working_dir)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| GitError::RemoteCommandFailed {
                op,
                message: redact_sensitive_text(&error.to_string()),
            })?;
        let stdout = redact_sensitive_text(String::from_utf8_lossy(&output.stdout).trim());
        let stderr = redact_sensitive_text(String::from_utf8_lossy(&output.stderr).trim());
        if !output.status.success() {
            return Err(GitError::RemoteCommandFailed {
                op,
                message: if stderr.is_empty() { stdout } else { stderr },
            });
        }
        Ok(if stdout.is_empty() { stderr } else { stdout })
    }
}

pub(crate) fn validate_revision(revision: &str) -> GitResult<()> {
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
