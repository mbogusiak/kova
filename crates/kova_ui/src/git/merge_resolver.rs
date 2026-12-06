//! 3-way *Merge Conflict Resolver* tab (`KOVA-080`): `Yours | Result | Theirs` columns with
//! per-conflict `»` Accept Yours / `«` Accept Theirs / Accept Both, bulk accept, conflict
//! navigation and `Mark Resolved` (write + `git add`).
//!
//! [`MergeResolverModel`] is headless and wraps [`MergeModel`]; [`MergeResolverView`] renders
//! one aligned `uniform_list` (all three columns scroll together).

use std::ops::Range;
use std::sync::Arc;

use gpui::{
    App, ClickEvent, Context, Div, EventEmitter, FocusHandle, Focusable, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollStrategy, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, Task, UniformListScrollHandle, Window,
    div, px, relative, uniform_list,
};
use kova_core::WorktreeId;
use kova_theme::PluginVariant;
use kova_tools::git::{ConflictChoice, GitRepository, MergeModel};

use super::diff_viewer::{DIFF_ROW_HEIGHT_PX, DIFF_VIEWER_KEY_CONTEXT, DiffColors};
use super::syntax::{SyntaxLines, prepare_rows, styled_text};
use crate::controls::{Button, ControlPalette};
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Prefix of virtual tab keys owned by Merge Resolver tabs.
pub const MERGE_TAB_PREFIX: &str = "kova-merge://";

/// Tab key of the resolver for `path`.
#[must_use]
pub fn merge_tab_key(path: &str) -> String {
    merge_tab_key_for_worktree(None, path)
}

/// Tab key of the resolver for `path` scoped to `worktree_id` (`KOVA-098`).
#[must_use]
pub fn merge_tab_key_for_worktree(worktree_id: Option<&WorktreeId>, path: &str) -> String {
    if let Some(id) = worktree_id {
        format!("{MERGE_TAB_PREFIX}wt/{}/{path}", id.as_str())
    } else {
        format!("{MERGE_TAB_PREFIX}{path}")
    }
}

/// One aligned row of the three columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeRow {
    /// `Yours` cell text (`None` = filler).
    pub yours: Option<String>,
    /// `Result` cell text (`None` = filler).
    pub result: Option<String>,
    /// `Theirs` cell text (`None` = filler).
    pub theirs: Option<String>,
    /// Owning conflict id.
    pub hunk: Option<usize>,
    /// Whether this is the first row of its conflict (hosts the accept buttons).
    pub first_of_hunk: bool,
}

/// Headless state of one Merge Resolver tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResolverModel {
    path: String,
    merge: MergeModel,
    rows: Vec<MergeRow>,
    hunk_starts: Vec<usize>,
    active: Option<usize>,
    confirm_unresolved: bool,
}

impl MergeResolverModel {
    /// Wraps `merge` for the repository-relative `path`.
    #[must_use]
    pub fn new(path: impl Into<String>, merge: MergeModel) -> Self {
        let mut model = Self {
            path: path.into(),
            merge,
            rows: Vec::new(),
            hunk_starts: Vec::new(),
            active: None,
            confirm_unresolved: false,
        };
        model.rebuild_rows();
        model.active = (!model.merge.hunks().is_empty()).then_some(0);
        model
    }

    /// Repository-relative path.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Wrapped merge state.
    #[must_use]
    pub const fn merge(&self) -> &MergeModel {
        &self.merge
    }

    /// Aligned rows.
    #[must_use]
    pub fn rows(&self) -> &[MergeRow] {
        &self.rows
    }

    /// Number of conflicts.
    #[must_use]
    pub fn conflict_count(&self) -> usize {
        self.merge.hunks().len()
    }

    /// Number of unresolved conflicts.
    #[must_use]
    pub fn unresolved_count(&self) -> usize {
        self.merge.unresolved_count()
    }

    /// Active conflict id.
    #[must_use]
    pub const fn active(&self) -> Option<usize> {
        self.active
    }

