//! Headless coordinator binding `kova_tools::git` worktree lifecycle operations to
//! `kova_core::WorkspaceContexts` and stable [`WorktreeId`] identities.
//!
//! This module has no GPU/UI dependencies and guarantees that:
//! - `main BASE` is always listed first and cannot be removed,
//! - new task worktrees receive a stable [`WorktreeId`] derived from their canonical root,
//! - failed Git or context operations never leave partial mutations in [`WorkspaceContexts`],
//! - removing an active linked worktree atomically returns the active context to `main BASE`.

use std::path::{Path, PathBuf};

use kova_config::{KovaPaths, ProjectConfigDocument, ProjectWorktreeConfig};
use kova_core::project::is_safe_relative_path;
use kova_core::{ProjectError, ProjectId, WorkspaceContexts, WorktreeId};
use kova_tools::git::{
    GitError, GitRepository, WorktreeAddRequest, WorktreeEntry, WorktreeRemoveOptions,
    WorktreeRemoveOutcome,
};

/// Failure returned by headless worktree lifecycle operations.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeLifecycleError {
    /// Underlying Git worktree operation failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// Workspace context registry operation failed.
    #[error(transparent)]
    Project(#[from] ProjectError),
}

/// Result alias for headless worktree lifecycle operations.
pub type WorktreeLifecycleResult<T> = Result<T, WorktreeLifecycleError>;

/// A Git worktree entry enriched with its stable Kova identity and registration state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedWorktree {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Stable identity derived from the canonical worktree root (`Some` when present on disk).
    pub worktree_id: Option<WorktreeId>,
    /// Underlying Git worktree metadata (`root`, `role`, `head`, `status`, lock/prunable flags).
    pub entry: WorktreeEntry,
    /// Whether this worktree is registered in [`WorkspaceContexts`].
    pub is_registered: bool,
    /// Whether this worktree is currently active in [`WorkspaceContexts`].
    pub is_active: bool,
}

/// Lists all Git worktrees for `project_id`, pairing each entry with its stable [`WorktreeId`]
/// and [`WorkspaceContexts`] registration/active flags.
///
/// The `main BASE` worktree is always returned at index `0`.
///
/// # Errors
/// Returns [`WorktreeLifecycleError::Project`] if `project_id` is not registered or path hashing
/// fails, or [`WorktreeLifecycleError::Git`] if Git worktree inspection fails.
pub fn list_managed_worktrees(
    repo: &GitRepository,
    contexts: &WorkspaceContexts,
    project_id: &ProjectId,
    paths: &KovaPaths,
) -> WorktreeLifecycleResult<Vec<ManagedWorktree>> {
    let project =
        contexts
            .projects
            .get(project_id)
            .ok_or_else(|| ProjectError::InvalidWorkspaceContext {
                message: format!("project `{project_id}` is not registered"),
            })?;

    let entries = repo.list_worktrees()?;
    let mut managed = Vec::with_capacity(entries.len());

    for entry in entries {
        let worktree_id = if !entry.is_prunable && entry.root.is_dir() {
            Some(WorktreeId::from_root(&entry.root, paths)?)
        } else {
            None
        };
        let is_registered = worktree_id
            .as_ref()
            .is_some_and(|id| project.worktrees.contains_key(id));
        let is_active = worktree_id.as_ref().is_some_and(|id| {
            contexts
                .active
                .as_ref()
                .is_some_and(|active| &active.project_id == project_id && &active.worktree_id == id)
        });

        managed.push(ManagedWorktree {
            project_id: project_id.clone(),
            worktree_id,
            entry,
            is_registered,
            is_active,
        });
    }

    Ok(managed)
}

/// Creates a new linked task worktree via Git and registers it in `contexts` after success.
///
/// Validates `contexts` and `project_id` before invoking Git so a rejected context never leaves
/// an unregistered checkout on disk.
///
/// # Errors
/// Returns [`WorktreeLifecycleError::Project`] when `contexts` or `project_id` is invalid or
/// registration fails, or [`WorktreeLifecycleError::Git`] when Git refuses to create the worktree.
pub fn create_task_worktree(
    repo: &GitRepository,
    contexts: &mut WorkspaceContexts,
    project_id: &ProjectId,
    request: &WorktreeAddRequest,
    paths: &KovaPaths,
) -> WorktreeLifecycleResult<ManagedWorktree> {
    contexts.validate(paths)?;
    if !contexts.projects.contains_key(project_id) {
        return Err(ProjectError::InvalidWorkspaceContext {
            message: format!("project `{project_id}` is not registered"),
        }
        .into());
    }

    let primary_root = contexts
        .projects
        .get(project_id)
        .map(|project| project.root.clone());

    let entry = repo.add_worktree(request)?;
    if let Some(source_root) = primary_root
        && let Ok(Some(doc)) = ProjectConfigDocument::load_optional(&source_root)
        && !doc.config().worktree.is_empty()
    {
        drop(apply_worktree_setup(
            &source_root,
            &entry.root,
            &doc.config().worktree,
        ));
    }
    let worktree_id = contexts.register_worktree(project_id, &entry.root, paths)?;

    Ok(ManagedWorktree {
        project_id: project_id.clone(),
        worktree_id: Some(worktree_id),
        entry,
        is_registered: true,
        is_active: false,
    })
}

