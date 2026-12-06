//! Worktree-scoped Batch Review model (`KOVA-100`): diff file stepper, inline comment basket
//! anchored to `(WorktreeContextKey, path, side, range)`, diff-aware range remapping, and
//! secret-safe agent handoff payload formatting.
//!
//! This module is strictly headless (no GPUI dependency) so every invariant can be verified
//! deterministically in unit and integration tests.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::sync::Arc;

use kova_config::redact_sensitive_text;
use kova_core::{ProjectId, WorktreeContextKey, WorktreeId};
use kova_tools::git::{ChangeKind, DiffLineKind, FileDiff};
use kova_tools::herdr::SessionId;

use super::diff_viewer::{DiffSource, DiffViewMode};

/// Default number of surrounding unified diff lines included in a comment's excerpt.
pub const DEFAULT_EXCERPT_CONTEXT_LINES: usize = 2;

/// Maximum number of unified diff lines captured for a single comment excerpt.
const MAX_EXCERPT_LINES: usize = 24;

/// Stable identifier of a single inline review comment inside [`BatchReviewStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReviewCommentId(pub u64);

impl fmt::Display for ReviewCommentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Which side of a diff a [`ReviewComment`] is anchored to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DiffSide {
    /// Left / old revision (typically removed lines).
    Old,
    /// Right / new revision (added or context lines).
    #[default]
    New,
}

impl DiffSide {
    /// Short display label used in badges and handoff payloads.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Old => "old",
            Self::New => "new",
        }
    }
}

/// Inclusive 1-based line range anchoring a review comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReviewLineRange {
    /// 1-based start line (always `>= 1` and `<= end_line`).
    pub start_line: usize,
    /// 1-based inclusive end line (always `>= start_line`).
    pub end_line: usize,
}

impl ReviewLineRange {
    /// Creates a normalized 1-based inclusive range (`min..=max`, clamped to `>= 1`).
    #[must_use]
    pub const fn new(a: usize, b: usize) -> Self {
        let start = if a == 0 { 1 } else { a };
        let end = if b == 0 { 1 } else { b };
        if start <= end {
            Self {
                start_line: start,
                end_line: end,
            }
        } else {
            Self {
                start_line: end,
                end_line: start,
            }
        }
    }

    /// Creates a single-line range for 1-based `line` (clamped to `>= 1`).
    #[must_use]
    pub const fn single(line: usize) -> Self {
        Self::new(line, line)
    }

    /// Returns `true` when 1-based `line` falls inside this inclusive range.
    #[must_use]
    pub const fn contains(self, line: usize) -> bool {
        line >= self.start_line && line <= self.end_line
    }

    /// Compact human-readable range label (`L12` or `L12-L18`).
    #[must_use]
    pub fn format_label(self) -> String {
        if self.start_line == self.end_line {
            format!("L{}", self.start_line)
        } else {
            format!("L{}-L{}", self.start_line, self.end_line)
        }
    }
}

/// Result of remapping a 1-based [`ReviewLineRange`] across a [`FileDiff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemappedRange {
    /// At least part of the anchored range survived in the new text.
    Mapped(ReviewLineRange),
    /// Every line in the anchored range was deleted in the new text; anchored to the nearest
    /// surviving 1-based line and marked stale.
    Deleted {
        /// Nearest surviving 1-based line number in the new text (`>= 1`).
        nearest_new_line: usize,
    },
}

/// Remaps a 1-based inclusive `range` from `old` coordinates to `new` coordinates using `diff`.
///
/// Pure and deterministic:
/// - Hunks strictly before a line shift it by `new_len - old_len`.
/// - If the entire `old` range falls inside a deleted hunk (`new_range` empty), returns
///   [`RemappedRange::Deleted`] with the nearest 1-based line in `new`.
/// - If a range overlaps a modified hunk, the start/end endpoints map cleanly onto the
///   replacement range without inverting `start_line <= end_line`.
#[must_use]
pub fn remap_range_after_diff(range: ReviewLineRange, diff: &FileDiff) -> RemappedRange {
    if diff.hunks.is_empty() {
        return RemappedRange::Mapped(range);
    }

    let old_start = range.start_line.saturating_sub(1);
    let old_end_excl = range.end_line; // 1-based inclusive == 0-based exclusive

    // Check if the entire anchored range is strictly covered by a pure deletion hunk.
    for hunk in &diff.hunks {
        if hunk.new_range.is_empty()
            && old_start >= hunk.old_range.start
            && old_end_excl <= hunk.old_range.end
        {
            let nearest = hunk.new_range.start.saturating_add(1).max(1);
            return RemappedRange::Deleted {
                nearest_new_line: nearest,
            };
        }
    }

    let mapped_start = map_old_boundary_start(old_start, diff);
    let mapped_end_excl = map_old_boundary_end(old_end_excl, diff);

    if mapped_end_excl <= mapped_start {
        // Every line in the range was consumed by one or more deletions.
        let nearest = mapped_start.saturating_add(1).max(1);
        return RemappedRange::Deleted {
            nearest_new_line: nearest,
        };
    }

    let new_start_1 = mapped_start + 1;
    let new_end_1 = mapped_end_excl; // 0-based exclusive == 1-based inclusive
    RemappedRange::Mapped(ReviewLineRange::new(new_start_1, new_end_1))
}

/// Maps a 0-based inclusive start line from `old` to `new` coordinates.
fn map_old_boundary_start(old_line: usize, diff: &FileDiff) -> usize {
    let mut delta: isize = 0;
    for hunk in &diff.hunks {
        if hunk.old_range.end <= old_line {
            let new_len = isize::try_from(hunk.new_range.len()).unwrap_or(isize::MAX);
            let old_len = isize::try_from(hunk.old_range.len()).unwrap_or(isize::MAX);
            delta = delta.saturating_add(new_len.saturating_sub(old_len));
        } else if hunk.old_range.start <= old_line && old_line < hunk.old_range.end {
            // Line falls inside this hunk: anchor to the start of the hunk's new range
            // (preserving relative offset when the new range is long enough).
            if hunk.new_range.is_empty() {
                return hunk.new_range.start;
            }
            let offset = old_line - hunk.old_range.start;
            let clamped = offset.min(hunk.new_range.len().saturating_sub(1));
            return hunk.new_range.start + clamped;
        } else {
            break;
        }
    }
    apply_delta(old_line, delta)
}

