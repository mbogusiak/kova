//! Headless Git worktree lifecycle operations (`list`, `add`, `remove`, `prune`).
//!
//! Uses `gix` for repository/main-worktree discovery and working-tree status inspection, and
//! delegates worktree mutations to `git worktree` without shell expansion under the
//! KOVA-093 process environment and path boundary.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use kova_config::{ChildProcessEnvironment, WorktreePathBoundary, redact_sensitive_text};

use super::branches::validate_branch_short_name;
use super::context_ops::validate_revision;
use super::repo::{ChangeKind, FileStatus, GitRepository, HeadState, canonicalize_lenient};
use super::{GitError, GitResult};

/// Role of a Git worktree within a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorktreeRole {
    /// Primary repository checkout (`main BASE`) — always first in listings and non-removable.
    MainBase,
    /// Additional worktree created via `git worktree add`.
    Linked,
}

/// Summary of working-tree cleanliness and change counts for a single worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeStatus {
    /// `true` when the worktree has no staged, unstaged, untracked, or conflicted files.
    pub is_clean: bool,
    /// Number of paths with staged changes (`HEAD` vs index).
    pub staged_count: usize,
    /// Number of tracked paths with unstaged modifications/deletions (excluding untracked/conflicted).
    pub unstaged_count: usize,
    /// Number of untracked files.
    pub untracked_count: usize,
    /// Number of paths with unresolved merge conflicts.
    pub conflicted_count: usize,
    /// Repository-relative paths contributing to a dirty worktree.
    pub dirty_paths: Vec<String>,
}

impl WorktreeStatus {
    /// Computes a [`WorktreeStatus`] summary from [`FileStatus`] entries returned by `gix`.
    #[must_use]
    pub fn from_file_statuses(statuses: &[FileStatus]) -> Self {
        let mut staged_count = 0usize;
        let mut unstaged_count = 0usize;
        let mut untracked_count = 0usize;
        let mut conflicted_count = 0usize;
        let mut dirty_paths = Vec::with_capacity(statuses.len());

        for status in statuses {
            let is_conflicted = status.staged == Some(ChangeKind::Conflicted)
                || status.unstaged == Some(ChangeKind::Conflicted);
            if is_conflicted {
                conflicted_count += 1;
            }
            if status.staged.is_some() {
                staged_count += 1;
            }
            match status.unstaged {
                Some(ChangeKind::Untracked) => untracked_count += 1,
                Some(ChangeKind::Conflicted) | None => {}
                Some(_) => unstaged_count += 1,
            }
            dirty_paths.push(status.path.clone());
        }

        Self {
            is_clean: dirty_paths.is_empty(),
            staged_count,
            unstaged_count,
            untracked_count,
            conflicted_count,
            dirty_paths,
        }
    }
}

/// Metadata and live status for one Git worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    /// Canonical physical root directory of the worktree.
    pub root: PathBuf,
    /// Role: [`WorktreeRole::MainBase`] or [`WorktreeRole::Linked`].
    pub role: WorktreeRole,
    /// Current `HEAD` state (branch, unborn branch, or detached short SHA).
    pub head: Option<HeadState>,
    /// Commit OID reported by `git worktree list --porcelain` (when not unborn).
    pub head_oid: Option<String>,
    /// Cleanliness and change counts (`None` only when the worktree is prunable or missing on disk).
    pub status: Option<WorktreeStatus>,
    /// Whether the worktree is locked (`git worktree lock`).
    pub is_locked: bool,
    /// Optional lock reason recorded by Git.
    pub lock_reason: Option<String>,
    /// Whether the physical directory is missing and can be pruned (`git worktree prune`).
    pub is_prunable: bool,
}

impl WorktreeEntry {
    /// Returns the checked-out branch short name when `HEAD` points to a branch.
    #[must_use]
    pub fn branch(&self) -> Option<&str> {
        match &self.head {
            Some(HeadState::Branch(name) | HeadState::Unborn(name)) => Some(name.as_str()),
            Some(HeadState::Detached(_)) | None => None,
        }
    }
}

