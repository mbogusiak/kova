//! Git *Diff Viewer* tab (`KOVA-080`): side-by-side and unified rendering of one file diff
//! with intraline highlights, `F7` / `Shift+F7` hunk navigation, and `Stage Hunk` /
//! `Revert Hunk` for local changes.
//!
//! [`DiffViewerModel`] is headless (no GPUI) and owns the [`FileDiff`], view mode and active
//! hunk; [`DiffViewerView`] renders it and runs every `gix` call on the background executor.

use std::ops::Range;
use std::sync::Arc;

use gpui::{
    App, ClickEvent, Context, Div, EventEmitter, FocusHandle, Focusable, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, ScrollStrategy,
    Stateful, StatefulInteractiveElement as _, Styled as _, Task, UniformListScrollHandle, Window,
    div, px, uniform_list,
};
use kova_core::WorktreeId;
use kova_theme::PluginVariant;
use kova_tools::git::{
    DiffLineKind, DiffTarget, FileDiff, GitRepository, IntralineSpan, LineChangeKind,
    SideBySideCell, UnifiedDiffRow,
};

use super::SendBatchReview;
use super::batch_review::{
    BatchReviewDiffSnapshot, BatchReviewStepperSnapshot, DEFAULT_EXCERPT_CONTEXT_LINES, DiffSide,
    ReviewComment, ReviewCommentId, ReviewLineRange, extract_diff_excerpt, row_to_review_anchor,
};
use super::syntax::{SyntaxLines, prepare, styled_text};
use crate::controls::{Button, ControlPalette};
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Key context set on the Diff Viewer and Merge Resolver roots.
pub const DIFF_VIEWER_KEY_CONTEXT: &str = "KovaDiffViewer";

/// Height of one diff row in logical pixels (fixed for `uniform_list` virtualization).
pub const DIFF_ROW_HEIGHT_PX: f32 = 20.0;

/// Width of a line-number gutter cell.
const LINE_NUMBER_WIDTH_PX: f32 = 44.0;

/// Width of the inline Batch Review gutter `+` button cell.
const REVIEW_GUTTER_WIDTH_PX: f32 = 24.0;

/// Layout of the diff rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffViewMode {
    /// Old text on the left, new text on the right, aligned with filler rows.
    #[default]
    SideBySide,
    /// One column with removed lines followed by added lines.
    Unified,
}

impl DiffViewMode {
    /// Toolbar label of the mode.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SideBySide => "Side-by-Side",
            Self::Unified => "Unified",
        }
    }
}

/// What a [`DiffViewerModel`] compares.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DiffSource {
    /// A named revision against the current working-tree file (read-only).
    Revision {
        /// Repository-relative path.
        path: String,
        /// Full commit ID.
        revision: String,
        /// Short display label.
        label: String,
    },
    /// Unstaged changes of `path`: the index entry against the working-tree file.
    LocalChanges {
        /// Repository-relative path.
        path: String,
    },
    /// Staged changes of `path`: `HEAD` against the index entry (read-only).
    Staged {
        /// Repository-relative path.
        path: String,
    },
    /// `path` as changed by `commit_id` against its first parent.
    Commit {
        /// Full hexadecimal commit id.
        commit_id: String,
        /// Abbreviated commit id for display.
        short_id: String,
        /// Repository-relative path.
        path: String,
    },
}

impl DiffSource {
    /// Repository-relative path of the compared file.
    #[must_use]
    pub fn path(&self) -> &str {
        match self {
            Self::LocalChanges { path }
            | Self::Staged { path }
            | Self::Commit { path, .. }
            | Self::Revision { path, .. } => path,
        }
    }

    /// Revision pair passed to [`GitRepository::diff_for_target`].
    #[must_use]
    pub fn target(&self) -> DiffTarget {
        match self {
            Self::Revision { revision, .. } => DiffTarget::RevisionVsWorktree {
                revision: revision.clone(),
            },
            Self::LocalChanges { .. } => DiffTarget::IndexVsWorktree,
            Self::Staged { .. } => DiffTarget::HeadVsIndex,
            Self::Commit {
                commit_id, path, ..
            } => DiffTarget::CommitVsParent {
                commit_id: commit_id.clone(),
                path: path.clone(),
            },
        }
    }

    /// Toolbar label of the compared revisions.
    #[must_use]
    pub fn revisions_label(&self) -> String {
        match self {
            Self::Revision { label, .. } => format!("{label} ↔ Working Tree"),
            Self::LocalChanges { .. } => "Index ↔ Working Tree".to_owned(),
            Self::Staged { .. } => "HEAD ↔ Index".to_owned(),
            Self::Commit { short_id, .. } => format!("{short_id}^ ↔ {short_id}"),
        }
    }

    /// Whether hunks can be staged or reverted (only local changes are writable).
    #[must_use]
    pub const fn is_writable(&self) -> bool {
        matches!(self, Self::LocalChanges { .. })
    }

    /// Whether hunks support directional apply controls (`»` Left→Right / `«` Right→Left).
    #[must_use]
    pub const fn can_transfer_hunks(&self) -> bool {
        matches!(self, Self::LocalChanges { .. } | Self::Staged { .. })
    }

    /// Stable tab key of this diff (`kova-diff://…`), unique per source.
    #[must_use]
    pub fn tab_key(&self) -> String {
        self.tab_key_for_worktree(None)
    }

    /// Stable tab key of this diff scoped to `worktree_id` so diffs for the same relative path
    /// in two different worktrees never overwrite each other (`KOVA-098`).
    #[must_use]
    pub fn tab_key_for_worktree(&self, worktree_id: Option<&WorktreeId>) -> String {
        let suffix = match self {
            Self::Revision { revision, path, .. } => format!("revision/{revision}/{path}"),
            Self::LocalChanges { path } => format!("local/{path}"),
            Self::Staged { path } => format!("staged/{path}"),
            Self::Commit {
                commit_id, path, ..
            } => format!("{commit_id}/{path}"),
        };
        if let Some(id) = worktree_id {
            format!("{DIFF_TAB_PREFIX}wt/{}/{suffix}", id.as_str())
        } else {
            format!("{DIFF_TAB_PREFIX}{suffix}")
        }
    }

    /// Tab title, e.g. `main.rs (diff)`.
    #[must_use]
    pub fn tab_title(&self) -> String {
        let name = self.path().rsplit('/').next().unwrap_or(self.path());
        match self {
            Self::Revision { label, .. } => format!("{name} @ {label}"),
            Self::LocalChanges { .. } => format!("{name} (diff)"),
            Self::Staged { .. } => format!("{name} (staged)"),
            Self::Commit { short_id, .. } => format!("{name} @ {short_id}"),
        }
    }
}

/// Prefix of virtual tab keys owned by Diff Viewer tabs.
pub const DIFF_TAB_PREFIX: &str = "kova-diff://";

/// Headless state of one Diff Viewer tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffViewerModel {
    source: DiffSource,
    diff: FileDiff,
    mode: DiffViewMode,
    active_hunk: Option<usize>,
    loading: bool,
    error: Option<String>,
}

impl DiffViewerModel {
    /// Creates an empty (loading) model for `source`.
    #[must_use]
    pub fn new(source: DiffSource) -> Self {
        Self {
            source,
            diff: FileDiff::default(),
            mode: DiffViewMode::default(),
            active_hunk: None,
            loading: true,
            error: None,
        }
    }

    /// Compared source.
    #[must_use]
    pub const fn source(&self) -> &DiffSource {
        &self.source
    }