/// Maps a 0-based exclusive end line from `old` to `new` coordinates.
fn map_old_boundary_end(old_end_excl: usize, diff: &FileDiff) -> usize {
    let mut delta: isize = 0;
    for hunk in &diff.hunks {
        if hunk.old_range.end <= old_end_excl {
            let new_len = isize::try_from(hunk.new_range.len()).unwrap_or(isize::MAX);
            let old_len = isize::try_from(hunk.old_range.len()).unwrap_or(isize::MAX);
            delta = delta.saturating_add(new_len.saturating_sub(old_len));
        } else if hunk.old_range.start < old_end_excl && old_end_excl < hunk.old_range.end {
            if hunk.new_range.is_empty() {
                return hunk.new_range.start;
            }
            let offset = old_end_excl - hunk.old_range.start;
            let clamped = offset.min(hunk.new_range.len());
            return hunk.new_range.start + clamped;
        } else {
            break;
        }
    }
    apply_delta(old_end_excl, delta)
}

fn apply_delta(line: usize, delta: isize) -> usize {
    if delta >= 0 {
        line.saturating_add(delta.unsigned_abs())
    } else {
        line.saturating_sub(delta.unsigned_abs())
    }
}

/// Anchor extracted from a clicked diff row in either Side-by-Side or Unified layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffRowAnchor {
    /// Diff side of the anchored line (`New` preferred when present, else `Old`).
    pub side: DiffSide,
    /// 1-based inclusive line range for the row.
    pub range: ReviewLineRange,
    /// Optional hunk index owning the row.
    pub hunk_index: Option<usize>,
}

/// Maps a clicked row index in `diff` (under `mode`) to its [`DiffRowAnchor`].
#[must_use]
pub fn row_to_review_anchor(
    diff: &FileDiff,
    mode: DiffViewMode,
    row: usize,
) -> Option<DiffRowAnchor> {
    match mode {
        DiffViewMode::SideBySide => {
            let sbs = diff.side_by_side_rows.get(row)?;
            if let Some(right) = &sbs.right {
                Some(DiffRowAnchor {
                    side: DiffSide::New,
                    range: ReviewLineRange::single(right.line_number + 1),
                    hunk_index: sbs.hunk_idx,
                })
            } else {
                sbs.left.as_ref().map(|left| DiffRowAnchor {
                    side: DiffSide::Old,
                    range: ReviewLineRange::single(left.line_number + 1),
                    hunk_index: sbs.hunk_idx,
                })
            }
        }
        DiffViewMode::Unified => {
            let uni = diff.unified_rows.get(row)?;
            if let Some(new_line) = uni.new_line {
                Some(DiffRowAnchor {
                    side: DiffSide::New,
                    range: ReviewLineRange::single(new_line + 1),
                    hunk_index: uni.hunk_idx,
                })
            } else {
                uni.old_line.map(|old_line| DiffRowAnchor {
                    side: DiffSide::Old,
                    range: ReviewLineRange::single(old_line + 1),
                    hunk_index: uni.hunk_idx,
                })
            }
        }
    }
}

/// Extracts a concise, secret-redacted unified diff excerpt covering `(side, range)` with
/// `context_lines` surrounding rows.
#[must_use]
pub fn extract_diff_excerpt(
    diff: &FileDiff,
    side: DiffSide,
    range: ReviewLineRange,
    context_lines: usize,
) -> String {
    if diff.unified_rows.is_empty() {
        return String::new();
    }
    let matching_indices: Vec<usize> = diff
        .unified_rows
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| {
            let line_0 = match side {
                DiffSide::New => row.new_line,
                DiffSide::Old => row.old_line,
            }?;
            let line_1 = line_0 + 1;
            range.contains(line_1).then_some(idx)
        })
        .collect();

    let Some(&first_match) = matching_indices.first() else {
        return String::new();
    };
    let last_match = matching_indices.last().copied().unwrap_or(first_match);
    let start = first_match.saturating_sub(context_lines);
    let end = (last_match + context_lines + 1)
        .min(diff.unified_rows.len())
        .min(start + MAX_EXCERPT_LINES);

    let mut out = String::new();
    for row in &diff.unified_rows[start..end] {
        let sign = match row.kind {
            DiffLineKind::Context => ' ',
            DiffLineKind::Added => '+',
            DiffLineKind::Removed => '-',
        };
        let line_no = match side {
            DiffSide::New => row.new_line.or(row.old_line),
            DiffSide::Old => row.old_line.or(row.new_line),
        }
        .map_or_else(|| "?".to_owned(), |n| (n + 1).to_string());
        let _ = writeln!(out, "{sign}{line_no}: {}", row.text);
    }
    sanitize_handoff_text(out.trim_end())
}

/// One inline review comment pinned to a `(WorktreeContextKey, path, side, range)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewComment {
    /// Stable comment identifier.
    pub id: ReviewCommentId,
    /// Owning `(ProjectId, WorktreeId)` context — strictly isolates comments per worktree.
    pub worktree_key: WorktreeContextKey,
    /// Repository-relative normalized path (`/` separators).
    pub path: String,
    /// Diff side (`Old` or `New`).
    pub side: DiffSide,
    /// 1-based inclusive line range.
    pub range: ReviewLineRange,
    /// User's review comment text.
    pub body: String,
    /// Secret-redacted diff excerpt around `range`.
    pub diff_excerpt: String,
    /// Optional hunk index at creation time.
    pub hunk_index: Option<usize>,
    /// `true` when a subsequent diff deleted the anchored lines (range points to nearest line).
    pub stale: bool,
}

impl ReviewComment {
    /// Convenience accessor returning the owning [`WorktreeId`].
    #[must_use]
    pub const fn worktree_id(&self) -> &WorktreeId {
        &self.worktree_key.worktree_id
    }

    /// Compact location label, e.g. `src/main.rs:L12-L15`.
    #[must_use]
    pub fn location_label(&self) -> String {
        format!("{}:{}", self.path, self.range.format_label())
    }
}

/// One changed file entry in the active worktree's Batch Review stepper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchReviewFile {
    /// Repository-relative path.
    pub path: String,
    /// Diff source used when stepping to this file.
    pub source: DiffSource,
    /// Working-tree change kind (`Modified`, `Added`, `Deleted`, etc.).
    pub change_kind: ChangeKind,
}

/// Active inline comment composer state (either creating a new comment or editing an existing one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchReviewDraft {
    /// Repository-relative path of the file being commented on.
    pub path: String,
    /// Diff side of the anchor.
    pub side: DiffSide,
    /// 1-based inclusive line range.
    pub range: ReviewLineRange,
    /// When `Some`, submitting updates that existing comment instead of creating a new one.
    pub editing_id: Option<ReviewCommentId>,
    /// Current draft text.
    pub text: String,
    /// Captured redacted diff excerpt around `range`.
    pub diff_excerpt: String,
    /// Optional hunk index.
    pub hunk_index: Option<usize>,
}