/// Branch specification used when adding a new Git worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeBranchSpec {
    /// Create a new local branch `branch` starting at `base` (or current `HEAD` when `None`).
    NewBranch {
        /// Short name of the new branch to create (e.g. `feat/task-1`).
        branch: String,
        /// Optional base revision (`main`, tag, or commit SHA); defaults to `HEAD`.
        base: Option<String>,
    },
    /// Attach an existing local branch to the new worktree.
    ExistingBranch {
        /// Short name of an existing local branch not checked out in another worktree.
        branch: String,
    },
    /// Check out a detached `HEAD` at `base` (or current `HEAD` when `None`).
    Detached {
        /// Optional base revision; defaults to `HEAD`.
        base: Option<String>,
    },
}

/// Request parameters for [`GitRepository::add_worktree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeAddRequest {
    /// Target filesystem path for the new linked worktree (must not already exist).
    pub target_path: PathBuf,
    /// Branch or detached `HEAD` configuration for the new worktree.
    pub branch_spec: WorktreeBranchSpec,
}

/// Options controlling [`GitRepository::remove_worktree`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorktreeRemoveOptions {
    /// Must be `true` to remove a worktree that has uncommitted or untracked changes.
    pub confirm_dirty: bool,
}

/// Summary returned after successfully removing a linked worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRemoveOutcome {
    /// Canonical root path of the removed worktree.
    pub removed_root: PathBuf,
    /// Branch that was checked out in the removed worktree, if any.
    pub branch: Option<String>,
    /// Whether removal ran with `--force` due to explicit dirty confirmation.
    pub forced: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum PorcelainLock {
    #[default]
    Unlocked,
    Locked(Option<String>),
}

#[derive(Debug, Default)]
struct RawPorcelainWorktree {
    path: Option<PathBuf>,
    head_oid: Option<String>,
    branch_ref: Option<String>,
    detached: bool,
    bare: bool,
    lock: PorcelainLock,
    prunable: bool,
}

impl GitRepository {
    /// Lists canonical physical root paths of all live, non-bare, non-prunable worktrees
    /// belonging to this repository without inspecting `HEAD` or working-tree status.
    ///
    /// The primary repository (`main BASE`) is always returned at index `0` when present on disk,
    /// followed by linked worktrees sorted deterministically by canonical root path.
    ///
    /// # Errors
    /// Fails when the primary repository workdir cannot be resolved or
    /// `git worktree list --porcelain` fails.
    pub fn list_worktree_roots(&self) -> GitResult<Vec<PathBuf>> {
        let main_root = self.main_workdir()?;
        let output = run_worktree_git(
            &main_root,
            "worktree list",
            &["worktree", "list", "--porcelain"],
        )?;
        let raw_entries = parse_porcelain_worktrees(&output);

        let mut has_main = false;
        let mut linked_roots: Vec<PathBuf> = Vec::new();

        for raw in raw_entries {
            if raw.bare || raw.prunable {
                continue;
            }
            let Some(raw_path) = raw.path else {
                continue;
            };
            let root = canonicalize_lenient(&raw_path);
            if !root.is_dir() {
                continue;
            }
            if root == main_root {
                has_main = true;
            } else {
                linked_roots.push(root);
            }
        }

        linked_roots.sort();

        let mut result = Vec::with_capacity(linked_roots.len() + 1);
        if has_main || main_root.is_dir() {
            result.push(main_root);
        }
        result.extend(linked_roots);
        Ok(result)
    }