/// Removes a linked task worktree via Git and unregisters it from `contexts` after success.
///
/// Always refuses to remove `main BASE`. Refuses dirty worktrees unless `options.confirm_dirty`
/// is `true`. If the removed worktree was active, `contexts.active` atomically falls back to
/// `main BASE`. On any error, `contexts` is left unchanged.
///
/// # Errors
/// Returns [`WorktreeLifecycleError::Project`] when the project or worktree is not registered,
/// or [`WorktreeLifecycleError::Git`] when `main BASE` is targeted, the worktree is dirty without
/// confirmation, locked, or `git worktree remove` fails.
pub fn remove_task_worktree(
    repo: &GitRepository,
    contexts: &mut WorkspaceContexts,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    options: WorktreeRemoveOptions,
    paths: &KovaPaths,
) -> WorktreeLifecycleResult<WorktreeRemoveOutcome> {
    let target_root = {
        let project = contexts.projects.get(project_id).ok_or_else(|| {
            ProjectError::InvalidWorkspaceContext {
                message: format!("project `{project_id}` is not registered"),
            }
        })?;
        let worktree = project.worktrees.get(worktree_id).ok_or_else(|| {
            ProjectError::InvalidWorkspaceContext {
                message: format!(
                    "worktree `{worktree_id}` is not registered in project `{project_id}`"
                ),
            }
        })?;
        if project.is_main_worktree(worktree_id) {
            return Err(GitError::CannotRemoveMainWorktree(worktree.root.clone()).into());
        }
        worktree.root.clone()
    };

    let outcome = repo.remove_worktree(&target_root, options)?;
    contexts.unregister_worktree(project_id, worktree_id, paths)?;
    Ok(outcome)
}

/// Summary of files copied/symlinked and optional `post_create` hook for a new worktree
/// (`KOVA-158`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeSetupReport {
    /// Repository-relative paths copied from the primary checkout.
    pub copied: Vec<PathBuf>,
    /// Repository-relative paths symlinked from the primary checkout.
    pub symlinked: Vec<PathBuf>,
    /// Optional `post_create` command declared in `kova.toml [worktree]`.
    pub post_create_command: Option<String>,
}

/// Applies `kova.toml [worktree]` auto-setup (`copy_files`, `symlink_files`, `post_create`)
/// from `source_root` into `worktree_root`, strictly rejecting unsafe/escaping relative paths
/// (`KOVA-158`).
#[must_use]
pub fn apply_worktree_setup(
    source_root: &Path,
    worktree_root: &Path,
    config: &ProjectWorktreeConfig,
) -> WorktreeSetupReport {
    let mut report = WorktreeSetupReport {
        copied: Vec::new(),
        symlinked: Vec::new(),
        post_create_command: config
            .post_create
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };

    for raw in &config.copy_files {
        let rel = PathBuf::from(raw.trim());
        if !is_safe_relative_path(&rel) {
            continue;
        }
        let src = source_root.join(&rel);
        let dst = worktree_root.join(&rel);
        if !src.is_file() || dst.exists() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            drop(std::fs::create_dir_all(parent));
        }
        if std::fs::copy(&src, &dst).is_ok() {
            report.copied.push(rel);
        }
    }

    #[cfg(unix)]
    for raw in &config.symlink_files {
        let rel = PathBuf::from(raw.trim());
        if !is_safe_relative_path(&rel) {
            continue;
        }
        let src = source_root.join(&rel);
        let dst = worktree_root.join(&rel);
        if !src.exists() || dst.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            drop(std::fs::create_dir_all(parent));
        }
        if std::os::unix::fs::symlink(&src, &dst).is_ok() {
            report.symlinked.push(rel);
        }
    }

    report
}

/// Synchronizes all live Git worktrees of `project_id` into `contexts`, registering any
/// discovered linked worktrees that are not yet tracked, and returns the updated managed list.
///
/// # Errors
/// Returns [`WorktreeLifecycleError::Project`] or [`WorktreeLifecycleError::Git`] if listing or
/// registration fails.
pub fn sync_worktrees_into_contexts(
    repo: &GitRepository,
    contexts: &mut WorkspaceContexts,
    project_id: &ProjectId,
    paths: &KovaPaths,
) -> WorktreeLifecycleResult<Vec<ManagedWorktree>> {
    if !contexts.projects.contains_key(project_id) {
        return Err(ProjectError::InvalidWorkspaceContext {
            message: format!("project `{project_id}` is not registered"),
        }
        .into());
    }

    let entries = repo.list_worktrees()?;
    for entry in entries {
        if entry.is_prunable || !entry.root.is_dir() {
            continue;
        }
        let worktree_id = WorktreeId::from_root(&entry.root, paths)?;
        let already_registered = contexts
            .projects
            .get(project_id)
            .is_some_and(|project| project.worktrees.contains_key(&worktree_id));
        if !already_registered {
            contexts.register_worktree(project_id, &entry.root, paths)?;
        }
    }

    list_managed_worktrees(repo, contexts, project_id, paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_worktree_setup_copies_safe_files_and_rejects_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("main");
        let dst = dir.path().join("wt");
        std::fs::create_dir_all(src.join("backend")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join(".env.local"), "PORT=8080\n").unwrap();
        std::fs::write(src.join("backend/application-local.yml"), "spring: {}\n").unwrap();

        let cfg = ProjectWorktreeConfig {
            copy_files: vec![
                ".env.local".to_owned(),
                "backend/application-local.yml".to_owned(),
                "../escape.txt".to_owned(),
            ],
            symlink_files: vec![],
            post_create: Some("pnpm install --prefer-offline".to_owned()),
        };

        let report = apply_worktree_setup(&src, &dst, &cfg);
        assert_eq!(report.copied.len(), 2);
        assert_eq!(
            std::fs::read_to_string(dst.join(".env.local")).unwrap(),
            "PORT=8080\n"
        );
        assert!(dst.join("backend/application-local.yml").is_file());
        assert_eq!(
            report.post_create_command.as_deref(),
            Some("pnpm install --prefer-offline")
        );
    }
}