    /// First row of conflict `id`.
    #[must_use]
    pub fn conflict_row(&self, id: usize) -> Option<usize> {
        self.hunk_starts.get(id).copied()
    }

    /// Row range of conflict `id`.
    #[must_use]
    pub fn conflict_rows(&self, id: usize) -> Option<Range<usize>> {
        let start = self.conflict_row(id)?;
        let len = self.rows[start..]
            .iter()
            .take_while(|row| row.hunk == Some(id))
            .count();
        Some(start..start + len)
    }

    /// Status banner text, e.g. `2 of 3 conflicts unresolved`.
    #[must_use]
    pub fn status_label(&self) -> String {
        let total = self.conflict_count();
        let open = self.unresolved_count();
        if total == 0 {
            "No conflicts".to_owned()
        } else if open == 0 {
            format!("All {total} conflicts resolved")
        } else {
            format!("{open} of {total} conflicts unresolved")
        }
    }

    /// Selects the next conflict; returns `false` at the last one.
    pub fn next_conflict(&mut self) -> bool {
        let count = self.conflict_count();
        let next = match self.active {
            None if count > 0 => 0,
            Some(id) if id + 1 < count => id + 1,
            _ => return false,
        };
        self.active = Some(next);
        true
    }

    /// Selects the previous conflict; returns `false` at the first one.
    pub fn prev_conflict(&mut self) -> bool {
        let count = self.conflict_count();
        let prev = match self.active {
            None if count > 0 => count - 1,
            Some(id) if id > 0 => id - 1,
            _ => return false,
        };
        self.active = Some(prev);
        true
    }

    /// Selects conflict `id`.
    pub fn select(&mut self, id: usize) -> bool {
        if id < self.conflict_count() {
            self.active = Some(id);
            true
        } else {
            false
        }
    }

    fn after_change(&mut self, changed: bool) -> bool {
        if changed {
            self.confirm_unresolved = false;
            self.rebuild_rows();
        }
        changed
    }

    /// Accepts the `Yours` side of conflict `id`.
    pub fn accept_yours(&mut self, id: usize) -> bool {
        let changed = self.merge.accept_yours(id);
        self.after_change(changed)
    }

    /// Accepts the `Theirs` side of conflict `id`.
    pub fn accept_theirs(&mut self, id: usize) -> bool {
        let changed = self.merge.accept_theirs(id);
        self.after_change(changed)
    }

    /// Accepts `Yours` followed by `Theirs` for conflict `id`.
    pub fn accept_both(&mut self, id: usize) -> bool {
        let changed = self.merge.accept_both(id);
        self.after_change(changed)
    }

    /// Applies `choice` to every unresolved conflict.
    pub fn accept_all(&mut self, choice: ConflictChoice) {
        self.merge.accept_all(choice);
        self.after_change(true);
    }

    /// Final merged text.
    #[must_use]
    pub fn result_text(&self) -> String {
        self.merge.build_result()
    }

    /// Handles a `Mark Resolved` click: returns `true` when the file should be written now.
    ///
    /// With unresolved conflicts left the first click only arms a confirmation
    /// ([`Self::needs_confirmation`]); the second click confirms.
    pub fn request_mark_resolved(&mut self) -> bool {
        if self.unresolved_count() == 0 || self.confirm_unresolved {
            self.confirm_unresolved = false;
            true
        } else {
            self.confirm_unresolved = true;
            false
        }
    }

    /// Whether `Mark Resolved` is waiting for a confirming second click.
    #[must_use]
    pub const fn needs_confirmation(&self) -> bool {
        self.confirm_unresolved
    }