    /// Current diff.
    #[must_use]
    pub const fn diff(&self) -> &FileDiff {
        &self.diff
    }

    /// Current row layout.
    #[must_use]
    pub const fn mode(&self) -> DiffViewMode {
        self.mode
    }

    /// Whether a load is in flight.
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.loading
    }

    /// Last load or patch error, if any.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Marks a load as started.
    pub fn begin_load(&mut self) {
        self.loading = true;
    }

    /// Installs a freshly computed diff, keeping the active hunk index when still in range.
    pub fn set_diff(&mut self, diff: FileDiff) {
        let count = diff.hunks.len();
        self.diff = diff;
        self.loading = false;
        self.error = None;
        self.active_hunk = match (count, self.active_hunk) {
            (0, _) => None,
            (n, Some(idx)) => Some(idx.min(n - 1)),
            (_, None) => Some(0),
        };
    }

    /// Records a load or patch error.
    pub fn set_error(&mut self, error: impl Into<String>) {
        self.loading = false;
        self.error = Some(error.into());
    }

    /// Switches the row layout.
    pub fn set_mode(&mut self, mode: DiffViewMode) {
        self.mode = mode;
    }

    /// Toggles between [`DiffViewMode::SideBySide`] and [`DiffViewMode::Unified`].
    pub fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            DiffViewMode::SideBySide => DiffViewMode::Unified,
            DiffViewMode::Unified => DiffViewMode::SideBySide,
        };
    }

    /// Number of hunks.
    #[must_use]
    pub fn hunk_count(&self) -> usize {
        self.diff.hunks.len()
    }

    /// Index of the highlighted hunk.
    #[must_use]
    pub const fn active_hunk(&self) -> Option<usize> {
        self.active_hunk
    }

    /// Moves to the next hunk; returns `false` at the last one.
    pub fn next_hunk(&mut self) -> bool {
        let count = self.hunk_count();
        let next = match self.active_hunk {
            None if count > 0 => 0,
            Some(idx) if idx + 1 < count => idx + 1,
            _ => return false,
        };
        self.active_hunk = Some(next);
        true
    }

    /// Moves to the previous hunk; returns `false` at the first one.
    pub fn prev_hunk(&mut self) -> bool {
        let count = self.hunk_count();
        let prev = match self.active_hunk {
            None if count > 0 => count - 1,
            Some(idx) if idx > 0 => idx - 1,
            _ => return false,
        };
        self.active_hunk = Some(prev);
        true
    }

    /// Selects hunk `idx` when it exists.
    pub fn select_hunk(&mut self, idx: usize) -> bool {
        if idx < self.hunk_count() {
            self.active_hunk = Some(idx);
            true
        } else {
            false
        }
    }

    /// Navigation counter, e.g. `2 / 5` (or `0 / 0`).
    #[must_use]
    pub fn position_label(&self) -> String {
        let count = self.hunk_count();
        let pos = self.active_hunk.map_or(0, |idx| idx + 1);
        format!("{pos} / {count}")
    }

    /// Number of rows in the current layout.
    #[must_use]
    pub fn row_count(&self) -> usize {
        match self.mode {
            DiffViewMode::SideBySide => self.diff.side_by_side_rows.len(),
            DiffViewMode::Unified => self.diff.unified_rows.len(),
        }
    }

    /// Row range of `hunk` in the current layout.
    #[must_use]
    pub fn hunk_rows(&self, hunk: usize) -> Option<Range<usize>> {
        let h = self.diff.hunks.get(hunk)?;
        Some(match self.mode {
            DiffViewMode::SideBySide => {
                h.side_by_side_start_row..h.side_by_side_start_row + h.side_by_side_row_count
            }
            DiffViewMode::Unified => h.unified_start_row..h.unified_start_row + h.unified_row_count,
        })
    }

    /// First row of the active hunk in the current layout.
    #[must_use]
    pub fn active_row(&self) -> Option<usize> {
        self.active_hunk
            .and_then(|idx| self.hunk_rows(idx))
            .map(|rows| rows.start)
    }

    /// Hunk owning `row` in the current layout.
    #[must_use]
    pub fn hunk_at_row(&self, row: usize) -> Option<usize> {
        match self.mode {
            DiffViewMode::SideBySide => self.diff.side_by_side_rows.get(row)?.hunk_idx,
            DiffViewMode::Unified => self.diff.unified_rows.get(row)?.hunk_idx,
        }
    }

    /// Whether `Stage Hunk` / `Revert Hunk` apply to the active hunk.
    #[must_use]
    pub fn can_modify_active_hunk(&self) -> bool {
        self.source.is_writable() && self.active_hunk.is_some() && !self.loading
    }

    /// 1-based line in the new text to open in the editor for the active hunk.
    #[must_use]
    pub fn active_new_line(&self) -> Option<usize> {
        let hunk = self.diff.hunks.get(self.active_hunk?)?;
        Some(hunk.new_range.start + 1)
    }
}

/// Events emitted by [`DiffViewerView`] to the workspace shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffViewerEvent {
    /// A hunk of `path` was staged into the index.
    HunkStaged(String),
    /// The user asked to revert hunk `hunk` of `path` (the shell checks for unsaved edits and
    /// then calls [`DiffViewerView::perform_revert`]).
    RevertRequested {
        /// Repository-relative path.
        path: String,
        /// Hunk index in the current diff.
        hunk: usize,
    },
    /// A hunk of `path` was reverted in the working tree.
    HunkReverted(String),
    /// Open `path` in the editor at the 1-based `line`.
    OpenInEditor {
        /// Repository-relative path.
        path: String,
        /// 1-based line.
        line: Option<usize>,
    },
    /// Step to the previous or next changed file in the active worktree (`KOVA-100`).
    StepFile {
        /// `true` for next file, `false` for previous file.
        forward: bool,
    },
    /// User clicked gutter `+` on a diff row to open an inline review comment composer.
    OpenCommentDraft {
        /// Repository-relative path.
        path: String,
        /// Anchored diff side (`Old` or `New`).
        side: DiffSide,
        /// Anchored 1-based inclusive line range.
        range: ReviewLineRange,
        /// Secret-redacted diff excerpt around `range`.
        diff_excerpt: String,
        /// Optional hunk index owning the row.
        hunk_index: Option<usize>,
    },
    /// Inline comment draft text changed.
    DraftTextChanged(String),
    /// Submit the active inline comment draft into the worktree basket.
    SubmitCommentDraft,
    /// Cancel the active inline comment draft.
    CancelCommentDraft,
    /// Start editing an existing review comment from the basket.
    EditComment(ReviewCommentId),
    /// Delete an existing review comment from the basket.
    DeleteComment(ReviewCommentId),
    /// Toggle visibility of the worktree comment basket drawer.
    ToggleBasket,
    /// Navigate to the diff for a file referenced in the comment basket.
    SelectBasketFile(String),
    /// Send all N comments in the active worktree's basket to its Herdr agent (`Cmd+Enter`).
    SendBatchReview,
    /// A freshly computed diff finished loading (used to remap anchored comment ranges).
    DiffLoaded {
        /// Repository-relative path.
        path: String,
        /// Newly loaded diff.
        diff: FileDiff,
    },
    /// Save a lightweight local Shadow Checkpoint for the active worktree (`KOVA-157`).
    SaveCheckpoint,
    /// Restore the most recent Shadow Checkpoint for the active worktree (`KOVA-157`).
    RestoreLatestCheckpoint,
    /// Close the active Diff Viewer tab (`Escape` or toolbar `×`).
    CloseRequested,
}

