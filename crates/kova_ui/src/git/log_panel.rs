//! *Git Log* panel (`KOVA-080`) shown under the `Log` tab of the left *Commit* dock: commit
//! history from `HEAD`, the files changed by the selected commit, and a click on a file opens
//! its historical diff in a Diff Viewer tab.

use std::ops::Range;
use std::sync::Arc;

use gpui::{
    ClickEvent, Context, Div, EventEmitter, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Task, UniformListScrollHandle, Window, div, px, uniform_list,
};
use kova_core::WorktreeId;
use kova_tools::git::{ChangeKind, CommitFileChange, CommitLogEntry, GitRepository};

use crate::theme::{KovaTheme, hsla_from_rgba};

/// Commits fetched per page.
pub const LOG_PAGE_SIZE: usize = 200;

/// Height of one commit row.
const LOG_ROW_HEIGHT_PX: f32 = 22.0;

/// Headless Git Log state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitLogModel {
    worktree_id: Option<WorktreeId>,
    repo_epoch: u64,
    entries: Vec<CommitLogEntry>,
    selected: Option<usize>,
    files: Vec<CommitFileChange>,
    has_more: bool,
    loading: bool,
    error: Option<String>,
}

impl GitLogModel {
    /// Empty model.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the worktree id this log model is currently bound to.
    #[must_use]
    pub const fn worktree_id(&self) -> Option<&WorktreeId> {
        self.worktree_id.as_ref()
    }

    /// Returns the monotonic repository epoch guarding async log/file loads.
    #[must_use]
    pub const fn repo_epoch(&self) -> u64 {
        self.repo_epoch
    }

    /// Resets all log entries, selected commit, changed files, and errors for `worktree_id`,
    /// bumping `repo_epoch` so stale async results from the previous repo are rejected.
    pub fn reset_for_worktree(&mut self, worktree_id: Option<WorktreeId>) -> u64 {
        self.worktree_id = worktree_id;
        self.repo_epoch = self.repo_epoch.wrapping_add(1);
        self.entries.clear();
        self.selected = None;
        self.files.clear();
        self.has_more = false;
        self.loading = false;
        self.error = None;
        self.repo_epoch
    }

    /// Applies a page of commits only when `(worktree_id, repo_epoch)` matches the active context.
    /// Returns `false` when stale and ignored.
    pub fn apply_page_for(
        &mut self,
        worktree_id: Option<&WorktreeId>,
        repo_epoch: u64,
        offset: usize,
        page: Vec<CommitLogEntry>,
        page_size: usize,
    ) -> bool {
        if self.worktree_id.as_ref() != worktree_id || self.repo_epoch != repo_epoch {
            return false;
        }
        self.apply_page(offset, page, page_size);
        true
    }

    /// Applies commit changed files only when `(worktree_id, repo_epoch)` matches the active
    /// context. Returns `false` when stale and ignored.
    pub fn set_files_for(
        &mut self,
        worktree_id: Option<&WorktreeId>,
        repo_epoch: u64,
        commit_id: &str,
        files: Vec<CommitFileChange>,
    ) -> bool {
        if self.worktree_id.as_ref() != worktree_id || self.repo_epoch != repo_epoch {
            return false;
        }
        self.set_files(commit_id, files);
        true
    }

    /// Loaded commits.
    #[must_use]
    pub fn entries(&self) -> &[CommitLogEntry] {
        &self.entries
    }

    /// Selected commit index.
    #[must_use]
    pub const fn selected_index(&self) -> Option<usize> {
        self.selected
    }

    /// Selected commit.
    #[must_use]
    pub fn selected(&self) -> Option<&CommitLogEntry> {
        self.entries.get(self.selected?)
    }

    /// Files changed by the selected commit.
    #[must_use]
    pub fn files(&self) -> &[CommitFileChange] {
        &self.files
    }

    /// Whether another page may exist.
    #[must_use]
    pub const fn has_more(&self) -> bool {
        self.has_more
    }