/// Typed boundary errors returned by [`BatchReviewStore`] and handoff formatting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchReviewError {
    /// No active worktree context is selected.
    NoActiveWorktree,
    /// Comment body was empty or whitespace-only.
    EmptyComment,
    /// Requested comment ID was not found in the active worktree.
    CommentNotFound(ReviewCommentId),
    /// Comment belonged to a different `(ProjectId, WorktreeId)` than requested.
    WorktreeMismatch {
        /// Expected owning worktree context.
        expected: WorktreeContextKey,
        /// Actual comment worktree context.
        actual: WorktreeContextKey,
    },
    /// Attempted to send an empty review basket.
    EmptyBasket,
}

impl fmt::Display for BatchReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoActiveWorktree => write!(f, "no active worktree selected for batch review"),
            Self::EmptyComment => write!(f, "review comment cannot be empty"),
            Self::CommentNotFound(id) => write!(f, "review comment {id} not found in worktree"),
            Self::WorktreeMismatch { expected, actual } => write!(
                f,
                "review comment worktree mismatch: expected `{}`, got `{}`",
                expected.worktree_id, actual.worktree_id
            ),
            Self::EmptyBasket => write!(f, "review comment basket is empty"),
        }
    }
}

impl std::error::Error for BatchReviewError {}

/// Complete Batch Review state scoped to a single `(ProjectId, WorktreeId)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchReviewWorktreeState {
    /// Owning `(ProjectId, WorktreeId)`.
    pub worktree_key: WorktreeContextKey,
    /// Changed files in this worktree for stepper navigation.
    pub files: Vec<BatchReviewFile>,
    /// Index of the active file in [`Self::files`].
    pub active_file_index: Option<usize>,
    /// Comment basket strictly scoped to [`Self::worktree_key`].
    pub comments: Vec<ReviewComment>,
    /// Currently open inline comment composer, if any.
    pub draft: Option<BatchReviewDraft>,
    /// Whether the comment basket drawer is expanded.
    pub basket_open: bool,
    /// Most recent handoff error (preserved alongside [`Self::comments`]).
    pub last_handoff_error: Option<String>,
    /// Most recent successful handoff confirmation message.
    pub last_handoff_notice: Option<String>,
}

impl BatchReviewWorktreeState {
    /// Creates an empty Batch Review state for `worktree_key`.
    #[must_use]
    pub const fn new(worktree_key: WorktreeContextKey) -> Self {
        Self {
            worktree_key,
            files: Vec::new(),
            active_file_index: None,
            comments: Vec::new(),
            draft: None,
            basket_open: false,
            last_handoff_error: None,
            last_handoff_notice: None,
        }
    }

    /// Replaces the stepper's changed-file list, preserving the currently selected path when still present.
    pub fn sync_files(&mut self, files: Vec<BatchReviewFile>) {
        let current_path = self.current_file().map(|f| f.path.clone());
        self.files = files;
        if self.files.is_empty() {
            self.active_file_index = None;
            return;
        }
        if let Some(path) = current_path
            && let Some(idx) = self.files.iter().position(|f| f.path == path)
        {
            self.active_file_index = Some(idx);
            return;
        }
        self.active_file_index = self
            .active_file_index
            .map_or(Some(0), |idx| Some(idx.min(self.files.len() - 1)));
    }

    /// Currently active file in the stepper, if any.
    #[must_use]
    pub fn current_file(&self) -> Option<&BatchReviewFile> {
        self.active_file_index.and_then(|idx| self.files.get(idx))
    }

    /// Selects the stepper entry matching `path` (normalized with `/`).
    pub fn select_file_by_path(&mut self, path: &str) -> Option<&BatchReviewFile> {
        let norm = normalize_rel_path(path);
        let idx = self.files.iter().position(|f| f.path == norm)?;
        self.active_file_index = Some(idx);
        self.files.get(idx)
    }

    /// Advances the stepper to the next changed file; returns `None` at the end.
    pub fn next_file(&mut self) -> Option<&BatchReviewFile> {
        let len = self.files.len();
        if len == 0 {
            return None;
        }
        let next = match self.active_file_index {
            None => 0,
            Some(idx) if idx + 1 < len => idx + 1,
            Some(_) => return None,
        };
        self.active_file_index = Some(next);
        self.files.get(next)
    }

    /// Moves the stepper to the previous changed file; returns `None` at the beginning.
    pub fn prev_file(&mut self) -> Option<&BatchReviewFile> {
        let len = self.files.len();
        if len == 0 {
            return None;
        }
        let prev = match self.active_file_index {
            None => len - 1,
            Some(idx) if idx > 0 => idx - 1,
            Some(_) => return None,
        };
        self.active_file_index = Some(prev);
        self.files.get(prev)
    }

    /// Stepper position label, e.g. `2 / 5` or `0 / 0`.
    #[must_use]
    pub fn file_position_label(&self) -> String {
        let total = self.files.len();
        let pos = self.active_file_index.map_or(0, |idx| idx + 1);
        format!("{pos} / {total}")
    }

    /// Whether there is a previous file in the stepper.
    #[must_use]
    pub fn can_prev_file(&self) -> bool {
        self.active_file_index.is_some_and(|idx| idx > 0)
    }

    /// Whether there is a next file in the stepper.
    #[must_use]
    pub fn can_next_file(&self) -> bool {
        self.active_file_index
            .is_some_and(|idx| idx + 1 < self.files.len())
    }

    /// Total number of comments `N` currently in this worktree's basket.
    #[must_use]
    pub fn comment_count(&self) -> usize {
        self.comments.len()
    }

    /// Comments anchored to `path` in this worktree.
    #[must_use]
    pub fn comments_for_path(&self, path: &str) -> Vec<&ReviewComment> {
        let norm = normalize_rel_path(path);
        self.comments
            .iter()
            .filter(|comment| comment.path == norm)
            .collect()
    }

    /// Edits the body of an existing comment in this worktree.
    ///
    /// # Errors
    /// Returns [`BatchReviewError::EmptyComment`] if `new_body` is blank, or
    /// [`BatchReviewError::CommentNotFound`] if `id` is not in this worktree.
    pub fn edit_comment(
        &mut self,
        id: ReviewCommentId,
        new_body: impl Into<String>,
    ) -> Result<(), BatchReviewError> {
        let trimmed = new_body.into().trim().to_owned();
        if trimmed.is_empty() {
            return Err(BatchReviewError::EmptyComment);
        }
        let comment = self
            .comments
            .iter_mut()
            .find(|c| c.id == id)
            .ok_or(BatchReviewError::CommentNotFound(id))?;
        comment.body = trimmed;
        self.last_handoff_error = None;
        Ok(())
    }