    /// Lists all worktrees using only `git worktree list --porcelain` without running `git status`
    /// inside each worktree.
    ///
    /// Takes a few milliseconds even with dozens of linked worktrees. `status` is always `None`.
    ///
    /// # Errors
    /// Fails when `git worktree list --porcelain` fails or the main workdir cannot be resolved.
    pub fn list_worktrees_porcelain(&self) -> GitResult<Vec<WorktreeEntry>> {
        let main_root = self.main_workdir()?;
        let output = run_worktree_git(
            &main_root,
            "worktree list",
            &["worktree", "list", "--porcelain"],
        )?;
        let raw_entries = parse_porcelain_worktrees(&output);

        let mut main_entry: Option<WorktreeEntry> = None;
        let mut linked_entries: Vec<WorktreeEntry> = Vec::new();

        for raw in raw_entries {
            if raw.bare {
                continue;
            }
            let Some(raw_path) = raw.path else {
                continue;
            };
            let root = canonicalize_lenient(&raw_path);
            let is_main = root == main_root;
            let role = if is_main {
                WorktreeRole::MainBase
            } else {
                WorktreeRole::Linked
            };
            let head_oid = raw.head_oid.filter(|oid| !is_null_oid(oid));
            let head =
                head_from_porcelain(raw.branch_ref.as_deref(), raw.detached, head_oid.as_deref());
            let (is_locked, lock_reason) = match raw.lock {
                PorcelainLock::Locked(reason) => (true, reason),
                PorcelainLock::Unlocked => (false, None),
            };
            let entry = WorktreeEntry {
                root,
                role,
                head,
                head_oid,
                status: None,
                is_locked,
                lock_reason,
                is_prunable: raw.prunable,
            };
            if is_main {
                main_entry = Some(entry);
            } else {
                linked_entries.push(entry);
            }
        }

        linked_entries.sort_by(|a, b| a.root.cmp(&b.root));
        let mut result = Vec::with_capacity(linked_entries.len() + 1);
        if let Some(main) = main_entry {
            result.push(main);
        }
        result.extend(linked_entries);
        Ok(result)
    }

    /// Lists all worktrees belonging to this repository.
    ///
    /// The primary repository (`main BASE`, [`WorktreeRole::MainBase`]) is always returned at
    /// index `0`, even when invoked from a linked worktree. Linked worktrees follow in
    /// deterministic order sorted by their canonical root path.
    ///
    /// # Errors
    /// Fails when `git worktree list --porcelain` fails or a live worktree cannot be inspected.
    pub fn list_worktrees(&self) -> GitResult<Vec<WorktreeEntry>> {
        let main_root = self.main_workdir()?;
        let output = run_worktree_git(
            &main_root,
            "worktree list",
            &["worktree", "list", "--porcelain"],
        )?;
        let raw_entries = parse_porcelain_worktrees(&output);

        let mut main_entry: Option<WorktreeEntry> = None;
        let mut linked_entries: Vec<WorktreeEntry> = Vec::new();

        for raw in raw_entries {
            if raw.bare {
                continue;
            }
            let Some(raw_path) = raw.path else {
                continue;
            };
            let root = canonicalize_lenient(&raw_path);
            let is_main = root == main_root;
            let role = if is_main {
                WorktreeRole::MainBase
            } else {
                WorktreeRole::Linked
            };

            let head_oid = raw.head_oid.filter(|oid| !is_null_oid(oid));
            let (head, status) = if !raw.prunable && root.is_dir() {
                let wt_repo = Self::discover(&root)?;
                let wt_head = wt_repo.head()?;
                let wt_statuses = wt_repo.status()?;
                (
                    Some(wt_head),
                    Some(WorktreeStatus::from_file_statuses(&wt_statuses)),
                )
            } else {
                (
                    head_from_porcelain(
                        raw.branch_ref.as_deref(),
                        raw.detached,
                        head_oid.as_deref(),
                    ),
                    None,
                )
            };

            let (is_locked, lock_reason) = match raw.lock {
                PorcelainLock::Locked(reason) => (true, reason),
                PorcelainLock::Unlocked => (false, None),
            };

            let entry = WorktreeEntry {
                root,
                role,
                head,
                head_oid,
                status,
                is_locked,
                lock_reason,
                is_prunable: raw.prunable,
            };

            if is_main {
                main_entry = Some(entry);
            } else {
                linked_entries.push(entry);
            }
        }

        linked_entries.sort_by(|a, b| a.root.cmp(&b.root));

        let mut result = Vec::with_capacity(linked_entries.len() + 1);
        if let Some(main) = main_entry {
            result.push(main);
        } else {
            let main_repo = Self::discover(&main_root)?;
            let head = main_repo.head()?;
            let status = WorktreeStatus::from_file_statuses(&main_repo.status()?);
            result.push(WorktreeEntry {
                root: main_root,
                role: WorktreeRole::MainBase,
                head: Some(head),
                head_oid: None,
                status: Some(status),
                is_locked: false,
                lock_reason: None,
                is_prunable: false,
            });
        }
        result.extend(linked_entries);
        Ok(result)
    }