    /// Whether a load is in flight.
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.loading
    }

    /// Last error.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Marks a load as started.
    pub fn begin_load(&mut self) {
        self.loading = true;
    }

    /// Replaces (`offset == 0`) or extends the history with `page`.
    pub fn apply_page(&mut self, offset: usize, page: Vec<CommitLogEntry>, page_size: usize) {
        self.loading = false;
        self.error = None;
        self.has_more = page.len() >= page_size;
        if offset == 0 {
            let previous = self.selected().map(|e| e.id.clone());
            self.entries = page;
            self.selected = previous
                .and_then(|id| self.entries.iter().position(|e| e.id == id))
                .or_else(|| (!self.entries.is_empty()).then_some(0));
            if self.selected.is_none() {
                self.files.clear();
            }
        } else {
            self.entries.extend(page);
        }
    }

    /// Records an error.
    pub fn set_error(&mut self, error: impl Into<String>) {
        self.loading = false;
        self.error = Some(error.into());
    }

    /// Selects commit `idx`; returns `true` when the selection changed.
    pub fn select(&mut self, idx: usize) -> bool {
        if idx >= self.entries.len() || self.selected == Some(idx) {
            return false;
        }
        self.selected = Some(idx);
        self.files.clear();
        true
    }

    /// Installs the changed files of `commit_id` when it is still selected.
    pub fn set_files(&mut self, commit_id: &str, files: Vec<CommitFileChange>) {
        if self.selected().is_some_and(|e| e.id == commit_id) {
            self.files = files;
        }
    }
}

/// Events emitted by [`GitLogPanel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitLogEvent {
    /// Open the diff of `path` in `commit_id` against its parent.
    OpenCommitDiff {
        /// Full commit id.
        commit_id: String,
        /// Abbreviated commit id.
        short_id: String,
        /// Repository-relative path.
        path: String,
    },
}

/// GPUI Git Log panel.
pub struct GitLogPanel {
    model: GitLogModel,
    repo: Option<Arc<GitRepository>>,
    filter_path: Option<String>,
    filter_selection: Option<String>,
    scroll: UniformListScrollHandle,
    epoch: u64,
    load_task: Option<Task<()>>,
    files_task: Option<Task<()>>,
}

impl std::fmt::Debug for GitLogPanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitLogPanel")
            .field("model", &self.model)
            .field("has_repo", &self.repo.is_some())
            .finish_non_exhaustive()
    }
}

impl EventEmitter<GitLogEvent> for GitLogPanel {}

impl GitLogPanel {
    /// Creates an empty panel.
    #[must_use]
    pub fn new(_cx: &mut Context<'_, Self>) -> Self {
        Self {
            model: GitLogModel::new(),
            repo: None,
            filter_path: None,
            filter_selection: None,
            scroll: UniformListScrollHandle::new(),
            epoch: 0,
            load_task: None,
            files_task: None,
        }
    }

    /// Headless model.
    #[must_use]
    pub const fn model(&self) -> &GitLogModel {
        &self.model
    }

    /// Attaches (or detaches) the repository for the current worktree and reloads.
    pub fn attach_repo(&mut self, repo: Option<Arc<GitRepository>>, cx: &mut Context<'_, Self>) {
        let worktree_id = self.model.worktree_id().cloned();
        self.attach_repo_for_worktree(worktree_id, repo, cx);
    }

    /// Switches the Git Log panel to `worktree_id` + `repo`, cancelling in-flight tasks and
    /// clearing path filters and cached history so nothing leaks between repositories.
    pub fn attach_repo_for_worktree(
        &mut self,
        worktree_id: Option<WorktreeId>,
        repo: Option<Arc<GitRepository>>,
        cx: &mut Context<'_, Self>,
    ) {
        self.load_task = None;
        self.files_task = None;
        self.filter_path = None;
        self.filter_selection = None;
        self.repo = repo;
        self.model.reset_for_worktree(worktree_id);
        self.refresh(cx);
    }

    /// Filters the Log tab to a file and optional selected text, then reloads it.
    pub fn set_path_filter(
        &mut self,
        path: Option<String>,
        selection: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        self.load_task = None;
        self.files_task = None;
        self.filter_path = path;
        self.filter_selection = selection;
        let worktree_id = self.model.worktree_id().cloned();
        self.model.reset_for_worktree(worktree_id);
        self.refresh(cx);
    }

    /// Reloads the first page of history.
    pub fn refresh(&mut self, cx: &mut Context<'_, Self>) {
        self.load_page(0, cx);
    }