/// Theme colours of the diff rows.
#[derive(Debug, Clone, Copy)]
pub struct DiffColors {
    /// Primary text.
    pub text: Hsla,
    /// Muted text (line numbers, labels).
    pub muted: Hsla,
    /// Editor background.
    pub background: Hsla,
    /// Toolbar / header background.
    pub toolbar: Hsla,
    /// Subtle border.
    pub border: Hsla,
    /// Active hunk frame.
    pub focus: Hsla,
    /// Added-line background.
    pub added_bg: Hsla,
    /// Added intraline span background.
    pub added_strong: Hsla,
    /// Removed-line background.
    pub removed_bg: Hsla,
    /// Removed intraline span background.
    pub removed_strong: Hsla,
    /// Modified-line background.
    pub modified_bg: Hsla,
    /// Filler cell background.
    pub filler: Hsla,
}

impl DiffColors {
    /// Resolves the colours from the active theme (gutter `git_*` tokens alpha-blended).
    #[must_use]
    pub fn from_theme(theme: &KovaTheme) -> Self {
        let with_alpha = |color: Hsla, a: f32| Hsla { a, ..color };
        let added = hsla_from_rgba(theme.gutter().git_added);
        let removed = hsla_from_rgba(theme.gutter().git_deleted);
        let modified = hsla_from_rgba(theme.gutter().git_modified);
        let muted = hsla_from_rgba(theme.text().muted);
        Self {
            text: hsla_from_rgba(theme.text().primary),
            muted,
            background: hsla_from_rgba(theme.surfaces().editor),
            toolbar: hsla_from_rgba(theme.surfaces().island),
            border: hsla_from_rgba(theme.borders().subtle),
            focus: hsla_from_rgba(theme.borders().focus),
            added_bg: with_alpha(added, 0.14),
            added_strong: with_alpha(added, 0.38),
            removed_bg: with_alpha(removed, 0.14),
            removed_strong: with_alpha(removed, 0.38),
            modified_bg: with_alpha(modified, 0.12),
            filler: with_alpha(muted, 0.06),
        }
    }
}

/// GPUI view of one Diff Viewer tab.
pub struct DiffViewerView {
    model: DiffViewerModel,
    old_syntax: SyntaxLines,
    new_syntax: SyntaxLines,
    review: BatchReviewDiffSnapshot,
    checkpoint_count: usize,
    repo: Option<Arc<GitRepository>>,
    scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
    load_epoch: u64,
    task: Option<Task<()>>,
}

impl std::fmt::Debug for DiffViewerView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiffViewerView")
            .field("model", &self.model)
            .field("has_repo", &self.repo.is_some())
            .finish_non_exhaustive()
    }
}

impl EventEmitter<DiffViewerEvent> for DiffViewerView {}

impl Focusable for DiffViewerView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl DiffViewerView {
    /// Creates the view and starts loading the diff of `source` from `repo`.
    pub fn new(
        repo: Option<Arc<GitRepository>>,
        source: DiffSource,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let mut view = Self {
            model: DiffViewerModel::new(source),
            old_syntax: SyntaxLines::default(),
            new_syntax: SyntaxLines::default(),
            review: BatchReviewDiffSnapshot::default(),
            checkpoint_count: 0,
            repo,
            scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            load_epoch: 0,
            task: None,
        };
        view.reload(cx);
        view
    }

    /// Updates the worktree-scoped Batch Review UI snapshot rendered by this view (`KOVA-100`).
    pub fn set_batch_review_snapshot(
        &mut self,
        snapshot: BatchReviewDiffSnapshot,
        cx: &mut Context<'_, Self>,
    ) {
        self.review = snapshot;
        cx.notify();
    }

    /// Updates the count of saved Shadow Checkpoints for the active worktree (`KOVA-157`).
    pub fn set_checkpoint_count(&mut self, count: usize, cx: &mut Context<'_, Self>) {
        if self.checkpoint_count != count {
            self.checkpoint_count = count;
            cx.notify();
        }
    }

    /// Headless model.
    #[must_use]
    pub const fn model(&self) -> &DiffViewerModel {
        &self.model
    }

    /// The view's focus handle.
    #[must_use]
    pub const fn focus_handle_ref(&self) -> &FocusHandle {
        &self.focus_handle
    }

