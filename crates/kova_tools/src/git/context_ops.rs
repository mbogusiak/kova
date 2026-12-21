//! Commands used by the Git context submenu. Callers schedule these synchronous operations on
//! a background executor; command arguments are passed separately to avoid shell expansion.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use kova_config::{ChildProcessEnvironment, WorktreePathBoundary, redact_sensitive_text};

use super::{GitError, GitRepository, GitResult};

/// Mode for `git reset` invoked from the Git context submenu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitResetMode {
    /// Keep index and working tree (`git reset --soft`).
    Soft,
    /// Reset index, keep working tree (`git reset --mixed`).
    Mixed,
    /// Discard index and working tree changes (`git reset --hard`).
    Hard,
}

impl GitResetMode {
    const fn flag(self) -> &'static str {
        match self {
            Self::Soft => "--soft",
            Self::Mixed => "--mixed",
            Self::Hard => "--hard",
        }
    }
}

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
    /// Create a lightweight Git tag pointing at `HEAD`.
    CreateTag(String),
    /// Reset `HEAD` to `revision` using `mode`.
    ResetHead {
        /// Soft, mixed, or hard reset mode.
        mode: GitResetMode,
        /// Target revision (e.g. `HEAD~1`).
        revision: String,
    },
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
            Self::Rollback(_)
                | Self::Merge(_)
                | Self::Rebase(_)
                | Self::ResetHead {
                    mode: GitResetMode::Hard,
                    ..
                }
                | Self::Unstash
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
            GitContextOperation::Push => match self.run_context_git("push", &["push"]) {
                Ok(out) => Ok(out),
                Err(GitError::RemoteCommandFailed { ref message, .. })
                    if message.contains("has no upstream branch")
                        || message.contains("set-upstream") =>
                {
                    self.run_context_git("push", &["push", "--set-upstream", "origin", "HEAD"])
                }
                Err(err) => Err(err),
            },
            GitContextOperation::Merge(revision) => {
                validate_revision(revision)?;
                self.run_context_git("merge", &["merge", "--", revision])
            }
            GitContextOperation::Rebase(revision) => {
                validate_revision(revision)?;
                self.run_context_git("rebase", &["rebase", "--", revision])
            }
            GitContextOperation::CreateTag(tag_name) => {
                validate_revision(tag_name)?;
                self.run_context_git("tag", &["tag", "--", tag_name])
            }
            GitContextOperation::ResetHead { mode, revision } => {
                validate_revision(revision)?;
                self.run_context_git("reset", &["reset", mode.flag(), revision])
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
            | GitContextOperation::ResetHead {
                mode: GitResetMode::Hard,
                ..
            }
            | GitContextOperation::Unstash => status.into_iter().map(|entry| entry.path).collect(),
            GitContextOperation::Add(_)
            | GitContextOperation::Push
            | GitContextOperation::CreateTag(_)
            | GitContextOperation::ResetHead {
                mode: GitResetMode::Soft | GitResetMode::Mixed,
                ..
            }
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

    /// Lists configured remotes (`git remote -v`) with credentials redacted.
    ///
    /// # Errors
    /// Returns an error when `git remote -v` fails.
    pub fn list_remotes(&self) -> GitResult<String> {
        self.run_context_git("remote", &["remote", "-v"])
    }

    /// Resolves a browser-openable HTTPS URL for the repository (and optional `rel_path` on the
    /// current branch/commit), supporting GitHub, GitLab, and Bitbucket SSH/HTTPS remotes.
    ///
    /// # Errors
    /// Returns an error when no remote is configured or its URL cannot be mapped to HTTPS.
    pub fn remote_web_url(&self, rel_path: Option<&str>) -> GitResult<String> {
        let raw_url = self
            .run_context_git("remote", &["remote", "get-url", "origin"])
            .or_else(|_| {
                let names = self.run_context_git("remote", &["remote"])?;
                let first = names
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .ok_or_else(|| GitError::Gix("no Git remotes configured".to_owned()))?;
                self.run_context_git("remote", &["remote", "get-url", first])
            })?;
        let base = normalize_remote_to_https(&raw_url).ok_or_else(|| {
            GitError::Gix(format!("unsupported remote URL format: {}", raw_url.trim()))
        })?;
        let Some(path) = rel_path
            .map(str::trim)
            .filter(|p| !p.is_empty() && *p != ".")
        else {
            return Ok(base);
        };
        let normalized_path = self.relative_path(path)?;
        let ref_name = match self.head()? {
            super::HeadState::Branch(name)
            | super::HeadState::Detached(name)
            | super::HeadState::Unborn(name) => name,
        };
        let encoded_path = normalized_path.replace(' ', "%20");
        if base.contains("gitlab") {
            Ok(format!("{base}/-/blob/{ref_name}/{encoded_path}"))
        } else if base.contains("bitbucket") {
            Ok(format!("{base}/src/{ref_name}/{encoded_path}"))
        } else {
            Ok(format!("{base}/blob/{ref_name}/{encoded_path}"))
        }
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

pub(crate) fn normalize_remote_to_https(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    if let Some(rest) = trimmed.strip_prefix("https://") {
        let host_and_path = rest.rsplit_once('@').map_or(rest, |(_, rhs)| rhs);
        return (!host_and_path.is_empty()).then(|| format!("https://{host_and_path}"));
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        let host_and_path = rest.rsplit_once('@').map_or(rest, |(_, rhs)| rhs);
        return (!host_and_path.is_empty()).then(|| format!("http://{host_and_path}"));
    }
    if let Some(rest) = trimmed.strip_prefix("ssh://") {
        let without_user = rest.rsplit_once('@').map_or(rest, |(_, rhs)| rhs);
        return (!without_user.is_empty()).then(|| format!("https://{without_user}"));
    }
    // SCP-like syntax: `git@github.com:org/repo`
    if let Some((_, rhs)) = trimmed.split_once('@')
        && let Some((host, path)) = rhs.split_once(':')
        && !host.is_empty()
        && !path.is_empty()
    {
        return Some(format!("https://{host}/{path}"));
    }
    None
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

    #[test]
    fn normalizes_ssh_and_https_remotes_without_leaking_credentials() {
        assert_eq!(
            normalize_remote_to_https("git@github.com:mbogusiak/kova.git").as_deref(),
            Some("https://github.com/mbogusiak/kova")
        );
        assert_eq!(
            normalize_remote_to_https("ssh://git@gitlab.com/team/service.git").as_deref(),
            Some("https://gitlab.com/team/service")
        );
        assert_eq!(
            normalize_remote_to_https("https://token@github.com/mbogusiak/kova.git").as_deref(),
            Some("https://github.com/mbogusiak/kova")
        );
        assert_eq!(normalize_remote_to_https("/local/bare/repo"), None);
    }
}