    fn load_page(&mut self, offset: usize, cx: &mut Context<'_, Self>) {
        let Some(repo) = self.repo.clone() else {
            cx.notify();
            return;
        };
        self.model.begin_load();
        self.epoch = self.epoch.wrapping_add(1);
        let epoch = self.epoch;
        let expected_worktree = self.model.worktree_id().cloned();
        let expected_repo_epoch = self.model.repo_epoch();
        let filter_path = self.filter_path.clone();
        let filter_selection = self.filter_selection.clone();
        let job = cx.background_executor().spawn(async move {
            if let Some(path) = filter_path {
                repo.commit_log_for_path(&path, filter_selection.as_deref(), LOG_PAGE_SIZE, offset)
            } else {
                repo.commit_log(LOG_PAGE_SIZE, offset)
            }
        });
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ignored = this.update(cx, |panel, cx| {
                if panel.epoch != epoch
                    || panel.model.worktree_id() != expected_worktree.as_ref()
                    || panel.model.repo_epoch() != expected_repo_epoch
                {
                    return;
                }
                match result {
                    Ok(page) => {
                        if panel.model.apply_page_for(
                            expected_worktree.as_ref(),
                            expected_repo_epoch,
                            offset,
                            page,
                            LOG_PAGE_SIZE,
                        ) && offset == 0
                            && panel.model.files().is_empty()
                        {
                            panel.load_files(cx);
                        }
                    }
                    Err(err) => panel.model.set_error(err.to_string()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn load_files(&mut self, cx: &mut Context<'_, Self>) {
        let (Some(repo), Some(commit_id)) = (
            self.repo.clone(),
            self.model.selected().map(|e| e.id.clone()),
        ) else {
            return;
        };
        let expected_worktree = self.model.worktree_id().cloned();
        let expected_repo_epoch = self.model.repo_epoch();
        let job_id = commit_id.clone();
        let job = cx
            .background_executor()
            .spawn(async move { repo.commit_files(&job_id) });
        self.files_task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ignored = this.update(cx, |panel, cx| {
                if panel.model.worktree_id() != expected_worktree.as_ref()
                    || panel.model.repo_epoch() != expected_repo_epoch
                {
                    return;
                }
                match result {
                    Ok(files) => {
                        let _applied = panel.model.set_files_for(
                            expected_worktree.as_ref(),
                            expected_repo_epoch,
                            &commit_id,
                            files,
                        );
                    }
                    Err(err) => panel.model.set_error(err.to_string()),
                }
                cx.notify();
            });
        }));
    }

    fn select(&mut self, idx: usize, cx: &mut Context<'_, Self>) {
        if self.model.select(idx) {
            self.load_files(cx);
            cx.notify();
        }
    }

    fn render_commit_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<Stateful<Div>> {
        let theme = cx.global::<KovaTheme>();
        let text = hsla_from_rgba(theme.text().primary);
        let muted = hsla_from_rgba(theme.text().muted);
        let accent = hsla_from_rgba(theme.gutter().git_modified);
        let hover = hsla_from_rgba(theme.surfaces().hover);
        let active = hsla_from_rgba(theme.surfaces().active);
        let selected = self.model.selected_index();
        let entries = self.model.entries();
        let end = range.end.min(entries.len());
        let start = range.start.min(end);
        (start..end)
            .map(|idx| {
                let entry = &entries[idx];
                let mut row = div()
                    .id(("git-log-row", idx))
                    .h(px(LOG_ROW_HEIGHT_PX))
                    .w_full()
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .rounded(px(4.0))
                    .text_size(px(12.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select(idx, cx);
                    }));
                if selected == Some(idx) {
                    row = row.bg(active);
                }
                for label in &entry.refs {
                    row = row.child(
                        div()
                            .flex_none()
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(accent)
                            .text_size(px(10.0))
                            .text_color(accent)
                            .child(label.clone()),
                    );
                }
                row.child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_color(text)
                        .child(entry.summary.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(format!("{} · {}", entry.author, entry.date_label())),
                )
            })
            .collect()
    }

    fn render_files(&self, cx: &Context<'_, Self>) -> Div {
        let theme = cx.global::<KovaTheme>();
        let text = hsla_from_rgba(theme.text().primary);
        let muted = hsla_from_rgba(theme.text().muted);
        let hover = hsla_from_rgba(theme.surfaces().hover);
        let border = hsla_from_rgba(theme.borders().subtle);
        let mut list = div()
            .flex_none()
            .max_h(px(220.0))
            .w_full()
            .overflow_hidden()
            .border_t_1()
            .border_color(border)
            .p(px(6.0))
            .flex()
            .flex_col()
            .gap(px(2.0));
        let Some(entry) = self.model.selected() else {
            return list;
        };
        list = list.child(div().text_size(px(11.0)).text_color(muted).child(format!(
            "{} — {} files",
            entry.short_id,
            self.model.files().len()
        )));
        for (idx, file) in self.model.files().iter().enumerate() {
            let color = match file.kind {
                ChangeKind::Added | ChangeKind::Untracked => {
                    hsla_from_rgba(theme.gutter().git_added)
                }
                ChangeKind::Deleted | ChangeKind::Conflicted => {
                    hsla_from_rgba(theme.gutter().git_deleted)
                }
                ChangeKind::Modified | ChangeKind::Renamed => {
                    hsla_from_rgba(theme.gutter().git_modified)
                }
            };
            let event = GitLogEvent::OpenCommitDiff {
                commit_id: entry.id.clone(),
                short_id: entry.short_id.clone(),
                path: file.path.clone(),
            };
            list = list.child(
                div()
                    .id(("git-log-file", idx))
                    .h(px(20.0))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(event.clone());
                    }))
                    .child(
                        div()
                            .w(px(10.0))
                            .flex_none()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(color)
                            .child(file.kind.code().to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(12.0))
                            .text_color(text)
                            .child(SharedString::from(file.path.clone())),
                    ),
            );
        }
        list
    }
}