    /// Removes comment `id` from this worktree's basket.
    pub fn remove_comment(&mut self, id: ReviewCommentId) -> Option<ReviewComment> {
        let pos = self.comments.iter().position(|c| c.id == id)?;
        if self
            .draft
            .as_ref()
            .is_some_and(|d| d.editing_id == Some(id))
        {
            self.draft = None;
        }
        Some(self.comments.remove(pos))
    }

    /// Remaps all `New`-side comments on `path` after a diff update (`old -> new`) and refreshes
    /// their redacted diff excerpts.
    pub fn remap_path_comments(&mut self, path: &str, diff: &FileDiff) {
        let norm = normalize_rel_path(path);
        for comment in &mut self.comments {
            if comment.path != norm || comment.side != DiffSide::New {
                continue;
            }
            match remap_range_after_diff(comment.range, diff) {
                RemappedRange::Mapped(mapped) => {
                    comment.range = mapped;
                    comment.stale = false;
                }
                RemappedRange::Deleted { nearest_new_line } => {
                    comment.range = ReviewLineRange::single(nearest_new_line);
                    comment.stale = true;
                }
            }
            let refreshed = extract_diff_excerpt(
                diff,
                comment.side,
                comment.range,
                DEFAULT_EXCERPT_CONTEXT_LINES,
            );
            if !refreshed.is_empty() {
                comment.diff_excerpt = refreshed;
            }
        }
    }

    /// Clears the basket after a confirmed successful agent handoff.
    pub fn clear_comments(&mut self) {
        self.comments.clear();
        self.draft = None;
        self.last_handoff_error = None;
    }
}

/// Multi-worktree store keeping Batch Review steppers and comment baskets strictly isolated per
/// [`WorktreeContextKey`].
#[derive(Debug, Clone, Default)]
pub struct BatchReviewStore {
    worktrees: BTreeMap<WorktreeContextKey, BatchReviewWorktreeState>,
    active_worktree: Option<WorktreeContextKey>,
    next_comment_id: u64,
}