    /// Recomputes the diff on the background executor.
    pub fn reload(&mut self, cx: &mut Context<'_, Self>) {
        let Some(repo) = self.repo.clone() else {
            self.model.set_error("No Git repository");
            cx.notify();
            return;
        };
        self.model.begin_load();
        self.load_epoch = self.load_epoch.wrapping_add(1);
        let epoch = self.load_epoch;
        let source = self.model.source().clone();
        let path = source.path().to_owned();
        let job = cx.background_executor().spawn(async move {
            repo.diff_for_target(source.path(), &source.target())
                .map(|(old, new, diff)| {
                    let old_syntax = prepare(&old, &path);
                    let new_syntax = prepare(&new, &path);
                    (diff, old_syntax, new_syntax)
                })
        });
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ignored = this.update(cx, |view, cx| {
                if view.load_epoch != epoch {
                    return;
                }
                match result {
                    Ok((diff, old_syntax, new_syntax)) => {
                        let loaded_path = view.model.source().path().to_owned();
                        let loaded_diff = diff.clone();
                        view.model.set_diff(diff);
                        view.old_syntax = old_syntax;
                        view.new_syntax = new_syntax;
                        cx.emit(DiffViewerEvent::DiffLoaded {
                            path: loaded_path,
                            diff: loaded_diff,
                        });
                    }
                    Err(err) => view.model.set_error(err.to_string()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Jumps to the next hunk (`F7`).
    pub fn next_change(&mut self, cx: &mut Context<'_, Self>) {
        if self.model.next_hunk() {
            self.scroll_to_active();
            cx.notify();
        }
    }

    /// Jumps to the previous hunk (`Shift+F7`).
    pub fn prev_change(&mut self, cx: &mut Context<'_, Self>) {
        if self.model.prev_hunk() {
            self.scroll_to_active();
            cx.notify();
        }
    }

    fn scroll_to_active(&self) {
        if let Some(row) = self.model.active_row() {
            self.scroll.scroll_to_item(row, ScrollStrategy::Center);
        }
    }

    fn set_mode(&mut self, mode: DiffViewMode, cx: &mut Context<'_, Self>) {
        self.model.set_mode(mode);
        self.scroll_to_active();
        cx.notify();
    }

    /// Stages the active hunk on the background executor.
    pub fn stage_active_hunk(&mut self, cx: &mut Context<'_, Self>) {
        if !self.model.can_modify_active_hunk() {
            return;
        }
        if let Some(hunk) = self.model.active_hunk() {
            self.stage_hunk(hunk, cx);
        }
    }

    /// Stages a specific hunk (`«` transfer from Working Tree into Git index) on the background
    /// executor.
    pub fn stage_hunk(&mut self, hunk: usize, cx: &mut Context<'_, Self>) {
        if !self.model.source().is_writable() || hunk >= self.model.hunk_count() {
            return;
        }
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let path = self.model.source().path().to_owned();
        let job_path = path.clone();
        let job = cx
            .background_executor()
            .spawn(async move { repo.stage_hunk(&job_path, hunk) });
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ignored = this.update(cx, |view, cx| {
                match result {
                    Ok(()) => {
                        cx.emit(DiffViewerEvent::HunkStaged(path));
                        view.reload(cx);
                    }
                    Err(err) => view.model.set_error(err.to_string()),
                }
                cx.notify();
            });
        }));
    }

    /// Asks the shell to revert the active hunk ([`DiffViewerEvent::RevertRequested`]).
    pub fn request_revert_active_hunk(&mut self, cx: &mut Context<'_, Self>) {
        if !self.model.can_modify_active_hunk() {
            return;
        }
        if let Some(hunk) = self.model.active_hunk() {
            self.request_revert_hunk(hunk, cx);
        }
    }

    /// Asks the shell to revert a specific hunk (`»` transfer from left to right).
    ///
    /// For `LocalChanges` (`Index ↔ Working Tree`) this replaces the right-side working-tree hunk
    /// with the left-side index version. For `Staged` (`HEAD ↔ Index`) this unstages that hunk
    /// back to `HEAD`.
    pub fn request_revert_hunk(&mut self, hunk: usize, cx: &mut Context<'_, Self>) {
        if !self.model.source().can_transfer_hunks() || hunk >= self.model.hunk_count() {
            return;
        }
        if matches!(self.model.source(), DiffSource::Staged { .. }) {
            let Some(repo) = self.repo.clone() else {
                return;
            };
            let path = self.model.source().path().to_owned();
            let job_path = path.clone();
            let job = cx
                .background_executor()
                .spawn(async move { repo.unstage_hunk(&job_path, hunk) });
            self.task = Some(cx.spawn(async move |this, cx| {
                let result = job.await;
                let _ignored = this.update(cx, |view, cx| {
                    match result {
                        Ok(()) => {
                            cx.emit(DiffViewerEvent::HunkReverted(path));
                            view.reload(cx);
                        }
                        Err(err) => view.model.set_error(err.to_string()),
                    }
                    cx.notify();
                });
            }));
            return;
        }
        cx.emit(DiffViewerEvent::RevertRequested {
            path: self.model.source().path().to_owned(),
            hunk,
        });
    }

    /// Reverts hunk `hunk` in the working tree on the background executor.
    pub fn perform_revert(&mut self, hunk: usize, cx: &mut Context<'_, Self>) {
        if !self.model.source().is_writable() {
            return;
        }
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let path = self.model.source().path().to_owned();
        let job_path = path.clone();
        let job = cx
            .background_executor()
            .spawn(async move { repo.revert_hunk(&job_path, hunk) });
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ignored = this.update(cx, |view, cx| {
                match result {
                    Ok(()) => {
                        cx.emit(DiffViewerEvent::HunkReverted(path));
                        view.reload(cx);
                    }
                    Err(err) => view.model.set_error(err.to_string()),
                }
                cx.notify();
            });
        }));
    }

    fn open_in_editor(&mut self, cx: &mut Context<'_, Self>) {
        cx.emit(DiffViewerEvent::OpenInEditor {
            path: self.model.source().path().to_owned(),
            line: self.model.active_new_line(),
        });
    }

    fn open_comment_for_row(&mut self, row: usize, cx: &mut Context<'_, Self>) {
        let Some(anchor) = row_to_review_anchor(self.model.diff(), self.model.mode(), row) else {
            return;
        };
        let diff_excerpt = extract_diff_excerpt(
            self.model.diff(),
            anchor.side,
            anchor.range,
            DEFAULT_EXCERPT_CONTEXT_LINES,
        );
        cx.emit(DiffViewerEvent::OpenCommentDraft {
            path: self.model.source().path().to_owned(),
            side: anchor.side,
            range: anchor.range,
            diff_excerpt,
            hunk_index: anchor.hunk_index,
        });
    }

    fn emit_send_batch_review(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(draft) = &self.review.draft
            && !draft.text.trim().is_empty()
        {
            cx.emit(DiffViewerEvent::SubmitCommentDraft);
        }
        cx.emit(DiffViewerEvent::SendBatchReview);
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let ks = &event.keystroke;
        if (ks.modifiers.platform || ks.modifiers.control) && ks.key == "enter" {
            self.emit_send_batch_review(cx);
            cx.stop_propagation();
            return;
        }
        let Some(draft) = self.review.draft.clone() else {
            if !ks.modifiers.platform && !ks.modifiers.control && !ks.modifiers.alt {
                match ks.key.as_str() {
                    "escape" => {
                        cx.emit(DiffViewerEvent::CloseRequested);
                        cx.stop_propagation();
                    }
                    "a" | "y" if self.model.source().is_writable() => {
                        self.stage_active_hunk(cx);
                        cx.stop_propagation();
                    }
                    "r" if self.model.source().is_writable() => {
                        self.request_revert_active_hunk(cx);
                        cx.stop_propagation();
                    }
                    "n" | "]" => {
                        let at_last = self.model.diff().hunks.is_empty()
                            || self
                                .model
                                .active_hunk()
                                .is_some_and(|i| i + 1 >= self.model.diff().hunks.len());
                        if at_last
                            && self
                                .review
                                .stepper
                                .as_ref()
                                .is_some_and(|s| s.can_next_file)
                        {
                            cx.emit(DiffViewerEvent::StepFile { forward: true });
                        } else {
                            self.next_change(cx);
                        }
                        cx.stop_propagation();
                    }
                    "p" | "[" => {
                        let at_first = self.model.diff().hunks.is_empty()
                            || self.model.active_hunk() == Some(0);
                        if at_first
                            && self
                                .review
                                .stepper
                                .as_ref()
                                .is_some_and(|s| s.can_prev_file)
                        {
                            cx.emit(DiffViewerEvent::StepFile { forward: false });
                        } else {
                            self.prev_change(cx);
                        }
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }
            return;
        };
        match ks.key.as_str() {
            "escape" => {
                cx.emit(DiffViewerEvent::CancelCommentDraft);
                cx.stop_propagation();
            }
            "enter" => {
                if ks.modifiers.shift {
                    let mut text = draft.text;
                    text.push('\n');
                    cx.emit(DiffViewerEvent::DraftTextChanged(text));
                } else {
                    cx.emit(DiffViewerEvent::SubmitCommentDraft);
                }
                cx.stop_propagation();
            }
            "backspace" => {
                let mut text = draft.text;
                text.pop();
                cx.emit(DiffViewerEvent::DraftTextChanged(text));
                cx.stop_propagation();
            }
            _ => {
                if !ks.modifiers.platform
                    && !ks.modifiers.control
                    && let Some(ch) = ks.key_char.as_deref()
                    && !ch.is_empty()
                    && !ch.chars().all(char::is_control)
                {
                    let mut text = draft.text;
                    text.push_str(ch);
                    cx.emit(DiffViewerEvent::DraftTextChanged(text));
                    cx.stop_propagation();
                }
            }
        }
    }

    fn row_comment_count(&self, row: usize) -> usize {
        let Some(anchor) = row_to_review_anchor(self.model.diff(), self.model.mode(), row) else {
            return 0;
        };
        self.review
            .path_comments
            .iter()
            .filter(|c| c.side == anchor.side && c.range.contains(anchor.range.start_line))
            .count()
    }

    fn render_toolbar_stepper(
        stepper: &BatchReviewStepperSnapshot,
        colors: DiffColors,
        cp: &ControlPalette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let prev_variant = if stepper.can_prev_file {
            PluginVariant::Primary
        } else {
            PluginVariant::Muted
        };
        let next_variant = if stepper.can_next_file {
            PluginVariant::Primary
        } else {
            PluginVariant::Muted
        };
        div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(
                Button::ghost("◀", prev_variant)
                    .render("diff-step-prev-file", cp)
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                        cx.emit(DiffViewerEvent::StepFile { forward: false });
                    })),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(colors.muted)
                    .child(format!("File {}", stepper.file_position_label)),
            )
            .child(
                Button::ghost("▶", next_variant)
                    .render("diff-step-next-file", cp)
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                        cx.emit(DiffViewerEvent::StepFile { forward: true });
                    })),
            )
    }

    fn render_toolbar_review_controls(
        &self,
        cp: &ControlPalette,
        cx: &Context<'_, Self>,
    ) -> Option<Div> {
        self.review.stepper.as_ref()?;
        let basket_variant = if self.review.total_comments > 0 || self.review.basket_open {
            PluginVariant::Primary
        } else {
            PluginVariant::Muted
        };
        let mut group = div().flex().items_center().gap(px(4.0)).child(
            Button::ghost(
                format!("Review ({})", self.review.total_comments),
                basket_variant,
            )
            .render("diff-toggle-basket", cp)
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                cx.emit(DiffViewerEvent::ToggleBasket);
            })),
        );
        if self.review.total_comments > 0 {
            group = group.child(
                Button::ghost("Send (⌘↵)", PluginVariant::Primary)
                    .render("diff-send-batch-review", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.emit_send_batch_review(cx);
                    })),
            );
        }
        Some(group)
    }

    fn render_toolbar_checkpoint_controls(
        &self,
        cp: &ControlPalette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let snapshot_label = if self.checkpoint_count > 0 {
            format!("Snapshot ({})", self.checkpoint_count)
        } else {
            "Snapshot".to_owned()
        };
        let mut group = div().flex().items_center().gap(px(4.0)).child(
            Button::ghost(snapshot_label, PluginVariant::Muted)
                .render("diff-save-checkpoint", cp)
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    cx.emit(DiffViewerEvent::SaveCheckpoint);
                })),
        );
        if self.checkpoint_count > 0 {
            group = group.child(
                Button::ghost("Undo", PluginVariant::Muted)
                    .render("diff-restore-checkpoint", cp)
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                        cx.emit(DiffViewerEvent::RestoreLatestCheckpoint);
                    })),
            );
        }
        group
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders diff toolbar with stepper, mode switch, hunk actions, checkpoints, and close button"
    )]
    fn render_toolbar(
        &self,
        colors: DiffColors,
        cp: &ControlPalette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let model = &self.model;
        let review = &self.review;
        let mode_button = |mode: DiffViewMode, id: &'static str| {
            let variant = if model.mode() == mode {
                PluginVariant::Primary
            } else {
                PluginVariant::Muted
            };
            Button::ghost(mode.label(), variant)
                .render(id, cp)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.set_mode(mode, cx);
                }))
        };
        let mut bar = div()
            .flex_none()
            .h(px(34.0))
            .w_full()
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .bg(colors.toolbar)
            .border_b_1()
            .border_color(colors.border)
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(colors.text)
                    .child(model.source().path().to_owned()),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(colors.muted)
                    .child(model.source().revisions_label()),
            );

        if let Some(stepper) = review.stepper.as_ref().filter(|s| s.file_count > 0) {
            bar = bar.child(Self::render_toolbar_stepper(stepper, colors, cp, cx));
        }

        bar = bar
            .child(div().flex_1())
            .child(mode_button(DiffViewMode::SideBySide, "diff-mode-sbs"))
            .child(mode_button(DiffViewMode::Unified, "diff-mode-unified"))
            .child(
                Button::ghost("↑", PluginVariant::Muted)
                    .render("diff-prev-change", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.prev_change(cx))),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(colors.muted)
                    .child(model.position_label()),
            )
            .child(
                Button::ghost("↓", PluginVariant::Muted)
                    .render("diff-next-change", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.next_change(cx))),
            );
        if let Some(review_controls) = self.render_toolbar_review_controls(cp, cx) {
            bar = bar.child(review_controls);
        }
        if model.source().can_transfer_hunks() {
            let has_hunk = model.active_hunk().is_some() && !model.is_loading();
            let variant = if has_hunk {
                PluginVariant::Primary
            } else {
                PluginVariant::Muted
            };
            bar = bar.child(
                Button::ghost("» Apply Left", variant)
                    .render("diff-revert-hunk", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        if let Some(hunk) = this.model.active_hunk() {
                            this.request_revert_hunk(hunk, cx);
                        }
                    })),
            );
            if model.source().is_writable() {
                bar = bar.child(
                    Button::ghost("« Apply Right", variant)
                        .render("diff-stage-hunk", cp)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.stage_active_hunk(cx);
                        })),
                );
            }
        }
        bar = bar.child(self.render_toolbar_checkpoint_controls(cp, cx));
        bar.child(
            Button::ghost("Open File", PluginVariant::Muted)
                .render("diff-open-file", cp)
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.open_in_editor(cx))),
        )
        .child(
            div()
                .id("diff-close-btn")
                .w(px(24.0))
                .h(px(24.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(14.0))
                .text_color(colors.muted)
                .hover(move |s| s.bg(cp.hover).text_color(colors.text))
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    cx.emit(DiffViewerEvent::CloseRequested);
                }))
                .child(crate::dock::project_icons::vector_icon(
                    11.0,
                    11.0,
                    move |ox, oy, window| {
                        crate::dock::project_icons::stroke_segments(
                            window,
                            1.35,
                            colors.muted,
                            &[&[(2.2, 2.2), (8.8, 8.8)], &[(8.8, 2.2), (2.2, 8.8)]],
                            ox,
                            oy,
                        );
                    },
                )),
        )
    }

    fn render_review_banner(&self, colors: DiffColors, cx: &Context<'_, Self>) -> Option<Div> {
        let (is_error, message) = if let Some(err) = &self.review.last_handoff_error {
            (true, err.clone())
        } else if let Some(notice) = &self.review.last_handoff_notice {
            (false, notice.clone())
        } else {
            return None;
        };
        let bg = if is_error {
            colors.removed_bg
        } else {
            colors.added_bg
        };
        let _ = cx;
        Some(
            div()
                .flex_none()
                .w_full()
                .px(px(12.0))
                .py(px(6.0))
                .bg(bg)
                .border_b_1()
                .border_color(colors.border)
                .text_size(px(11.5))
                .text_color(colors.text)
                .child(message),
        )
    }

    fn render_draft_composer(
        &self,
        colors: DiffColors,
        cp: &ControlPalette,
        cx: &Context<'_, Self>,
    ) -> Option<Div> {
        let draft = self.review.draft.as_ref()?;
        let heading = if let Some(id) = draft.editing_id {
            format!(
                "Edit comment {id} on {}:{} ({})",
                draft.path,
                draft.range.format_label(),
                draft.side.label()
            )
        } else {
            format!(
                "Add comment on {}:{} ({})",
                draft.path,
                draft.range.format_label(),
                draft.side.label()
            )
        };
        let body_display = if draft.text.is_empty() {
            "Type review comment… (Enter to save, Esc to cancel, ⌘Enter to send basket)".to_owned()
        } else {
            format!("{}▏", draft.text)
        };
        let body_color = if draft.text.is_empty() {
            colors.muted
        } else {
            colors.text
        };
        Some(
            div()
                .flex_none()
                .w_full()
                .px(px(12.0))
                .py(px(8.0))
                .bg(colors.toolbar)
                .border_b_1()
                .border_color(colors.focus)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.text)
                                .child(heading),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::ghost("Save", PluginVariant::Primary)
                                .render("diff-draft-save", cp)
                                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                    cx.emit(DiffViewerEvent::SubmitCommentDraft);
                                })),
                        )
                        .child(
                            Button::ghost("Cancel", PluginVariant::Muted)
                                .render("diff-draft-cancel", cp)
                                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                    cx.emit(DiffViewerEvent::CancelCommentDraft);
                                })),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(4.0))
                        .bg(colors.background)
                        .border_1()
                        .border_color(colors.border)
                        .text_size(px(12.0))
                        .text_color(body_color)
                        .child(body_display),
                ),
        )
    }

    fn render_basket_comment_row(
        comment: &ReviewComment,
        colors: DiffColors,
        cp: &ControlPalette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let id = comment.id;
        let path = comment.path.clone();
        let loc = comment.location_label();
        let stale_tag = if comment.stale { " [stale]" } else { "" };
        div()
            .w_full()
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(4.0))
            .bg(colors.background)
            .border_1()
            .border_color(colors.border)
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .id(("basket-loc", id.0))
                    .cursor_pointer()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(colors.focus)
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(DiffViewerEvent::SelectBasketFile(path.clone()));
                    }))
                    .child(format!("{loc}{stale_tag}")),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(11.5))
                    .text_color(colors.text)
                    .child(comment.body.clone()),
            )
            .child(
                Button::ghost("Edit", PluginVariant::Muted)
                    .render(("basket-edit", id.0), cp)
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(DiffViewerEvent::EditComment(id));
                    })),
            )
            .child(
                Button::ghost("Delete", PluginVariant::Muted)
                    .render(("basket-delete", id.0), cp)
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(DiffViewerEvent::DeleteComment(id));
                    })),
            )
    }

    fn render_basket_drawer(
        &self,
        colors: DiffColors,
        cp: &ControlPalette,
        cx: &Context<'_, Self>,
    ) -> Option<Div> {
        if !self.review.basket_open {
            return None;
        }
        let mut drawer = div()
            .flex_none()
            .w_full()
            .max_h(px(220.0))
            .overflow_hidden()
            .px(px(12.0))
            .py(px(8.0))
            .bg(colors.toolbar)
            .border_b_1()
            .border_color(colors.border)
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.text)
                            .child(format!("Review Basket ({})", self.review.total_comments)),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::ghost("Send to Agent (⌘↵)", PluginVariant::Primary)
                            .render("diff-basket-send", cp)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.emit_send_batch_review(cx);
                            })),
                    ),
            );
        if self.review.all_comments.is_empty() {
            return Some(
                drawer.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(colors.muted)
                        .child("No comments yet. Click + in the diff gutter to add one."),
                ),
            );
        }
        for comment in &self.review.all_comments {
            drawer = drawer.child(Self::render_basket_comment_row(comment, colors, cp, cx));
        }
        Some(drawer)
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<Stateful<Div>> {
        let theme = cx.global::<KovaTheme>().clone();
        let colors = DiffColors::from_theme(&theme);
        let model = &self.model;
        let active = model.active_hunk();
        let end = range.end.min(model.row_count());
        let start = range.start.min(end);
        (start..end)
            .map(|row| {
                let hunk = model.hunk_at_row(row);
                let is_active = hunk.is_some() && hunk == active;
                let comment_count = self.row_comment_count(row);
                let gutter_label = if comment_count > 0 {
                    format!("+{comment_count}")
                } else {
                    "+".to_owned()
                };
                let gutter_color = if comment_count > 0 {
                    colors.focus
                } else {
                    colors.muted
                };
                let gutter_btn = div()
                    .id(("diff-gutter-add", row))
                    .flex_none()
                    .w(px(REVIEW_GUTTER_WIDTH_PX))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(10.5))
                    .text_color(gutter_color)
                    .hover(|s| s.text_color(colors.focus))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.open_comment_for_row(row, cx);
                        cx.stop_propagation();
                    }))
                    .child(gutter_label);
                let can_apply_left = model.source().can_transfer_hunks();
                let can_apply_right = model.source().is_writable();
                let hunk_start_idx = hunk.filter(|&h_idx| {
                    model
                        .diff()
                        .hunks
                        .get(h_idx)
                        .is_some_and(|h| h.side_by_side_start_row == row)
                });
                let content = match model.mode() {
                    DiffViewMode::SideBySide => render_sbs_row(
                        model.diff(),
                        row,
                        can_apply_left,
                        can_apply_right,
                        hunk_start_idx,
                        colors,
                        &self.old_syntax,
                        &self.new_syntax,
                        &theme,
                        cx,
                    ),
                    DiffViewMode::Unified => render_unified_row(
                        model.diff(),
                        row,
                        colors,
                        &self.old_syntax,
                        &self.new_syntax,
                        &theme,
                    ),
                };
                let mut el = div()
                    .id(("diff-row", row))
                    .h(px(DIFF_ROW_HEIGHT_PX))
                    .w_full()
                    .flex()
                    .border_l_2()
                    .border_color(if is_active {
                        colors.focus
                    } else {
                        Hsla::transparent_black()
                    })
                    .child(gutter_btn)
                    .child(div().flex_1().min_w(px(0.0)).h_full().child(content));
                if let Some(idx) = hunk {
                    el = el.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if this.model.select_hunk(idx) {
                            cx.notify();
                        }
                    }));
                }
                el
            })
            .collect()
    }
}