    fn rebuild_rows(&mut self) {
        let mut rows = Vec::new();
        let mut hunk_starts = vec![0; self.merge.hunks().len()];
        let result = self.merge.result_lines();
        let mut idx = 0;
        while idx < result.len() {
            let line = &result[idx];
            let Some(id) = line.hunk_id else {
                rows.push(MergeRow {
                    yours: Some(line.text.clone()),
                    result: Some(line.text.clone()),
                    theirs: Some(line.text.clone()),
                    hunk: None,
                    first_of_hunk: false,
                });
                idx += 1;
                continue;
            };
            let mut result_cells = Vec::new();
            while idx < result.len() && result[idx].hunk_id == Some(id) {
                result_cells.push(result[idx].text.clone());
                idx += 1;
            }
            let Some(hunk) = self.merge.hunk(id) else {
                continue;
            };
            if hunk.choice == ConflictChoice::Unresolved {
                // The result still holds raw markers; show it empty until resolved.
                result_cells.clear();
            }
            let yours: Vec<&str> = hunk.yours.lines().collect();
            let theirs: Vec<&str> = hunk.theirs.lines().collect();
            let height = yours.len().max(theirs.len()).max(result_cells.len()).max(1);
            if let Some(slot) = hunk_starts.get_mut(id) {
                *slot = rows.len();
            }
            for row in 0..height {
                rows.push(MergeRow {
                    yours: yours.get(row).map(|s| (*s).to_owned()),
                    result: result_cells.get(row).cloned(),
                    theirs: theirs.get(row).map(|s| (*s).to_owned()),
                    hunk: Some(id),
                    first_of_hunk: row == 0,
                });
            }
        }
        self.rows = rows;
        self.hunk_starts = hunk_starts;
    }
}

/// Events emitted by [`MergeResolverView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeResolverEvent {
    /// `path` was written and staged.
    ConflictResolved(String),
    /// Open `path` in the plain editor.
    OpenInEditor(String),
}

/// Cached syntax of the three aligned merge columns.
#[derive(Debug, Clone, Default)]
struct MergeSyntax {
    yours: SyntaxLines,
    result: SyntaxLines,
    theirs: SyntaxLines,
}

impl MergeSyntax {
    fn prepare(model: &MergeResolverModel) -> Self {
        Self::prepare_rows(model.rows(), model.path())
    }

    fn prepare_rows(rows: &[MergeRow], path: &str) -> Self {
        Self {
            yours: prepare_rows(
                &rows.iter().map(|row| row.yours.clone()).collect::<Vec<_>>(),
                path,
            ),
            result: prepare_rows(
                &rows
                    .iter()
                    .map(|row| row.result.clone())
                    .collect::<Vec<_>>(),
                path,
            ),
            theirs: prepare_rows(
                &rows
                    .iter()
                    .map(|row| row.theirs.clone())
                    .collect::<Vec<_>>(),
                path,
            ),
        }
    }
}

/// GPUI view of one Merge Resolver tab.
pub struct MergeResolverView {
    model: Option<MergeResolverModel>,
    syntax: MergeSyntax,
    syntax_epoch: u64,
    syntax_task: Option<Task<()>>,
    path: String,
    repo: Option<Arc<GitRepository>>,
    error: Option<String>,
    scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
    task: Option<Task<()>>,
}

impl std::fmt::Debug for MergeResolverView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeResolverView")
            .field("path", &self.path)
            .field("model", &self.model)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<MergeResolverEvent> for MergeResolverView {}

impl Focusable for MergeResolverView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MergeResolverView {
    /// Creates the view and loads the conflict stages of `path` in the background.
    pub fn new(
        repo: Option<Arc<GitRepository>>,
        path: impl Into<String>,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let mut view = Self {
            model: None,
            syntax: MergeSyntax::default(),
            syntax_epoch: 0,
            syntax_task: None,
            path: path.into(),
            repo,
            error: None,
            scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            task: None,
        };
        view.reload(cx);
        view
    }

    /// Headless model once loaded.
    #[must_use]
    pub const fn model(&self) -> Option<&MergeResolverModel> {
        self.model.as_ref()
    }

    /// The view's focus handle.
    #[must_use]
    pub const fn focus_handle_ref(&self) -> &FocusHandle {
        &self.focus_handle
    }