    /// Creates a new linked Git worktree after pre-flight validation.
    ///
    /// Rejects unborn repositories, invalid branch names or revisions, existing target paths,
    /// duplicate branch names, and branches already checked out in another worktree before
    /// invoking `git worktree add`.
    ///
    /// # Errors
    /// Returns [`GitError::UnbornHead`], [`GitError::WorktreePathAlreadyExists`],
    /// [`GitError::InvalidBranchName`], [`GitError::BranchAlreadyExists`],
    /// [`GitError::BranchNotFound`], [`GitError::BranchAlreadyCheckedOut`],
    /// [`GitError::CommitNotFound`], or [`GitError::RemoteCommandFailed`].
    pub fn add_worktree(&self, request: &WorktreeAddRequest) -> GitResult<WorktreeEntry> {
        if request.target_path.as_os_str().is_empty() {
            return Err(GitError::Gix("worktree target path is empty".to_owned()));
        }

        let main_root = self.main_workdir()?;
        let resolved_target = if request.target_path.is_absolute() {
            request.target_path.clone()
        } else {
            self.workdir().join(&request.target_path)
        };
        let canonical_target = canonicalize_lenient(&resolved_target);

        if fs::symlink_metadata(&resolved_target).is_ok()
            || fs::symlink_metadata(&canonical_target).is_ok()
        {
            return Err(GitError::WorktreePathAlreadyExists(canonical_target));
        }

        let repo = self.local();
        if repo.head().map_err(GitError::gix)?.is_unborn() {
            return Err(GitError::UnbornHead);
        }

        let existing_worktrees = self.list_worktrees()?;
        if existing_worktrees
            .iter()
            .any(|entry| entry.root == canonical_target)
        {
            return Err(GitError::WorktreePathAlreadyExists(canonical_target));
        }

        let target_str = resolved_target.to_str().ok_or_else(|| {
            GitError::Gix(format!(
                "worktree target path `{}` is not valid UTF-8",
                resolved_target.display()
            ))
        })?;

        let args = self.build_add_worktree_args(
            &repo,
            &existing_worktrees,
            target_str,
            &request.branch_spec,
        )?;
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_worktree_git(&main_root, "worktree add", &arg_refs)?;

        let final_root = canonicalize_lenient(&resolved_target);
        self.list_worktrees()?
            .into_iter()
            .find(|entry| entry.root == final_root)
            .ok_or(GitError::WorktreeNotFound(final_root))
    }

    fn build_add_worktree_args(
        &self,
        repo: &gix::Repository,
        existing_worktrees: &[WorktreeEntry],
        target_str: &str,
        branch_spec: &WorktreeBranchSpec,
    ) -> GitResult<Vec<String>> {
        let mut args: Vec<String> = vec!["worktree".to_owned(), "add".to_owned()];

        match branch_spec {
            WorktreeBranchSpec::NewBranch { branch, base } => {
                validate_branch_short_name(branch)?;
                let full_ref = format!("refs/heads/{branch}");
                if repo
                    .try_find_reference(&full_ref)
                    .map_err(GitError::gix)?
                    .is_some()
                {
                    return Err(GitError::BranchAlreadyExists(branch.clone()));
                }
                if let Some(base_rev) = base {
                    validate_revision(base_rev)?;
                    self.resolve_revision(base_rev)
                        .map_err(|_| GitError::CommitNotFound(base_rev.clone()))?;
                }
                args.push("-b".to_owned());
                args.push(branch.clone());
                args.push("--".to_owned());
                args.push(target_str.to_owned());
                if let Some(base_rev) = base {
                    args.push(base_rev.clone());
                }
            }
            WorktreeBranchSpec::ExistingBranch { branch } => {
                validate_branch_short_name(branch)?;
                let full_ref = format!("refs/heads/{branch}");
                if repo
                    .try_find_reference(&full_ref)
                    .map_err(GitError::gix)?
                    .is_none()
                {
                    return Err(GitError::BranchNotFound(branch.clone()));
                }
                if let Some(holder) = existing_worktrees
                    .iter()
                    .find(|entry| entry.branch() == Some(branch.as_str()))
                {
                    return Err(GitError::BranchAlreadyCheckedOut {
                        branch: branch.clone(),
                        worktree: holder.root.clone(),
                    });
                }
                args.push("--".to_owned());
                args.push(target_str.to_owned());
                args.push(branch.clone());
            }
            WorktreeBranchSpec::Detached { base } => {
                if let Some(base_rev) = base {
                    validate_revision(base_rev)?;
                    self.resolve_revision(base_rev)
                        .map_err(|_| GitError::CommitNotFound(base_rev.clone()))?;
                }
                args.push("--detach".to_owned());
                args.push("--".to_owned());
                args.push(target_str.to_owned());
                if let Some(base_rev) = base {
                    args.push(base_rev.clone());
                }
            }
        }

        Ok(args)
    }