fn line_number(number: Option<usize>, colors: DiffColors) -> Div {
    div()
        .flex_none()
        .w(px(LINE_NUMBER_WIDTH_PX))
        .pr(px(6.0))
        .flex()
        .justify_end()
        .text_color(colors.muted)
        .child(number.map(|n| (n + 1).to_string()).unwrap_or_default())
}

/// Renders `text` split into intraline spans (changed spans get `strong` background).
fn text_with_spans(
    text: &str,
    spans: &[IntralineSpan],
    syntax: &[(Range<usize>, kova_theme::SyntaxTokenKind)],
    strong: Hsla,
    theme: &KovaTheme,
) -> Div {
    div()
        .flex_1()
        .min_w(px(0.0))
        .overflow_hidden()
        .whitespace_nowrap()
        .flex()
        .text_color(hsla_from_rgba(theme.editor().foreground))
        .child(styled_text(
            text,
            syntax,
            spans,
            strong,
            &theme.tokens().syntax,
        ))
}

fn sbs_cell(
    cell: Option<&SideBySideCell>,
    change: Option<LineChangeKind>,
    left: bool,
    colors: DiffColors,
    syntax: &SyntaxLines,
    theme: &KovaTheme,
) -> Div {
    let base = div()
        .flex_1()
        .h_full()
        .min_w(px(0.0))
        .flex()
        .items_center()
        .overflow_hidden();
    let Some(cell) = cell else {
        return base.bg(if change.is_some() {
            colors.filler
        } else {
            colors.background
        });
    };
    let (bg, strong) = match change {
        None => (colors.background, colors.background),
        Some(LineChangeKind::Added) => (colors.added_bg, colors.added_strong),
        Some(LineChangeKind::Deleted) => (colors.removed_bg, colors.removed_strong),
        Some(LineChangeKind::Modified) => {
            if left {
                (colors.removed_bg, colors.removed_strong)
            } else {
                (colors.added_bg, colors.added_strong)
            }
        }
    };
    base.bg(bg).px(px(8.0)).child(text_with_spans(
        &cell.text,
        &cell.intraline,
        syntax.line(cell.line_number),
        strong,
        theme,
    ))
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "renders IntelliJ-style side-by-side diff with central line numbers and >> / << hunk apply buttons"
)]
fn render_sbs_row(
    diff: &FileDiff,
    row: usize,
    can_apply_left: bool,
    can_apply_right: bool,
    hunk_start_idx: Option<usize>,
    colors: DiffColors,
    old_syntax: &SyntaxLines,
    new_syntax: &SyntaxLines,
    theme: &KovaTheme,
    cx: &Context<'_, DiffViewerView>,
) -> Div {
    let Some(r) = diff.side_by_side_rows.get(row) else {
        return div();
    };
    let gutter_bg = match r.change {
        None => colors.background,
        Some(LineChangeKind::Added) => colors.added_bg,
        Some(LineChangeKind::Deleted) => colors.removed_bg,
        Some(LineChangeKind::Modified) => colors.modified_bg,
    };

    let left_num = r
        .left
        .as_ref()
        .map(|c| (c.line_number + 1).to_string())
        .unwrap_or_default();
    let right_num = r
        .right
        .as_ref()
        .map(|c| (c.line_number + 1).to_string())
        .unwrap_or_default();

    let apply_left_fg = hsla_from_rgba(theme.gutter().git_modified);
    let apply_right_fg = hsla_from_rgba(theme.gutter().git_added);

    let revert_slot = if can_apply_left && let Some(hunk_idx) = hunk_start_idx {
        div()
            .id(("diff-sbs-revert", hunk_idx))
            .w(px(20.0))
            .h(px(16.0))
            .rounded(px(3.0))
            .bg(colors.toolbar)
            .border_1()
            .border_color(colors.border)
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(11.0))
            .font_weight(FontWeight::BOLD)
            .text_color(apply_left_fg)
            .hover(move |s| s.border_color(colors.focus).text_color(colors.text))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                this.request_revert_hunk(hunk_idx, cx);
            }))
            .child(crate::dock::project_icons::vector_icon(
                11.0,
                11.0,
                move |ox, oy, window| {
                    crate::dock::project_icons::stroke_segments(
                        window,
                        1.3,
                        apply_left_fg,
                        &[
                            &[(2.2, 2.8), (5.0, 5.5), (2.2, 8.2)],
                            &[(5.8, 2.8), (8.6, 5.5), (5.8, 8.2)],
                        ],
                        ox,
                        oy,
                    );
                },
            ))
            .into_any_element()
    } else {
        div().w(px(20.0)).h_full().flex_none().into_any_element()
    };

    let stage_slot = if can_apply_right && let Some(hunk_idx) = hunk_start_idx {
        div()
            .id(("diff-sbs-stage", hunk_idx))
            .w(px(20.0))
            .h(px(16.0))
            .rounded(px(3.0))
            .bg(colors.toolbar)
            .border_1()
            .border_color(colors.border)
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(11.0))
            .font_weight(FontWeight::BOLD)
            .text_color(apply_right_fg)
            .hover(move |s| s.border_color(colors.focus).text_color(colors.text))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                this.stage_hunk(hunk_idx, cx);
            }))
            .child(crate::dock::project_icons::vector_icon(
                11.0,
                11.0,
                move |ox, oy, window| {
                    crate::dock::project_icons::stroke_segments(
                        window,
                        1.3,
                        apply_right_fg,
                        &[
                            &[(5.2, 2.8), (2.4, 5.5), (5.2, 8.2)],
                            &[(8.8, 2.8), (6.0, 5.5), (8.8, 8.2)],
                        ],
                        ox,
                        oy,
                    );
                },
            ))
            .into_any_element()
    } else {
        div().w(px(20.0)).h_full().flex_none().into_any_element()
    };

    let center_gutter = div()
        .w(px(96.0))
        .h_full()
        .flex_none()
        .bg(gutter_bg)
        .border_l_1()
        .border_r_1()
        .border_color(colors.border)
        .px(px(2.0))
        .flex()
        .items_center()
        .child(revert_slot)
        .child(
            div()
                .w(px(26.0))
                .flex_none()
                .pr(px(4.0))
                .flex()
                .justify_end()
                .text_size(px(10.5))
                .text_color(colors.muted)
                .child(left_num),
        )
        .child(
            div()
                .w(px(26.0))
                .flex_none()
                .pr(px(4.0))
                .flex()
                .justify_end()
                .text_size(px(10.5))
                .text_color(colors.muted)
                .child(right_num),
        )
        .child(stage_slot);

    div()
        .size_full()
        .flex()
        .child(sbs_cell(
            r.left.as_ref(),
            r.change,
            true,
            colors,
            old_syntax,
            theme,
        ))
        .child(center_gutter)
        .child(sbs_cell(
            r.right.as_ref(),
            r.change,
            false,
            colors,
            new_syntax,
            theme,
        ))
}