    /// Reloads conflict stages from the repository.
    pub fn reload(&mut self, cx: &mut Context<'_, Self>) {
        let Some(repo) = self.repo.clone() else {
            self.error = Some("No Git repository".to_owned());
            cx.notify();
            return;
        };
        self.syntax_epoch = self.syntax_epoch.wrapping_add(1);
        let epoch = self.syntax_epoch;
        let path = self.path.clone();
        let job = cx.background_executor().spawn(async move {
            repo.conflict_stages(&path).map(|stages| {
                let model = MergeResolverModel::new(path.clone(), MergeModel::from_stages(&stages));
                let syntax = MergeSyntax::prepare(&model);
                (model, syntax)
            })
        });
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ignored = this.update(cx, |view, cx| {
                if view.syntax_epoch != epoch {
                    return;
                }
                match result {
                    Ok((model, syntax)) => {
                        view.model = Some(model);
                        view.syntax = syntax;
                        view.error = None;
                    }
                    Err(err) => view.error = Some(err.to_string()),
                }
                cx.notify();
            });
        }));
    }

    fn update_model(
        &mut self,
        cx: &mut Context<'_, Self>,
        f: impl FnOnce(&mut MergeResolverModel) -> bool,
    ) {
        if let Some(model) = self.model.as_mut() {
            let before = model.rows().to_vec();
            if !f(model) {
                return;
            }
            let rows_changed = before != model.rows();
            if let Some(row) = model.active().and_then(|id| model.conflict_row(id)) {
                self.scroll.scroll_to_item(row, ScrollStrategy::Center);
            }
            if rows_changed {
                self.refresh_syntax(cx);
            }
            cx.notify();
        }
    }

    fn refresh_syntax(&mut self, cx: &mut Context<'_, Self>) {
        let Some(model) = self.model.as_ref() else {
            return;
        };
        self.syntax_epoch = self.syntax_epoch.wrapping_add(1);
        let epoch = self.syntax_epoch;
        let rows = model.rows().to_vec();
        let path = self.path.clone();
        self.syntax = MergeSyntax::default();
        let job = cx
            .background_executor()
            .spawn(async move { MergeSyntax::prepare_rows(&rows, &path) });
        self.syntax_task = Some(cx.spawn(async move |this, cx| {
            let syntax = job.await;
            let _ignored = this.update(cx, |view, cx| {
                if view.syntax_epoch == epoch {
                    view.syntax = syntax;
                    cx.notify();
                }
            });
        }));
    }

    /// Jumps to the next conflict (`F7`).
    pub fn next_conflict(&mut self, cx: &mut Context<'_, Self>) {
        self.update_model(cx, MergeResolverModel::next_conflict);
    }

    /// Jumps to the previous conflict (`Shift+F7`).
    pub fn prev_conflict(&mut self, cx: &mut Context<'_, Self>) {
        self.update_model(cx, MergeResolverModel::prev_conflict);
    }

    /// Writes the result and stages the file (after confirmation when conflicts remain).
    pub fn mark_resolved(&mut self, cx: &mut Context<'_, Self>) {
        let Some(model) = self.model.as_mut() else {
            return;
        };
        if !model.request_mark_resolved() {
            cx.notify();
            return;
        }
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let text = model.result_text();
        let path = self.path.clone();
        let job_path = path.clone();
        let job = cx
            .background_executor()
            .spawn(async move { repo.mark_resolved(&job_path, &text) });
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ignored = this.update(cx, |view, cx| {
                match result {
                    Ok(()) => cx.emit(MergeResolverEvent::ConflictResolved(path)),
                    Err(err) => view.error = Some(err.to_string()),
                }
                cx.notify();
            });
        }));
    }

    fn render_header(
        &self,
        colors: DiffColors,
        cp: &ControlPalette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let (status, unresolved, confirm) = self.model.as_ref().map_or_else(
            || ("Loading…".to_owned(), 0, false),
            |m| {
                (
                    m.status_label(),
                    m.unresolved_count(),
                    m.needs_confirmation(),
                )
            },
        );
        let mark_label = if confirm {
            format!("Mark Resolved ({unresolved} unresolved) — confirm")
        } else {
            "Mark Resolved".to_owned()
        };
        let mark_variant = if unresolved == 0 || confirm {
            PluginVariant::Primary
        } else {
            PluginVariant::Muted
        };
        div()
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
                    .child(self.path.clone()),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(if unresolved > 0 {
                        colors.removed_strong
                    } else {
                        colors.muted
                    })
                    .child(status),
            )
            .child(div().flex_1())
            .child(
                Button::ghost("↑", PluginVariant::Muted)
                    .render("merge-prev", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.prev_conflict(cx))),
            )
            .child(
                Button::ghost("↓", PluginVariant::Muted)
                    .render("merge-next", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.next_conflict(cx))),
            )
            .child(
                Button::ghost("Accept All Yours", PluginVariant::Muted)
                    .render("merge-all-yours", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.update_model(cx, |m| {
                            m.accept_all(ConflictChoice::Yours);
                            true
                        });
                    })),
            )
            .child(
                Button::ghost("Accept All Theirs", PluginVariant::Muted)
                    .render("merge-all-theirs", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.update_model(cx, |m| {
                            m.accept_all(ConflictChoice::Theirs);
                            true
                        });
                    })),
            )
            .child(
                Button::ghost("Open File", PluginVariant::Muted)
                    .render("merge-open-file", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        cx.emit(MergeResolverEvent::OpenInEditor(this.path.clone()));
                    })),
            )
            .child(
                Button::new(SharedString::from(mark_label), mark_variant)
                    .render("merge-mark-resolved", cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.mark_resolved(cx))),
            )
    }

    fn column_headers(&self, colors: DiffColors) -> Div {
        let labels = self
            .model
            .as_ref()
            .and_then(|m| m.merge().hunks().first())
            .map_or_else(
                || ("Yours".to_owned(), "Theirs".to_owned()),
                |h| {
                    (
                        format!("Yours ({})", h.yours_label),
                        format!("Theirs ({})", h.theirs_label),
                    )
                },
            );
        let cell = |label: String| {
            div()
                .w(relative(1.0 / 3.0))
                .px(px(8.0))
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.muted)
                .child(label)
        };
        div()
            .flex_none()
            .h(px(22.0))
            .w_full()
            .flex()
            .items_center()
            .border_b_1()
            .border_color(colors.border)
            .child(cell(labels.0))
            .child(cell("Result".to_owned()))
            .child(cell(labels.1))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "row assembly includes three styled cells and conflict action callbacks"
    )]
    fn render_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<Stateful<Div>> {
        let theme = cx.global::<KovaTheme>().clone();
        let colors = DiffColors::from_theme(&theme);
        let Some(model) = self.model.as_ref() else {
            return Vec::new();
        };
        let rows = model.rows();
        let end = range.end.min(rows.len());
        let start = range.start.min(end);
        let active = model.active();
        (start..end)
            .map(|idx| {
                let row = &rows[idx];
                let choice = row
                    .hunk
                    .and_then(|id| model.merge().hunk(id))
                    .map(|h| h.choice);
                let unresolved = choice == Some(ConflictChoice::Unresolved);
                let (side_bg, result_bg) = match choice {
                    None => (colors.background, colors.background),
                    Some(ConflictChoice::Unresolved) => (colors.removed_bg, colors.filler),
                    Some(_) => (colors.modified_bg, colors.added_bg),
                };
                let is_active = row.hunk.is_some() && row.hunk == active;
                let hunk = row.hunk;
                let actions = row.first_of_hunk && unresolved;
                let cell =
                    |text: Option<&String>, bg: Hsla, button: Option<Stateful<Div>>, syntax| {
                        merge_cell(
                            text,
                            if text.is_some() || hunk.is_none() {
                                bg
                            } else {
                                colors.filler
                            },
                            button,
                            colors,
                            syntax,
                            &theme,
                        )
                    };
                let action = |label: &'static str, id: &'static str, kind: ConflictChoice| {
                    let conflict = hunk.unwrap_or_default();
                    div()
                        .id((id, idx))
                        .flex_none()
                        .px(px(4.0))
                        .rounded(px(3.0))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.focus)
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.modified_bg))
                        .child(label)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.update_model(cx, |m| {
                                m.select(conflict);
                                match kind {
                                    ConflictChoice::Yours => m.accept_yours(conflict),
                                    ConflictChoice::Theirs => m.accept_theirs(conflict),
                                    _ => m.accept_both(conflict),
                                }
                            });
                        }))
                };
                let (yours_btn, both_btn, theirs_btn) = if actions {
                    (
                        Some(action("»", "merge-accept-yours", ConflictChoice::Yours)),
                        Some(action("Both", "merge-accept-both", ConflictChoice::Both)),
                        Some(action("«", "merge-accept-theirs", ConflictChoice::Theirs)),
                    )
                } else {
                    (None, None, None)
                };
                let mut el = div()
                    .id(("merge-row", idx))
                    .h(px(DIFF_ROW_HEIGHT_PX))
                    .w_full()
                    .flex()
                    .border_l_2()
                    .border_color(if is_active {
                        colors.focus
                    } else {
                        Hsla::transparent_black()
                    })
                    .child(cell(
                        row.yours.as_ref(),
                        side_bg,
                        yours_btn,
                        self.syntax.yours.line(idx),
                    ))
                    .child(cell(
                        row.result.as_ref(),
                        result_bg,
                        both_btn,
                        self.syntax.result.line(idx),
                    ))
                    .child(cell(
                        row.theirs.as_ref(),
                        side_bg,
                        theirs_btn,
                        self.syntax.theirs.line(idx),
                    ));
                if let Some(id) = hunk {
                    el = el.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.update_model(cx, |m| m.select(id));
                    }));
                }
                el
            })
            .collect()
    }
}