    /// Safely removes a linked Git worktree.
    ///
    /// Always refuses to remove the `main BASE` worktree (regardless of `options.confirm_dirty`),
    /// refuses locked worktrees, and refuses dirty worktrees unless `options.confirm_dirty` is
    /// `true`. Never deletes directories directly outside `git worktree remove`.
    ///
    /// # Errors
    /// Returns [`GitError::WorktreeNotFound`], [`GitError::CannotRemoveMainWorktree`],
    /// [`GitError::WorktreeLocked`], [`GitError::DirtyWorktree`], or
    /// [`GitError::RemoteCommandFailed`].
    pub fn remove_worktree(
        &self,
        target: impl AsRef<Path>,
        options: WorktreeRemoveOptions,
    ) -> GitResult<WorktreeRemoveOutcome> {
        let main_root = self.main_workdir()?;
        let target_path = target.as_ref();
        let resolved_target = if target_path.is_absolute() {
            target_path.to_path_buf()
        } else {
            self.workdir().join(target_path)
        };
        let canonical_target = canonicalize_lenient(&resolved_target);

        let entries = self.list_worktrees_porcelain()?;
        let Some(entry) = entries
            .into_iter()
            .find(|entry| entry.root == canonical_target)
        else {
            return Err(GitError::WorktreeNotFound(canonical_target));
        };

        if entry.role == WorktreeRole::MainBase {
            return Err(GitError::CannotRemoveMainWorktree(entry.root));
        }

        if entry.is_locked {
            return Err(GitError::WorktreeLocked {
                path: entry.root,
                reason: entry.lock_reason,
            });
        }

        if !options.confirm_dirty && !entry.is_prunable && entry.root.is_dir() {
            let wt_repo = Self::discover(&entry.root)?;
            let wt_status = WorktreeStatus::from_file_statuses(&wt_repo.status()?);
            if !wt_status.is_clean {
                return Err(GitError::DirtyWorktree {
                    path: entry.root,
                    files: wt_status.dirty_paths,
                });
            }
        }

        let target_str = entry.root.to_str().ok_or_else(|| {
            GitError::Gix(format!(
                "worktree path `{}` is not valid UTF-8",
                entry.root.display()
            ))
        })?;

        if options.confirm_dirty {
            run_worktree_git(
                &main_root,
                "worktree remove",
                &["worktree", "remove", "--force", "--", target_str],
            )?;
        } else {
            run_worktree_git(
                &main_root,
                "worktree remove",
                &["worktree", "remove", "--", target_str],
            )?;
        }

        Ok(WorktreeRemoveOutcome {
            branch: entry.branch().map(str::to_owned),
            removed_root: entry.root,
            forced: options.confirm_dirty,
        })
    }

    /// Prunes stale worktree administrative metadata (`git worktree prune`).
    ///
    /// # Errors
    /// Returns [`GitError::RemoteCommandFailed`] when `git worktree prune` fails.
    pub fn prune_worktrees(&self) -> GitResult<String> {
        let main_root = self.main_workdir()?;
        run_worktree_git(&main_root, "worktree prune", &["worktree", "prune"])
    }

    /// Returns the canonical root of the primary (`main BASE`) repository checkout, even when
    /// `self` was discovered inside a linked worktree.
    pub(crate) fn main_workdir(&self) -> GitResult<PathBuf> {
        let repo = self.local();
        let main_repo = repo.main_repo().map_err(GitError::gix)?;
        let workdir = main_repo.workdir().ok_or(GitError::NoWorkingTree)?;
        Ok(canonicalize_lenient(workdir))
    }
}