impl Render for GitLogPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let muted = hsla_from_rgba(cx.global::<KovaTheme>().text().muted);
        let message = if self.repo.is_none() {
            Some("Open a Git repository to view history.".to_owned())
        } else if let Some(err) = self.model.error() {
            Some(err.to_owned())
        } else if self.model.entries().is_empty() {
            Some(if self.model.is_loading() {
                "Loading history…".to_owned()
            } else {
                "No commits yet.".to_owned()
            })
        } else {
            None
        };
        let body = if let Some(message) = message {
            div()
                .flex_1()
                .p(px(8.0))
                .text_size(px(12.0))
                .text_color(muted)
                .child(message)
                .into_any_element()
        } else {
            uniform_list(
                "git-log-commits",
                self.model.entries().len(),
                cx.processor(Self::render_commit_rows),
            )
            .track_scroll(self.scroll.clone())
            .flex_1()
            .w_full()
            .p(px(4.0))
            .into_any_element()
        };
        let mut root = div()
            .size_full()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .child(body);
        if self.model.has_more() {
            root = root.child(
                div()
                    .id("git-log-more")
                    .flex_none()
                    .px(px(10.0))
                    .py(px(4.0))
                    .text_size(px(11.0))
                    .text_color(muted)
                    .cursor_pointer()
                    .child("Load more…")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        let offset = this.model.entries().len();
                        this.load_page(offset, cx);
                    })),
            );
        }
        root.child(self.render_files(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str) -> CommitLogEntry {
        CommitLogEntry {
            id: id.to_owned(),
            short_id: id.chars().take(7).collect(),
            summary: format!("commit {id}"),
            author: "Dev".to_owned(),
            email: "dev@example.com".to_owned(),
            time_seconds: 0,
            utc_offset_seconds: 0,
            parent_ids: Vec::new(),
            refs: Vec::new(),
        }
    }

    fn file(path: &str) -> CommitFileChange {
        CommitFileChange {
            path: path.to_owned(),
            old_path: None,
            kind: ChangeKind::Modified,
        }
    }

    #[test]
    fn first_page_selects_head_and_paginates() {
        let mut m = GitLogModel::new();
        m.begin_load();
        assert!(m.is_loading());
        m.apply_page(0, vec![entry("a"), entry("b")], 2);
        assert!(!m.is_loading());
        assert!(m.has_more());
        assert_eq!(m.selected().map(|e| e.id.as_str()), Some("a"));
        m.apply_page(2, vec![entry("c")], 2);
        assert!(!m.has_more());
        assert_eq!(m.entries().len(), 3);
    }

    #[test]
    fn refresh_keeps_selected_commit() {
        let mut m = GitLogModel::new();
        m.apply_page(0, vec![entry("a"), entry("b")], 10);
        assert!(m.select(1));
        m.apply_page(0, vec![entry("new"), entry("a"), entry("b")], 10);
        assert_eq!(m.selected().map(|e| e.id.as_str()), Some("b"));
    }

    #[test]
    fn files_only_apply_to_selected_commit() {
        let mut m = GitLogModel::new();
        m.apply_page(0, vec![entry("a"), entry("b")], 10);
        m.set_files("a", vec![file("x.rs")]);
        assert_eq!(m.files().len(), 1);
        assert!(m.select(1));
        assert!(m.files().is_empty(), "selection change clears files");
        m.set_files("a", vec![file("stale.rs")]);
        assert!(
            m.files().is_empty(),
            "stale result for another commit is ignored"
        );
        m.set_files("b", vec![file("y.rs"), file("z.rs")]);
        assert_eq!(m.files().len(), 2);
        assert!(!m.select(1), "re-selecting is a no-op");
        assert!(!m.select(5));
    }

    #[test]
    fn empty_history() {
        let mut m = GitLogModel::new();
        m.apply_page(0, Vec::new(), 10);
        assert_eq!(m.selected(), None);
        assert!(!m.has_more());
        m.set_error("boom");
        assert_eq!(m.error(), Some("boom"));
    }
}