impl BatchReviewStore {
    /// Creates an empty store.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            worktrees: BTreeMap::new(),
            active_worktree: None,
            next_comment_id: 1,
        }
    }

    /// Returns the currently active [`WorktreeContextKey`], if any.
    #[must_use]
    pub const fn active_worktree(&self) -> Option<&WorktreeContextKey> {
        self.active_worktree.as_ref()
    }

    /// Switches the active worktree without losing or leaking comments from any other worktree.
    pub fn set_active_worktree(&mut self, key: WorktreeContextKey) {
        self.worktrees
            .entry(key.clone())
            .or_insert_with(|| BatchReviewWorktreeState::new(key.clone()));
        self.active_worktree = Some(key);
    }

    /// Read-only state for the active worktree.
    #[must_use]
    pub fn active_state(&self) -> Option<&BatchReviewWorktreeState> {
        self.active_worktree
            .as_ref()
            .and_then(|key| self.worktrees.get(key))
    }

    /// Mutable state for the active worktree.
    #[must_use]
    pub fn active_state_mut(&mut self) -> Option<&mut BatchReviewWorktreeState> {
        let key = self.active_worktree.as_ref()?;
        self.worktrees.get_mut(key)
    }

    /// Read-only state for an arbitrary worktree.
    #[must_use]
    pub fn state_for(&self, key: &WorktreeContextKey) -> Option<&BatchReviewWorktreeState> {
        self.worktrees.get(key)
    }

    /// Mutable state for an arbitrary worktree, creating it lazily when missing.
    pub fn state_for_mut(&mut self, key: &WorktreeContextKey) -> &mut BatchReviewWorktreeState {
        self.worktrees
            .entry(key.clone())
            .or_insert_with(|| BatchReviewWorktreeState::new(key.clone()))
    }

    /// Adds a new comment pinned to `(worktree_key, input.path, input.side, input.range)`.
    ///
    /// # Errors
    /// Returns [`BatchReviewError::EmptyComment`] if `input.body` is blank.
    pub fn add_comment(
        &mut self,
        worktree_key: &WorktreeContextKey,
        input: &NewReviewComment,
    ) -> Result<ReviewCommentId, BatchReviewError> {
        let trimmed = input.body.trim().to_owned();
        if trimmed.is_empty() {
            return Err(BatchReviewError::EmptyComment);
        }
        let id = ReviewCommentId(self.next_comment_id);
        self.next_comment_id = self.next_comment_id.saturating_add(1);
        let comment = ReviewComment {
            id,
            worktree_key: worktree_key.clone(),
            path: normalize_rel_path(&input.path),
            side: input.side,
            range: input.range,
            body: trimmed,
            diff_excerpt: sanitize_handoff_text(&input.diff_excerpt),
            hunk_index: input.hunk_index,
            stale: false,
        };
        let state = self.state_for_mut(worktree_key);
        state.comments.push(comment);
        state.last_handoff_error = None;
        Ok(id)
    }

    /// Opens an inline draft in the active worktree for a new comment.
    ///
    /// # Errors
    /// Returns [`BatchReviewError::NoActiveWorktree`] when no worktree is active.
    pub fn open_draft(
        &mut self,
        path: impl Into<String>,
        side: DiffSide,
        range: ReviewLineRange,
        diff_excerpt: impl Into<String>,
        hunk_index: Option<usize>,
    ) -> Result<(), BatchReviewError> {
        let state = self
            .active_state_mut()
            .ok_or(BatchReviewError::NoActiveWorktree)?;
        state.draft = Some(BatchReviewDraft {
            path: normalize_rel_path(&path.into()),
            side,
            range,
            editing_id: None,
            text: String::new(),
            diff_excerpt: sanitize_handoff_text(&diff_excerpt.into()),
            hunk_index,
        });
        state.last_handoff_error = None;
        Ok(())
    }

    /// Opens the inline draft pre-populated for editing an existing comment in the active worktree.
    ///
    /// # Errors
    /// Returns [`BatchReviewError::NoActiveWorktree`] or [`BatchReviewError::CommentNotFound`].
    pub fn start_edit_comment(&mut self, id: ReviewCommentId) -> Result<(), BatchReviewError> {
        let state = self
            .active_state_mut()
            .ok_or(BatchReviewError::NoActiveWorktree)?;
        let existing = state
            .comments
            .iter()
            .find(|c| c.id == id)
            .cloned()
            .ok_or(BatchReviewError::CommentNotFound(id))?;
        state.draft = Some(BatchReviewDraft {
            path: existing.path,
            side: existing.side,
            range: existing.range,
            editing_id: Some(existing.id),
            text: existing.body,
            diff_excerpt: existing.diff_excerpt,
            hunk_index: existing.hunk_index,
        });
        state.last_handoff_error = None;
        Ok(())
    }

    /// Submits the active worktree's inline draft (adding a new comment or updating an edited one).
    ///
    /// # Errors
    /// Returns [`BatchReviewError::NoActiveWorktree`], [`BatchReviewError::EmptyComment`], or
    /// [`BatchReviewError::CommentNotFound`].
    pub fn submit_active_draft(&mut self) -> Result<ReviewCommentId, BatchReviewError> {
        let key = self
            .active_worktree
            .clone()
            .ok_or(BatchReviewError::NoActiveWorktree)?;
        let draft = self
            .worktrees
            .get(&key)
            .and_then(|s| s.draft.clone())
            .ok_or(BatchReviewError::EmptyComment)?;
        let result = if let Some(editing_id) = draft.editing_id {
            self.state_for_mut(&key)
                .edit_comment(editing_id, draft.text)?;
            editing_id
        } else {
            self.add_comment(
                &key,
                &NewReviewComment {
                    path: draft.path,
                    side: draft.side,
                    range: draft.range,
                    body: draft.text,
                    diff_excerpt: draft.diff_excerpt,
                    hunk_index: draft.hunk_index,
                },
            )?
        };
        if let Some(state) = self.worktrees.get_mut(&key) {
            state.draft = None;
        }
        Ok(result)
    }

    /// Cancels the active worktree's inline draft without mutating the basket.
    pub fn cancel_active_draft(&mut self) {
        if let Some(state) = self.active_state_mut() {
            state.draft = None;
        }
    }

    /// Applies a [`BatchReviewHandoffOutcome`] from `kova_app`:
    /// - On [`BatchReviewHandoffOutcome::Delivered`]: clears ONLY the target worktree's basket and
    ///   records a confirmation notice.
    /// - On [`BatchReviewHandoffOutcome::Failed`]: **preserves all comments in the basket** and
    ///   records the redacted error message.
    pub fn apply_handoff_outcome(&mut self, outcome: &BatchReviewHandoffOutcome) {
        match outcome {
            BatchReviewHandoffOutcome::Delivered {
                project_id,
                worktree_id,
                session_id,
                comment_count,
            } => {
                let key = WorktreeContextKey::new(project_id.clone(), worktree_id.clone());
                let state = self.state_for_mut(&key);
                state.clear_comments();
                state.basket_open = false;
                let plural = if *comment_count == 1 { "" } else { "s" };
                state.last_handoff_notice = Some(format!(
                    "Sent {comment_count} review comment{plural} to agent session {}",
                    session_id.as_str()
                ));
            }
            BatchReviewHandoffOutcome::Failed {
                project_id,
                worktree_id,
                reason,
            } => {
                let key = WorktreeContextKey::new(project_id.clone(), worktree_id.clone());
                let state = self.state_for_mut(&key);
                // Crucial invariant: NEVER clear `state.comments` on error!
                state.last_handoff_error = Some(sanitize_handoff_text(reason));
                state.last_handoff_notice = None;
            }
        }
    }

    /// Builds a read-only [`BatchReviewDiffSnapshot`] for `DiffViewerView` showing `path`.
    #[must_use]
    pub fn snapshot_for_path(&self, path: &str) -> BatchReviewDiffSnapshot {
        let Some(state) = self.active_state() else {
            return BatchReviewDiffSnapshot::default();
        };
        let norm = normalize_rel_path(path);
        let path_comments = state
            .comments
            .iter()
            .filter(|c| c.path == norm)
            .cloned()
            .collect();
        BatchReviewDiffSnapshot {
            stepper: Some(BatchReviewStepperSnapshot {
                file_position_label: state.file_position_label(),
                file_count: state.files.len(),
                can_prev_file: state.can_prev_file(),
                can_next_file: state.can_next_file(),
            }),
            total_comments: state.comments.len(),
            path_comments,
            all_comments: state.comments.clone(),
            draft: state.draft.clone(),
            basket_open: state.basket_open,
            last_handoff_error: state.last_handoff_error.clone(),
            last_handoff_notice: state.last_handoff_notice.clone(),
        }
    }
}

/// Input payload for creating a new [`ReviewComment`] via [`BatchReviewStore::add_comment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewReviewComment {
    /// Repository-relative path.
    pub path: String,
    /// Anchored diff side (`Old` or `New`).
    pub side: DiffSide,
    /// 1-based inclusive line range.
    pub range: ReviewLineRange,
    /// User's review comment text.
    pub body: String,
    /// Diff excerpt around `range` (redacted automatically on insert).
    pub diff_excerpt: String,
    /// Optional hunk index owning the row.
    pub hunk_index: Option<usize>,
}

/// Active-worktree file stepper metadata displayed in [`super::diff_viewer::DiffViewerView`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchReviewStepperSnapshot {
    /// Stepper position label (`2 / 5` or `0 / 0`).
    pub file_position_label: String,
    /// Number of changed files in the active worktree.
    pub file_count: usize,
    /// Whether stepping to the previous file is enabled.
    pub can_prev_file: bool,
    /// Whether stepping to the next file is enabled.
    pub can_next_file: bool,
}

/// Read-only UI snapshot pushed from [`crate::WorkspaceShell`] into [`super::diff_viewer::DiffViewerView`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchReviewDiffSnapshot {
    /// Active-worktree file stepper metadata (`None` when no worktree is attached).
    pub stepper: Option<BatchReviewStepperSnapshot>,
    /// Total number of comments `N` in the active worktree's basket.
    pub total_comments: usize,
    /// Comments anchored to the currently displayed file.
    pub path_comments: Vec<ReviewComment>,
    /// All comments in the active worktree's basket (for the expandable basket drawer).
    pub all_comments: Vec<ReviewComment>,
    /// Active inline comment composer draft, if any.
    pub draft: Option<BatchReviewDraft>,
    /// Whether the basket drawer is expanded.
    pub basket_open: bool,
    /// Readable error from the last failed handoff (basket preserved).
    pub last_handoff_error: Option<String>,
    /// Confirmation message from the last successful handoff.
    pub last_handoff_notice: Option<String>,
}

