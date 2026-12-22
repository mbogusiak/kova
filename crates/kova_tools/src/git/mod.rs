//! Git integration built on [`gix`] (gitoxide), with `fetch`/`pull` delegated to `git`
//! in background tasks so system credential helpers and SSH agents work seamlessly.
//!
//! - [`repo`]: repository discovery, current branch ([`HeadState`]) and working-tree status.
//! - [`branches`]: branch listing, checkout, creation, deletion, and remote `fetch`/`pull`.
//! - [`diff`]: line diff and gutter hunks of a live buffer against `HEAD`.
//! - [`blame`]: last commit (author, date, short SHA, summary) per line of a file.
//! - [`commit`]: `stage`, `unstage` and `commit`.
//! - [`worktree`]: headless `main BASE` and linked worktree lifecycle (`list`, `add`, `remove`, `prune`).
//!
//! Every operation is synchronous and thread-safe ([`GitRepository`] is `Send + Sync`), so
//! the UI can run it on a background pool and never block the render thread.

pub mod blame;
pub mod branches;
pub mod checkpoints;
pub mod commit;
pub mod conflict;
pub mod context_ops;
pub mod diff;
mod error;
pub mod log;
pub mod repo;
pub mod worktree;

pub use blame::{BlameInfo, FileBlame};
pub use branches::{BranchInfo, BranchKind, BranchList, CheckoutResult, FetchSummary, PullSummary};
pub use checkpoints::{
    CheckpointFileEntry, ShadowCheckpoint, create_shadow_checkpoint, create_shadow_checkpoint_in,
    default_checkpoints_base_dir, list_shadow_checkpoints, list_shadow_checkpoints_in,
    restore_latest_shadow_checkpoint, restore_latest_shadow_checkpoint_in,
    restore_shadow_checkpoint, restore_shadow_checkpoint_in,
};
pub use commit::{CommitAndPushOutcome, CommitSignature, CommitSummary};
pub use conflict::{
    ConflictBlock, ConflictChoice, ConflictStages, MergeHunk, MergeModel, MergeResultLine,
    parse_conflicts,
};
pub use context_ops::{GitContextOperation, GitResetMode};
pub use diff::{
    DiffHunk, DiffLine, DiffLineKind, DiffTarget, FileDiff, GutterHunk, IntralineSpan,
    LineChangeKind, SideBySideCell, SideBySideRow, UnifiedDiffRow, apply_hunk, base_line_for,
    build_file_diff, gutter_hunks, intraline_diff, unified_lines,
};
pub use error::GitError;
pub use log::{CommitFileChange, CommitLogEntry};
pub use repo::{ChangeKind, FileStatus, GitRepository, HeadState};
pub use worktree::{
    WorktreeAddRequest, WorktreeBranchSpec, WorktreeEntry, WorktreeRemoveOptions,
    WorktreeRemoveOutcome, WorktreeRole, WorktreeStatus, fast_remove_worktree_dirs,
};

/// Result alias for Git operations.
pub type GitResult<T> = Result<T, GitError>;