/// Rapidly removes and prunes one or more linked Git worktrees without blocking on slow
/// recursive file deletion.
///
/// Each target directory is atomically moved into `.git/kova-trash/` (O(1) on same-volume
/// filesystems like APFS, invisible to both the Project Tree and FS watchers), followed by a
/// single `git worktree prune` so Git immediately drops all removed worktree metadata. The
/// moved trash directories are then deleted asynchronously across background worker threads.
///
/// The primary `main BASE` repository checkout is strictly protected and never removed.
///
/// # Errors
/// Returns [`GitError`] if `project_root` is not a valid Git repository or `git worktree prune`
/// fails when no worktrees could be removed.
pub fn fast_remove_worktree_dirs(
    project_root: &Path,
    worktree_roots: &[PathBuf],
) -> GitResult<usize> {
    let repo = GitRepository::discover(project_root)?;
    let main_root = repo.main_workdir()?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let trash_base = main_root
        .join(".git")
        .join("kova-trash")
        .join(format!("{}-{stamp}", std::process::id()));

    let mut moved_to_trash: Vec<PathBuf> = Vec::new();
    let mut removed_count = 0usize;

    for (idx, raw_wt) in worktree_roots.iter().enumerate() {
        let canonical = canonicalize_lenient(raw_wt);
        if canonical == main_root {
            continue;
        }
        if !canonical.exists() {
            removed_count += 1;
            continue;
        }

        // Best-effort unlock in case a linked worktree was locked.
        if let Some(wt_str) = canonical.to_str() {
            drop(run_worktree_git(
                &main_root,
                "worktree unlock",
                &["worktree", "unlock", "--", wt_str],
            ));
        }

        // Fast path: O(1) atomic rename into `.git/kova-trash/<run>/<idx>`.
        let dest = trash_base.join(idx.to_string());
        let renamed =
            fs::create_dir_all(&trash_base).is_ok() && fs::rename(&canonical, &dest).is_ok();
        if renamed {
            moved_to_trash.push(dest);
            removed_count += 1;
            continue;
        }

        // Fallback (e.g. cross-device worktree): forced `git worktree remove`.
        if let Some(wt_str) = canonical.to_str()
            && run_worktree_git(
                &main_root,
                "worktree remove",
                &["worktree", "remove", "--force", "--", wt_str],
            )
            .is_ok()
        {
            removed_count += 1;
        }
    }

    // Single fast prune drops `.git/worktrees/*` admin entries for every moved directory.
    drop(run_worktree_git(
        &main_root,
        "worktree prune",
        &["worktree", "prune"],
    ));

    if !moved_to_trash.is_empty() {
        let trash_parent = trash_base;
        drop(
            std::thread::Builder::new()
                .name("kova-wt-trash-rm".to_owned())
                .spawn(move || {
                    let workers = moved_to_trash.len().clamp(1, 4);
                    let chunk_size = moved_to_trash.len().div_ceil(workers);
                    std::thread::scope(|scope| {
                        for chunk in moved_to_trash.chunks(chunk_size) {
                            scope.spawn(move || {
                                for dir in chunk {
                                    drop(fs::remove_dir_all(dir));
                                }
                            });
                        }
                    });
                    drop(fs::remove_dir_all(&trash_parent));
                }),
        );
    }

    Ok(removed_count)
}

fn run_worktree_git(working_dir: &Path, op: &'static str, args: &[&str]) -> GitResult<String> {
    let boundary = WorktreePathBoundary::new(working_dir, &[]).map_err(|error| {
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
    let output = Command::new("git")
        .args(args)
        .env_clear()
        .envs(child_env.variables())
        .current_dir(boundary.root())
        .stdin(Stdio::null())
        .output()
        .map_err(|error| GitError::RemoteCommandFailed {
            op,
            message: redact_sensitive_text(&error.to_string()),
        })?;
    let stdout = redact_sensitive_text(&String::from_utf8_lossy(&output.stdout));
    let stderr = redact_sensitive_text(String::from_utf8_lossy(&output.stderr).trim());
    if !output.status.success() {
        let trimmed_stdout = stdout.trim();
        let message = if !stderr.is_empty() {
            stderr
        } else if !trimmed_stdout.is_empty() {
            trimmed_stdout.to_owned()
        } else {
            format!("exited with status {}", output.status)
        };
        return Err(GitError::RemoteCommandFailed { op, message });
    }
    Ok(stdout)
}

fn parse_porcelain_worktrees(output: &str) -> Vec<RawPorcelainWorktree> {
    let mut entries = Vec::new();
    let mut current = RawPorcelainWorktree::default();
    let mut has_data = false;

    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if has_data {
                entries.push(std::mem::take(&mut current));
                has_data = false;
            }
            continue;
        }
        has_data = true;
        if let Some(path) = line.strip_prefix("worktree ") {
            current.path = Some(PathBuf::from(path));
        } else if let Some(oid) = line.strip_prefix("HEAD ") {
            current.head_oid = Some(oid.to_owned());
        } else if let Some(branch) = line.strip_prefix("branch ") {
            current.branch_ref = Some(branch.to_owned());
        } else if line == "detached" {
            current.detached = true;
        } else if line == "bare" {
            current.bare = true;
        } else if line == "locked" {
            current.lock = PorcelainLock::Locked(None);
        } else if let Some(reason) = line.strip_prefix("locked ") {
            current.lock = PorcelainLock::Locked((!reason.is_empty()).then(|| reason.to_owned()));
        } else if line == "prunable" || line.starts_with("prunable ") {
            current.prunable = true;
        }
    }

    if has_data {
        entries.push(current);
    }

    entries
}

