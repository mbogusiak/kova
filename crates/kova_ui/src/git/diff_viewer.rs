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
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollStrategy, Stateful,
    StatefulInteractiveElement as _, Styled as _, Task, UniformListScrollHandle, Window, div, px,
    relative, uniform_list,
};
use kova_core::WorktreeId;
use kova_theme::PluginVariant;
use kova_tools::git::{
    DiffLineKind, DiffTarget, FileDiff, GitRepository, IntralineSpan, LineChangeKind,
    SideBySideCell, UnifiedDiffRow,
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
            repo,
            scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            load_epoch: 0,
            task: None,
        };
        view.reload(cx);
        view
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
                        view.model.set_diff(diff);
                        view.old_syntax = old_syntax;
                        view.new_syntax = new_syntax;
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
        let (Some(repo), Some(hunk)) = (self.repo.clone(), self.model.active_hunk()) else {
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
            cx.emit(DiffViewerEvent::RevertRequested {
                path: self.model.source().path().to_owned(),
                hunk,
            });
        }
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

    fn render_toolbar(
        &self,
        colors: DiffColors,
        cp: &ControlPalette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let model = &self.model;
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
            )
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
        if model.source().is_writable() {
            let enabled = model.can_modify_active_hunk();
            let variant = if enabled {
                PluginVariant::Primary
            } else {
                PluginVariant::Muted
            };
            bar = bar
                .child(
                    Button::ghost("Stage Hunk", variant)
                        .render("diff-stage-hunk", cp)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.stage_active_hunk(cx);
                        })),
                )
                .child(
                    Button::ghost("Revert Hunk", variant)
                        .render("diff-revert-hunk", cp)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.request_revert_active_hunk(cx);
                        })),
                );
        }
        bar.child(
            Button::ghost("Open File", PluginVariant::Muted)
                .render("diff-open-file", cp)
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.open_in_editor(cx))),
        )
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
                let content = match model.mode() {
                    DiffViewMode::SideBySide => render_sbs_row(
                        model.diff(),
                        row,
                        colors,
                        &self.old_syntax,
                        &self.new_syntax,
                        &theme,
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
                    .child(content);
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
        .w(relative(0.5))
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
    base.bg(bg)
        .child(line_number(Some(cell.line_number), colors))
        .child(text_with_spans(
            &cell.text,
            &cell.intraline,
            syntax.line(cell.line_number),
            strong,
            theme,
        ))
}

fn render_sbs_row(
    diff: &FileDiff,
    row: usize,
    colors: DiffColors,
    old_syntax: &SyntaxLines,
    new_syntax: &SyntaxLines,
    theme: &KovaTheme,
) -> Div {
    let Some(r) = diff.side_by_side_rows.get(row) else {
        return div();
    };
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
        .child(div().w(px(1.0)).h_full().flex_none().bg(colors.border))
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
        div()
            .id("diff-viewer")
            .key_context(DIFF_VIEWER_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .bg(colors.background)
            .font_family("JetBrains Mono")
            .text_size(px(12.0))
            .child(toolbar)
            .child(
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