/// Formatted, secret-redacted Batch Review handoff payload ready to send to an agent session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchReviewHandoffPayload {
    /// Owning `(ProjectId, WorktreeId)`.
    pub worktree_key: WorktreeContextKey,
    /// Number of comments `N` included in [`Self::prompt`].
    pub comment_count: usize,
    /// Structured Markdown prompt containing all N comments and redacted diff context.
    pub prompt: String,
}

/// Builds a secret-safe Markdown handoff payload for `comments`, verifying that every comment
/// belongs strictly to `worktree_key`.
///
/// # Errors
/// Returns [`BatchReviewError::EmptyBasket`] if `comments` is empty, or
/// [`BatchReviewError::WorktreeMismatch`] if any comment belongs to another worktree.
pub fn format_handoff_payload(
    worktree_key: &WorktreeContextKey,
    branch: Option<&str>,
    comments: &[ReviewComment],
) -> Result<BatchReviewHandoffPayload, BatchReviewError> {
    if comments.is_empty() {
        return Err(BatchReviewError::EmptyBasket);
    }
    for comment in comments {
        if &comment.worktree_key != worktree_key {
            return Err(BatchReviewError::WorktreeMismatch {
                expected: worktree_key.clone(),
                actual: comment.worktree_key.clone(),
            });
        }
    }

    let count = comments.len();
    let plural = if count == 1 { "" } else { "s" };
    let mut prompt = String::new();
    let branch_suffix = branch
        .filter(|b| !b.trim().is_empty())
        .map_or_else(String::new, |b| {
            format!(" (branch `{}`)", sanitize_handoff_text(b.trim()))
        });
    let _ = writeln!(
        prompt,
        "Batch Review Handoff — {count} comment{plural} for worktree `{}`{branch_suffix}:",
        worktree_key.worktree_id
    );
    prompt.push('\n');

    for (idx, comment) in comments.iter().enumerate() {
        let stale_tag = if comment.stale {
            " [remapped/stale]"
        } else {
            ""
        };
        let _ = writeln!(
            prompt,
            "{}. `{}:{}` ({}){stale_tag}",
            idx + 1,
            sanitize_handoff_text(&comment.path),
            comment.range.format_label(),
            comment.side.label(),
        );
        let _ = writeln!(
            prompt,
            "   Comment: {}",
            sanitize_handoff_text(&comment.body)
        );
        if !comment.diff_excerpt.trim().is_empty() {
            prompt.push_str("   Diff context:\n   ```diff\n");
            for line in sanitize_handoff_text(&comment.diff_excerpt).lines() {
                let _ = writeln!(prompt, "   {line}");
            }
            prompt.push_str("   ```\n");
        }
        prompt.push('\n');
    }

    let sanitized_prompt = sanitize_handoff_text(prompt.trim_end());
    Ok(BatchReviewHandoffPayload {
        worktree_key: worktree_key.clone(),
        comment_count: count,
        prompt: sanitized_prompt,
    })
}

/// Host command emitted by [`crate::WorkspaceShell`] when the user triggers `Cmd+Enter` /
/// `Send to Agent` in Batch Review (`KOVA-100`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchReviewHostCommand {
    /// Send all `comment_count` redacted comments with diff context to the active worktree's
    /// Herdr agent session.
    HandoffToAgent {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Optional preferred agent session currently focused in Mini-Herdr.
        preferred_session_id: Option<SessionId>,
        /// Number of review comments included in `prompt`.
        comment_count: usize,
        /// Secret-redacted Markdown prompt.
        prompt: String,
    },
}

/// Callback sink forwarding [`BatchReviewHostCommand`] from `kova_ui` to `kova_app`.
pub type BatchReviewHostSink = Arc<dyn Fn(BatchReviewHostCommand) + Send + Sync>;

/// Result of attempting to hand off a worktree's Batch Review basket to its Herdr agent session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchReviewHandoffOutcome {
    /// Payload was accepted by an active Herdr agent session for `(project_id, worktree_id)`.
    Delivered {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Target agent session identifier.
        session_id: SessionId,
        /// Number of review comments delivered.
        comment_count: usize,
    },
    /// Handoff failed (missing/finished/blocked/disconnected agent session or Herdr unavailable);
    /// the comment basket MUST remain intact.
    Failed {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Human-readable, secret-redacted error message.
        reason: String,
    },
}

/// Scrubs secrets from Batch Review text before handoff to an external agent session.
///
/// Reuses [`kova_config::redact_sensitive_text`] (key/value secrets, URL credentials,
/// `Authorization: Bearer ...`) and additionally redacts PEM private-key blocks, standalone
/// `Bearer <token>` strings, and common API token prefixes (`sk-`, `ghp_`, `gho_`, `github_pat_`,
/// `AKIA`, `xoxb-`, `xoxp-`).
#[must_use]
pub fn sanitize_handoff_text(input: &str) -> String {
    let without_pem = redact_pem_blocks(input);
    let base = redact_sensitive_text(&without_pem);
    let without_bearer = redact_bare_bearer(&base);
    redact_known_token_prefixes(&without_bearer)
}

fn redact_pem_blocks(input: &str) -> String {
    let mut out = input.to_owned();
    while let Some(start) = out.find("-----BEGIN ") {
        let Some(header_end_rel) = out[start..].find("PRIVATE KEY-----") else {
            break;
        };
        let after_header = start + header_end_rel + "PRIVATE KEY-----".len();
        let end = if let Some(footer_rel) = out[after_header..].find("-----END ") {
            let footer_start = after_header + footer_rel;
            out[footer_start..]
                .find("-----")
                .and_then(|first_dash| {
                    let after_end_word = footer_start + first_dash + "-----END ".len();
                    out.get(after_end_word..)
                        .and_then(|rest| rest.find("-----"))
                        .map(|close| after_end_word + close + "-----".len())
                })
                .unwrap_or(out.len())
        } else {
            out.len()
        };
        out.replace_range(start..end, "[REDACTED_PRIVATE_KEY]");
    }
    out
}

fn redact_bare_bearer(input: &str) -> String {
    let mut out = input.to_owned();
    let mut cursor = 0;
    while let Some(rel) = out[cursor..].to_ascii_lowercase().find("bearer ") {
        let token_start = cursor + rel + "bearer ".len();
        let rest = &out[token_start..];
        let token_end = rest
            .char_indices()
            .find(|(_, ch)| ch.is_ascii_whitespace() || matches!(ch, '"' | '\'' | ',' | ';' | ')'))
            .map_or(rest.len(), |(idx, _)| idx);
        if token_end == 0 || &rest[..token_end] == "[REDACTED]" {
            cursor = token_start + token_end;
            continue;
        }
        out.replace_range(token_start..token_start + token_end, "[REDACTED]");
        cursor = token_start + "[REDACTED]".len();
    }
    out
}