fn merge_cell(
    text: Option<&String>,
    bg: Hsla,
    button: Option<Stateful<Div>>,
    colors: DiffColors,
    syntax: &[(Range<usize>, kova_theme::SyntaxTokenKind)],
    theme: &KovaTheme,
) -> Div {
    let mut el = div()
        .w(relative(1.0 / 3.0))
        .h_full()
        .min_w(px(0.0))
        .px(px(6.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .overflow_hidden()
        .whitespace_nowrap()
        .text_color(hsla_from_rgba(theme.editor().foreground))
        .bg(bg);
    if let Some(button) = button {
        el = el.child(button);
    }
    el.child(
        div()
            .flex_1()
            .min_w(px(0.0))
            .overflow_hidden()
            .child(styled_text(
                text.map_or("", String::as_str),
                syntax,
                &[],
                colors.background,
                &theme.tokens().syntax,
            )),
    )
}

impl Render for MergeResolverView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let theme = cx.global::<KovaTheme>().clone();
        let colors = DiffColors::from_theme(&theme);
        let cp = ControlPalette::from_theme(&theme);
        let header = self.render_header(colors, &cp, cx);
        let row_count = self.model.as_ref().map_or(0, |m| m.rows().len());
        let body = if let Some(error) = &self.error {
            div()
                .p(px(16.0))
                .text_color(colors.muted)
                .child(error.clone())
                .into_any_element()
        } else if self.model.is_none() {
            div()
                .p(px(16.0))
                .text_color(colors.muted)
                .child("Loading conflicts…")
                .into_any_element()
        } else {
            uniform_list("merge-rows", row_count, cx.processor(Self::render_rows))
                .track_scroll(self.scroll.clone())
                .flex_1()
                .w_full()
                .into_any_element()
        };
        div()
            .id("merge-resolver")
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
            .child(header)
            .child(self.column_headers(colors))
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

    const CONFLICTED: &str = "head\n<<<<<<< HEAD\nours 1\nours 2\n=======\ntheirs 1\n>>>>>>> feature\nmiddle\n<<<<<<< HEAD\nA\n=======\nB\n>>>>>>> feature\ntail\n";

    fn model() -> MergeResolverModel {
        MergeResolverModel::new("src/a.txt", MergeModel::from_worktree(CONFLICTED))
    }

    #[test]
    fn aligns_rows_and_tracks_unresolved_conflicts() {
        let m = model();
        assert_eq!(m.conflict_count(), 2);
        assert_eq!(m.unresolved_count(), 2);
        assert_eq!(m.status_label(), "2 of 2 conflicts unresolved");
        assert_eq!(
            m.conflict_rows(0),
            Some(1..3),
            "two yours lines vs one theirs line"
        );
        let first = &m.rows()[1];
        assert!(first.first_of_hunk);
        assert_eq!(first.yours.as_deref(), Some("ours 1"));
        assert_eq!(first.theirs.as_deref(), Some("theirs 1"));
        assert_eq!(first.result, None, "unresolved result stays empty");
        assert_eq!(m.rows()[2].theirs, None, "filler under the shorter side");
        assert_eq!(m.rows()[0].result.as_deref(), Some("head"));
    }

    #[test]
    fn accept_yours_theirs_both_build_result() {
        let mut m = model();
        assert!(m.accept_yours(0));
        assert_eq!(m.unresolved_count(), 1);
        assert_eq!(m.rows()[1].result.as_deref(), Some("ours 1"));
        assert!(m.accept_both(1));
        assert_eq!(m.unresolved_count(), 0);
        assert_eq!(m.status_label(), "All 2 conflicts resolved");
        assert_eq!(
            m.result_text(),
            "head\nours 1\nours 2\nmiddle\nA\nB\ntail\n"
        );
        assert!(m.accept_theirs(0));
        assert_eq!(m.result_text(), "head\ntheirs 1\nmiddle\nA\nB\ntail\n");
    }

    #[test]
    fn accept_all_resolves_everything() {
        let mut m = model();
        m.accept_all(ConflictChoice::Theirs);
        assert_eq!(m.unresolved_count(), 0);
        assert_eq!(m.result_text(), "head\ntheirs 1\nmiddle\nB\ntail\n");
    }

    #[test]
    fn mark_resolved_requires_confirmation_while_unresolved() {
        let mut m = model();
        assert!(!m.request_mark_resolved());
        assert!(m.needs_confirmation());
        assert!(m.request_mark_resolved(), "second click confirms");
        assert!(!m.needs_confirmation());
        assert!(!m.request_mark_resolved());
        m.accept_yours(0);
        assert!(
            !m.needs_confirmation(),
            "a resolution resets the confirmation"
        );
        m.accept_yours(1);
        assert!(m.request_mark_resolved());
    }

    #[test]
    fn navigates_conflicts() {
        let mut m = model();
        assert_eq!(m.active(), Some(0));
        assert!(m.next_conflict());
        assert_eq!(m.active(), Some(1));
        assert!(!m.next_conflict());
        assert!(m.prev_conflict());
        assert!(!m.prev_conflict());
        assert!(m.select(1));
        assert!(!m.select(9));
        assert_eq!(merge_tab_key("a/b"), "kova-merge://a/b");
    }

    #[test]
    fn syntax_tracks_all_three_columns_after_accepting_conflict() {
        use kova_theme::SyntaxTokenKind;

        let text = "class A {\nint f() {\n<<<<<<< HEAD\nreturn 1;\n=======\nreturn 2;\n>>>>>>> branch\n}\n}\n";
        let mut model = MergeResolverModel::new("A.java", MergeModel::from_worktree(text));
        let before = MergeSyntax::prepare(&model);
        let conflict_row = model.conflict_row(0).unwrap_or_default();
        assert!(
            before
                .yours
                .line(conflict_row)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::KeywordControl)
        );
        assert!(
            before
                .theirs
                .line(conflict_row)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::KeywordControl)
        );
        assert_eq!(before.result.line(conflict_row), []);

        assert!(model.accept_yours(0));
        let after = MergeSyntax::prepare(&model);
        assert!(
            after
                .result
                .line(conflict_row)
                .iter()
                .any(|(_, kind)| *kind == SyntaxTokenKind::KeywordControl)
        );
    }
}