fn render_unified_row(
    diff: &FileDiff,
    row: usize,
    colors: DiffColors,
    old_syntax: &SyntaxLines,
    new_syntax: &SyntaxLines,
    theme: &KovaTheme,
) -> Div {
    let Some(r) = diff.unified_rows.get(row) else {
        return div();
    };
    let (bg, strong, sign) = match r.kind {
        DiffLineKind::Context => (colors.background, colors.background, " "),
        DiffLineKind::Added => (colors.added_bg, colors.added_strong, "+"),
        DiffLineKind::Removed => (colors.removed_bg, colors.removed_strong, "-"),
    };
    div()
        .size_full()
        .flex()
        .items_center()
        .bg(bg)
        .child(line_number(r.old_line, colors))
        .child(line_number(r.new_line, colors))
        .child(
            div()
                .flex_none()
                .w(px(14.0))
                .text_color(colors.muted)
                .child(sign),
        )
        .child(text_with_spans(
            &r.text,
            &r.intraline,
            syntax_for_unified(r, old_syntax, new_syntax),
            strong,
            theme,
        ))
}

fn syntax_for_unified<'a>(
    row: &UnifiedDiffRow,
    old: &'a SyntaxLines,
    new: &'a SyntaxLines,
) -> &'a [(Range<usize>, kova_theme::SyntaxTokenKind)] {
    if row.kind == DiffLineKind::Removed {
        row.old_line.map_or(&[], |line| old.line(line))
    } else {
        row.new_line.map_or(&[], |line| new.line(line))
    }
}