fn is_null_oid(oid: &str) -> bool {
    !oid.is_empty() && oid.bytes().all(|b| b == b'0')
}

fn head_from_porcelain(
    branch_ref: Option<&str>,
    detached: bool,
    head_oid: Option<&str>,
) -> Option<HeadState> {
    if let Some(reference) = branch_ref {
        let short = reference.strip_prefix("refs/heads/").unwrap_or(reference);
        return Some(if head_oid.is_none() {
            HeadState::Unborn(short.to_owned())
        } else {
            HeadState::Branch(short.to_owned())
        });
    }
    if detached {
        let short = head_oid
            .map(|oid| oid.chars().take(7).collect::<String>())
            .unwrap_or_default();
        return Some(HeadState::Detached(short));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_stanzas_including_locked_detached_and_prunable() {
        let sample = "\
worktree /repo/main
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /repo/wt-a
HEAD 2222222222222222222222222222222222222222
branch refs/heads/feat/task-1
locked active build

worktree /repo/wt-b
HEAD 3333333333333333333333333333333333333333
detached
prunable gitdir file points to non-existent location
";
        let parsed = parse_porcelain_worktrees(sample);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].path, Some(PathBuf::from("/repo/main")));
        assert_eq!(parsed[0].branch_ref.as_deref(), Some("refs/heads/main"));
        assert_eq!(parsed[0].lock, PorcelainLock::Unlocked);
        assert!(!parsed[0].prunable);

        assert_eq!(parsed[1].path, Some(PathBuf::from("/repo/wt-a")));
        assert_eq!(
            parsed[1].lock,
            PorcelainLock::Locked(Some("active build".to_owned()))
        );

        assert_eq!(parsed[2].path, Some(PathBuf::from("/repo/wt-b")));
        assert!(parsed[2].detached);
        assert!(parsed[2].prunable);
    }

    #[test]
    fn status_summary_counts_staged_unstaged_untracked_and_conflicted() {
        let clean = WorktreeStatus::from_file_statuses(&[]);
        assert!(clean.is_clean);
        assert_eq!(clean.dirty_paths, Vec::<String>::new());

        let dirty = WorktreeStatus::from_file_statuses(&[
            FileStatus {
                path: "a.rs".to_owned(),
                staged: Some(ChangeKind::Added),
                unstaged: None,
            },
            FileStatus {
                path: "b.rs".to_owned(),
                staged: None,
                unstaged: Some(ChangeKind::Modified),
            },
            FileStatus {
                path: "c.rs".to_owned(),
                staged: None,
                unstaged: Some(ChangeKind::Untracked),
            },
            FileStatus {
                path: "d.rs".to_owned(),
                staged: None,
                unstaged: Some(ChangeKind::Conflicted),
            },
        ]);
        assert!(!dirty.is_clean);
        assert_eq!(dirty.staged_count, 1);
        assert_eq!(dirty.unstaged_count, 1);
        assert_eq!(dirty.untracked_count, 1);
        assert_eq!(dirty.conflicted_count, 1);
        assert_eq!(dirty.dirty_paths, vec!["a.rs", "b.rs", "c.rs", "d.rs"]);
    }
}