fn redact_known_token_prefixes(input: &str) -> String {
    const PREFIXES: [&str; 7] = [
        "sk-",
        "ghp_",
        "gho_",
        "github_pat_",
        "AKIA",
        "xoxb-",
        "xoxp-",
    ];
    let mut out = input.to_owned();
    for prefix in PREFIXES {
        let mut cursor = 0;
        while let Some(rel) = out[cursor..].find(prefix) {
            let start = cursor + rel;
            // Require a token boundary before prefix so identifiers like `task-1` are not matched.
            let prev_ok = start == 0
                || out[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| !ch.is_ascii_alphanumeric() && ch != '_');
            if !prev_ok {
                cursor = start + prefix.len();
                continue;
            }
            let rest = &out[start..];
            let token_len = rest
                .char_indices()
                .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')))
                .map_or(rest.len(), |(idx, _)| idx);
            // Only redact realistic secret tokens (at least prefix + 8 chars).
            if token_len < prefix.len() + 8 {
                cursor = start + token_len.max(prefix.len());
                continue;
            }
            out.replace_range(start..start + token_len, "[REDACTED]");
            cursor = start + "[REDACTED]".len();
        }
    }
    out
}

fn normalize_rel_path(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches("./").to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kova_tools::git::build_file_diff;

    fn wt_key(project: &str, wt: &str) -> WorktreeContextKey {
        let base = std::env::temp_dir().join("kova-batch-review-tests");
        let proj_dir = base.join("projects").join(project);
        let wt_dir = base.join("worktrees").join(project).join(wt);
        drop(std::fs::create_dir_all(&proj_dir));
        drop(std::fs::create_dir_all(&wt_dir));
        let paths = kova_config::KovaPaths::from_roots(
            base.join("config"),
            base.join("data"),
            base.join("cache"),
        )
        .expect("paths");
        let project_id = ProjectId::from_root(&proj_dir, &paths).expect("project id");
        let worktree_id = WorktreeId::from_root(&wt_dir, &paths).expect("worktree id");
        WorktreeContextKey::new(project_id, worktree_id)
    }

    fn mk_comment(
        path: &str,
        side: DiffSide,
        range: ReviewLineRange,
        body: &str,
        diff_excerpt: &str,
        hunk_index: Option<usize>,
    ) -> NewReviewComment {
        NewReviewComment {
            path: path.to_owned(),
            side,
            range,
            body: body.to_owned(),
            diff_excerpt: diff_excerpt.to_owned(),
            hunk_index,
        }
    }

    #[test]
    fn worktree_comment_baskets_are_strictly_isolated() {
        let mut store = BatchReviewStore::new();
        let wt_a = wt_key("proj-1", "wt-a");
        let wt_b = wt_key("proj-1", "wt-b");

        store.set_active_worktree(wt_a.clone());
        let id_a = store
            .add_comment(
                &wt_a,
                &mk_comment(
                    "src/lib.rs",
                    DiffSide::New,
                    ReviewLineRange::new(10, 12),
                    "Handle empty input",
                    "+10: fn parse(s: &str) {}",
                    Some(0),
                ),
            )
            .expect("add comment in wt-a");

        store.set_active_worktree(wt_b.clone());
        assert_eq!(
            store
                .active_state()
                .map(BatchReviewWorktreeState::comment_count),
            Some(0)
        );
        let id_b = store
            .add_comment(
                &wt_b,
                &mk_comment(
                    "src/lib.rs",
                    DiffSide::New,
                    ReviewLineRange::single(4),
                    "Rename helper",
                    "+4: fn helper() {}",
                    Some(0),
                ),
            )
            .expect("add comment in wt-b");

        // Editing wt-a's comment from wt-b must fail.
        assert_eq!(
            store
                .active_state_mut()
                .expect("wt-b active")
                .edit_comment(id_a, "tamper"),
            Err(BatchReviewError::CommentNotFound(id_a))
        );

        // Switching back to wt-a preserves wt-a's comments untouched and hides wt-b's.
        store.set_active_worktree(wt_a.clone());
        let state_a = store.active_state().expect("wt-a active");
        assert_eq!(state_a.comment_count(), 1);
        assert_eq!(state_a.comments[0].id, id_a);
        assert_eq!(state_a.comments[0].worktree_id(), &wt_a.worktree_id);
        assert_ne!(id_a, id_b);

        // Handoff payload rejects cross-worktree comment mixing.
        let mixed = vec![
            store.state_for(&wt_a).expect("wt-a").comments[0].clone(),
            store.state_for(&wt_b).expect("wt-b").comments[0].clone(),
        ];
        assert!(matches!(
            format_handoff_payload(&wt_a, Some("feat/a"), &mixed),
            Err(BatchReviewError::WorktreeMismatch { .. })
        ));
    }

    #[test]
    fn stepper_navigates_files_and_preserves_selection_across_sync() {
        let key = wt_key("proj-1", "wt-a");
        let mut state = BatchReviewWorktreeState::new(key);
        let mk = |path: &str| BatchReviewFile {
            path: path.to_owned(),
            source: DiffSource::LocalChanges {
                path: path.to_owned(),
            },
            change_kind: ChangeKind::Modified,
        };
        state.sync_files(vec![mk("src/a.rs"), mk("src/b.rs"), mk("src/c.rs")]);
        assert_eq!(state.file_position_label(), "1 / 3");
        assert!(!state.can_prev_file());
        assert!(state.can_next_file());

        assert_eq!(state.next_file().map(|f| f.path.as_str()), Some("src/b.rs"));
        assert_eq!(state.file_position_label(), "2 / 3");

        // Syncing with a new file prepended keeps `src/b.rs` selected.
        state.sync_files(vec![
            mk("Cargo.toml"),
            mk("src/a.rs"),
            mk("src/b.rs"),
            mk("src/c.rs"),
        ]);
        assert_eq!(
            state.current_file().map(|f| f.path.as_str()),
            Some("src/b.rs")
        );
        assert_eq!(state.file_position_label(), "3 / 4");

        assert_eq!(state.prev_file().map(|f| f.path.as_str()), Some("src/a.rs"));
        assert_eq!(state.file_position_label(), "2 / 4");
    }

    #[test]
    fn edit_and_delete_comments_in_basket() {
        let mut store = BatchReviewStore::new();
        let key = wt_key("proj-1", "wt-a");
        store.set_active_worktree(key.clone());

        let id1 = store
            .add_comment(
                &key,
                &mk_comment(
                    "src/a.rs",
                    DiffSide::New,
                    ReviewLineRange::single(5),
                    "Initial note",
                    "",
                    None,
                ),
            )
            .expect("add");
        let id2 = store
            .add_comment(
                &key,
                &mk_comment(
                    "src/b.rs",
                    DiffSide::Old,
                    ReviewLineRange::new(8, 10),
                    "Second note",
                    "",
                    None,
                ),
            )
            .expect("add");
        assert_eq!(store.active_state().expect("active").comment_count(), 2);

        store.start_edit_comment(id1).expect("start edit");
        store
            .active_state_mut()
            .expect("active")
            .draft
            .as_mut()
            .expect("draft")
            .text = "Updated note".to_owned();
        let updated_id = store.submit_active_draft().expect("submit edit");
        assert_eq!(updated_id, id1);
        assert_eq!(
            store.active_state().expect("active").comments[0].body,
            "Updated note"
        );

        let removed = store
            .active_state_mut()
            .expect("active")
            .remove_comment(id2);
        assert!(removed.is_some());
        assert_eq!(store.active_state().expect("active").comment_count(), 1);
    }

    #[test]
    fn remaps_ranges_after_insertions_deletions_and_removed_blocks() {
        // Insert 2 lines at the top -> L3-L4 shifts to L5-L6.
        let diff_insert = build_file_diff("a\nb\nc\nd\ne\n", "x\ny\na\nb\nc\nd\ne\n");
        assert_eq!(
            remap_range_after_diff(ReviewLineRange::new(3, 4), &diff_insert),
            RemappedRange::Mapped(ReviewLineRange::new(5, 6))
        );

        // Delete 2 lines at the top -> L4-L5 shifts up to L2-L3.
        let diff_delete_above = build_file_diff("a\nb\nc\nd\ne\n", "c\nd\ne\n");
        assert_eq!(
            remap_range_after_diff(ReviewLineRange::new(4, 5), &diff_delete_above),
            RemappedRange::Mapped(ReviewLineRange::new(2, 3))
        );

        // Delete the anchored range itself -> Deleted { nearest_new_line }.
        let diff_delete_target = build_file_diff("a\nb\nc\nd\ne\n", "a\ne\n");
        assert_eq!(
            remap_range_after_diff(ReviewLineRange::new(2, 4), &diff_delete_target),
            RemappedRange::Deleted {
                nearest_new_line: 2,
            }
        );

        // Store-level remapping updates range and marks deleted comments stale.
        let mut store = BatchReviewStore::new();
        let key = wt_key("proj-1", "wt-a");
        store.set_active_worktree(key.clone());
        let _ = store
            .add_comment(
                &key,
                &mk_comment(
                    "src/a.rs",
                    DiffSide::New,
                    ReviewLineRange::new(2, 4),
                    "Check this block",
                    "",
                    None,
                ),
            )
            .expect("add");
        store
            .active_state_mut()
            .expect("active")
            .remap_path_comments("src/a.rs", &diff_delete_target);
        let comment = &store.active_state().expect("active").comments[0];
        assert!(comment.stale);
        assert_eq!(comment.range, ReviewLineRange::single(2));
    }

    #[test]
    fn row_anchor_and_excerpt_work_for_both_diff_modes() {
        let diff = build_file_diff("fn a() {}\nlet old = 1;\n", "fn a() {}\nlet new = 2;\n");
        let sbs_anchor = row_to_review_anchor(&diff, DiffViewMode::SideBySide, 1).expect("sbs");
        assert_eq!(sbs_anchor.side, DiffSide::New);
        assert_eq!(sbs_anchor.range, ReviewLineRange::single(2));

        let uni_removed = row_to_review_anchor(&diff, DiffViewMode::Unified, 1).expect("removed");
        assert_eq!(uni_removed.side, DiffSide::Old);
        assert_eq!(uni_removed.range, ReviewLineRange::single(2));

        let excerpt = extract_diff_excerpt(&diff, DiffSide::New, ReviewLineRange::single(2), 1);
        assert!(excerpt.contains("+2: let new = 2;"));
    }

    #[test]
    fn handoff_payload_redacts_secrets_and_preserves_basket_on_failure() {
        let mut store = BatchReviewStore::new();
        let key = wt_key("proj-1", "wt-a");
        store.set_active_worktree(key.clone());
        let _ = store
            .add_comment(
                &key,
                &mk_comment(
                    "src/auth.rs",
                    DiffSide::New,
                    ReviewLineRange::new(10, 12),
                    "Do not hardcode api_key=supersecret123 or sk-proj1234567890abcdef",
                    "+10: const TOKEN: &str = \"ghp_1234567890abcdef123456\";\n+11: // Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.secret\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
                    Some(0),
                ),
            )
            .expect("add");

        let comments = &store.active_state().expect("active").comments;
        let payload =
            format_handoff_payload(&key, Some("feat/KOVA-100"), comments).expect("format payload");
        assert_eq!(payload.comment_count, 1);
        assert!(!payload.prompt.contains("supersecret123"));
        assert!(!payload.prompt.contains("sk-proj1234567890abcdef"));
        assert!(!payload.prompt.contains("ghp_1234567890abcdef123456"));
        assert!(!payload.prompt.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!payload.prompt.contains("MIIEowIBAAKCAQEA"));
        assert!(payload.prompt.contains("[REDACTED]"));
        assert!(payload.prompt.contains("[REDACTED_PRIVATE_KEY]"));

        // Failed handoff MUST preserve the basket and surface a readable error.
        store.apply_handoff_outcome(&BatchReviewHandoffOutcome::Failed {
            project_id: key.project_id.clone(),
            worktree_id: key.worktree_id.clone(),
            reason: "No active agent session; token=leak_me".to_owned(),
        });
        let state = store.active_state().expect("active");
        assert_eq!(state.comment_count(), 1);
        let err = state.last_handoff_error.as_deref().expect("error recorded");
        assert!(err.contains("No active agent session"));
        assert!(!err.contains("leak_me"));

        // Successful delivery clears ONLY this worktree's basket.
        store.apply_handoff_outcome(&BatchReviewHandoffOutcome::Delivered {
            project_id: key.project_id.clone(),
            worktree_id: key.worktree_id.clone(),
            session_id: SessionId::new("sess-1"),
            comment_count: 1,
        });
        let state = store.active_state().expect("active");
        assert_eq!(state.comment_count(), 0);
        assert!(state.last_handoff_error.is_none());
        assert!(
            state
                .last_handoff_notice
                .as_deref()
                .is_some_and(|m| m.contains("sess-1"))
        );
    }
}