impl Render for DiffViewerView {
    #[allow(
        clippy::too_many_lines,
        reason = "renders diff toolbar, review banner/composer/basket, side-by-side column headers, and row list"
    )]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let theme = cx.global::<KovaTheme>().clone();
        let colors = DiffColors::from_theme(&theme);
        let cp = ControlPalette::from_theme(&theme);
        let toolbar = self.render_toolbar(colors, &cp, cx);
        let body = if let Some(error) = self.model.error() {
            div()
                .p(px(16.0))
                .text_size(px(12.0))
                .text_color(colors.muted)
                .child(error.to_owned())
                .into_any_element()
        } else if self.model.is_loading() && self.model.row_count() == 0 {
            div()
                .p(px(16.0))
                .text_size(px(12.0))
                .text_color(colors.muted)
                .child("Loading diff…")
                .into_any_element()
        } else if self.model.hunk_count() == 0 && self.model.row_count() == 0 {
            div()
                .p(px(16.0))
                .text_size(px(12.0))
                .text_color(colors.muted)
                .child("Contents are identical.")
                .into_any_element()
        } else {
            uniform_list(
                "diff-rows",
                self.model.row_count(),
                cx.processor(Self::render_rows),
            )
            .track_scroll(self.scroll.clone())
            .flex_1()
            .w_full()
            .into_any_element()
        };
        let mut root = div()
            .id("diff-viewer")
            .key_context(DIFF_VIEWER_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SendBatchReview, _, cx| {
                this.emit_send_batch_review(cx);
            }))
            .on_key_down(cx.listener(Self::handle_key_down))
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .bg(colors.background)
            .font_family("JetBrains Mono")
            .text_size(px(12.0))
            .child(toolbar);
        if let Some(banner) = self.render_review_banner(colors, cx) {
            root = root.child(banner);
        }
        if let Some(composer) = self.render_draft_composer(colors, &cp, cx) {
            root = root.child(composer);
        }
        if let Some(drawer) = self.render_basket_drawer(colors, &cp, cx) {
            root = root.child(drawer);
        }
        if self.model.mode() == DiffViewMode::SideBySide {
            let path_label = self.model.source().path().to_owned();
            let (left_rev, right_rev) = self
                .model
                .source()
                .revisions_label()
                .split_once(" ↔ ")
                .map_or_else(
                    || ("HEAD".to_owned(), "Current version".to_owned()),
                    |(l, r)| {
                        let right = if r == "Working Tree" {
                            "Current version".to_owned()
                        } else {
                            r.to_owned()
                        };
                        (l.to_owned(), right)
                    },
                );
            root = root.child(
                div()
                    .flex_none()
                    .h(px(24.0))
                    .w_full()
                    .bg(colors.toolbar)
                    .border_b_1()
                    .border_color(colors.border)
                    .flex()
                    .items_center()
                    .text_size(px(11.0))
                    .text_color(colors.muted)
                    .child(div().w(px(22.0)).flex_none())
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .px(px(8.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_color(colors.text)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(left_rev),
                            )
                            .child(path_label),
                    )
                    .child(
                        div()
                            .w(px(96.0))
                            .h_full()
                            .flex_none()
                            .border_l_1()
                            .border_r_1()
                            .border_color(colors.border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(9.5))
                            .child("»  #  «"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .px(px(8.0))
                            .text_color(colors.text)
                            .font_weight(FontWeight::MEDIUM)
                            .child(right_rev),
                    ),
            );
        }
        root.child(
            div()
                .flex_1()
                .w_full()
                .min_h(px(0.0))
                .flex()
                .flex_col()
                .child(body),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kova_tools::git::build_file_diff;

    fn local(path: &str) -> DiffSource {
        DiffSource::LocalChanges {
            path: path.to_owned(),
        }
    }

    fn loaded(old: &str, new: &str) -> DiffViewerModel {
        let mut model = DiffViewerModel::new(local("src/a.rs"));
        model.set_diff(build_file_diff(old, new));
        model
    }

    #[test]
    fn navigates_hunks_and_clamps_at_ends() {
        let mut model = loaded("a\nb\nc\nd\ne\nf\ng\n", "a\nB\nc\nd\ne\nF\ng\n");
        assert_eq!(model.hunk_count(), 2);
        assert_eq!(model.active_hunk(), Some(0));
        assert_eq!(model.position_label(), "1 / 2");
        assert!(model.next_hunk());
        assert_eq!(model.position_label(), "2 / 2");
        assert!(!model.next_hunk());
        assert!(model.prev_hunk());
        assert_eq!(model.active_hunk(), Some(0));
        assert!(!model.prev_hunk());
    }

    #[test]
    fn mode_switch_maps_active_hunk_to_layout_rows() {
        let mut model = loaded("a\nb\nc\n", "a\nX\nc\n");
        assert_eq!(model.mode(), DiffViewMode::SideBySide);
        let sbs_rows = model.row_count();
        assert_eq!(
            model.hunk_at_row(model.active_row().unwrap_or(usize::MAX)),
            Some(0)
        );
        model.toggle_mode();
        assert_eq!(model.mode(), DiffViewMode::Unified);
        assert!(
            model.row_count() > sbs_rows,
            "unified shows removed + added rows"
        );
        assert_eq!(
            model.hunk_at_row(model.active_row().unwrap_or(usize::MAX)),
            Some(0)
        );
        assert_eq!(model.active_new_line(), Some(2));
    }

    #[test]
    fn empty_diff_has_no_active_hunk() {
        let mut model = loaded("same\n", "same\n");
        assert_eq!(model.active_hunk(), None);
        assert_eq!(model.position_label(), "0 / 0");
        assert!(!model.next_hunk());
        assert!(!model.can_modify_active_hunk());
    }

    #[test]
    fn reload_keeps_active_hunk_in_range() {
        let mut model = loaded("a\nb\nc\nd\ne\n", "A\nb\nc\nd\nE\n");
        assert!(model.next_hunk());
        assert_eq!(model.active_hunk(), Some(1));
        model.set_diff(build_file_diff("a\nb\n", "A\nb\n"));
        assert_eq!(model.active_hunk(), Some(0));
    }

    #[test]
    fn commit_source_is_read_only_and_labels_revisions() {
        let source = DiffSource::Commit {
            commit_id: "abcdef0123".to_owned(),
            short_id: "abcdef0".to_owned(),
            path: "src/lib.rs".to_owned(),
        };
        assert!(!source.is_writable());
        assert_eq!(source.revisions_label(), "abcdef0^ ↔ abcdef0");
        assert_eq!(source.tab_title(), "lib.rs @ abcdef0");
        assert!(source.tab_key().starts_with(DIFF_TAB_PREFIX));
        let mut model = DiffViewerModel::new(source);
        model.set_diff(build_file_diff("a\n", "b\n"));
        assert!(!model.can_modify_active_hunk());
        assert!(matches!(
            model.source().target(),
            DiffTarget::CommitVsParent { .. }
        ));
    }

    #[test]
    fn local_source_targets_index_vs_worktree() {
        let staged = DiffSource::Staged {
            path: "x/y.txt".to_owned(),
        };
        assert_eq!(staged.target(), DiffTarget::HeadVsIndex);
        assert!(!staged.is_writable());
        assert_ne!(staged.tab_key(), local("x/y.txt").tab_key());
        let source = local("x/y.txt");
        assert_eq!(source.target(), DiffTarget::IndexVsWorktree);
        assert_eq!(source.tab_title(), "y.txt (diff)");
        let model = loaded("a\n", "b\n");
        assert!(model.can_modify_active_hunk());
    }

    #[test]
    fn both_diff_layouts_use_their_own_revision_syntax() {
        use kova_theme::SyntaxTokenKind;

        let old = "return 1;\n";
        let new = "let value = 2;\n";
        let diff = build_file_diff(old, new);
        let old_syntax = prepare(old, "src/lib.rs");
        let new_syntax = prepare(new, "src/lib.rs");
        let removed = diff
            .unified_rows
            .iter()
            .find(|row| row.kind == DiffLineKind::Removed)
            .expect("removed row");
        let added = diff
            .unified_rows
            .iter()
            .find(|row| row.kind == DiffLineKind::Added)
            .expect("added row");
        assert!(
            syntax_for_unified(removed, &old_syntax, &new_syntax)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::KeywordControl)
        );
        assert!(
            syntax_for_unified(added, &old_syntax, &new_syntax)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::Keyword)
        );

        let paired = diff
            .side_by_side_rows
            .iter()
            .find(|row| row.left.is_some() && row.right.is_some())
            .expect("paired row");
        let left = paired.left.as_ref().expect("left cell");
        let right = paired.right.as_ref().expect("right cell");
        assert!(
            old_syntax
                .line(left.line_number)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::KeywordControl)
        );
        assert!(
            new_syntax
                .line(right.line_number)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::Keyword)
        );
    }
}
