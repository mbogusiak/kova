//! Git Diff Viewer, 3-way Merge Resolver and Git Log integration of [`WorkspaceShell`]
//! (`KOVA-080`): opening the views as editor tabs (keyed by virtual `kova-diff://` /
//! `kova-merge://` paths), routing their events, `F7` / `Shift+F7`, and the `Changes | Log`
//! switch of the left *Commit* dock.

use std::path::Path;

use gpui::{
    AnyElement, AppContext as _, ClickEvent, Context, Div, Entity, FontWeight,
    InteractiveElement as _, IntoElement as _, ParentElement as _, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use kova_tools::git::ChangeKind;

use super::{Palette, PaneState, WorkspaceShell};
use crate::dock::{DockToolId, FocusedRegion, TabId};
use crate::document::StatusKind;
use crate::git::{
    CommitPanel, DiffSource, DiffViewerEvent, DiffViewerView, GitLogEvent, GitLogPanel,
    MergeResolverEvent, MergeResolverView, merge_tab_key_for_worktree,
};

/// Tab shown in the left *Commit* dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum CommitDockTab {
    /// Working-tree changes.
    #[default]
    Changes,
    /// Commit history.
    Log,
}

/// Active Git view of a pane tab.
#[derive(Clone)]
pub(super) enum ActiveGitView {
    Diff(Entity<DiffViewerView>),
    Merge(Entity<MergeResolverView>),
}

impl PaneState {
    /// Diff Viewer or Merge Resolver shown by the active tab, if any.
    pub(super) fn active_git_view(&self) -> Option<ActiveGitView> {
        let tab = self.tabs.active_tab_id()?;
        if let Some((view, _)) = self.diff_views.get(&tab) {
            return Some(ActiveGitView::Diff(view.clone()));
        }
        self.merge_views
            .get(&tab)
            .map(|(view, _)| ActiveGitView::Merge(view.clone()))
    }
}

impl WorkspaceShell {
    /// Whether the active pane shows a Diff Viewer or Merge Resolver tab.
    pub(super) fn git_view_active(&self) -> bool {
        self.panes
            .get(&self.active_pane)
            .is_some_and(|pane| pane.active_git_view().is_some())
    }

    /// Renders the active Git view of `pane`.
    pub(super) fn render_git_view(pane: &PaneState) -> Option<AnyElement> {
        let content = match pane.active_git_view()? {
            ActiveGitView::Diff(view) => view.into_any_element(),
            ActiveGitView::Merge(view) => view.into_any_element(),
        };
        Some(
            div()
                .flex_1()
                .w_full()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .overflow_hidden()
                .child(content)
                .into_any_element(),
        )
    }

    /// Focuses the active Git view of the active pane; returns `false` when there is none.
    pub(super) fn focus_active_git_view(
        &self,
        window: &mut Window,
        cx: &Context<'_, Self>,
    ) -> bool {
        let Some(view) = self
            .panes
            .get(&self.active_pane)
            .and_then(PaneState::active_git_view)
        else {
            return false;
        };
        match view {
            ActiveGitView::Diff(view) => window.focus(view.read(cx).focus_handle_ref()),
            ActiveGitView::Merge(view) => window.focus(view.read(cx).focus_handle_ref()),
        }
        true
    }

    fn focus_git_tab(
        &mut self,
        key: &Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let pane_id = self.active_pane;
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return false;
        };
        let Some(tab) = pane.tabs.find_by_path(key).map(|t| t.id) else {
            return false;
        };
        pane.tabs.select_tab(tab);
        self.set_active_pane(pane_id, cx);
        self.dock_layout.focus(FocusedRegion::EditorPane(pane_id));
        self.focus_active_git_view(window, cx);
        cx.notify();
        true
    }

    fn open_git_tab(&mut self, key: &Path, title: String, label: &str) -> Option<TabId> {
        let pane = self.panes.get_mut(&self.active_pane)?;
        let tab = pane.tabs.open_or_focus(Some(key), title, label.to_owned());
        pane.tabs.set_read_only(tab, true);
        Some(tab)
    }

    /// Opens (or focuses) a Diff Viewer tab for `source`.
    pub(super) fn open_diff_view(
        &mut self,
        source: DiffSource,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let key = source.tab_key_for_worktree(self.active_worktree_id().as_ref());
        if self.focus_git_tab(Path::new(&key), window, cx) {
            if let Some(ActiveGitView::Diff(view)) = self
                .panes
                .get(&self.active_pane)
                .and_then(PaneState::active_git_view)
            {
                view.update(cx, DiffViewerView::reload);
            }
            return;
        }
        let title = source.tab_title();
        let repo = self.git_repo.clone();
        let view = cx.new(|cx| DiffViewerView::new(repo, source, cx));
        let pane_id = self.active_pane;
        let subscription = cx.subscribe_in(
            &view,
            window,
            move |this, view, event: &DiffViewerEvent, window, cx| {
                this.handle_diff_viewer_event(view, event, window, cx);
            },
        );
        let Some(tab) = self.open_git_tab(Path::new(&key), title, "Diff") else {
            return;
        };
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            pane.diff_views.insert(tab, (view, subscription));
        }
        self.focus_git_tab(Path::new(&key), window, cx);
    }

    /// Opens (or focuses) the 3-way Merge Resolver tab for the conflicted `path`.
    pub(super) fn open_merge_view(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let key = merge_tab_key_for_worktree(self.active_worktree_id().as_ref(), path);
        if self.focus_git_tab(Path::new(&key), window, cx) {
            return;
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        let title = format!("{name} (merge)");
        let repo = self.git_repo.clone();
        let owned = path.to_owned();
        let view = cx.new(|cx| MergeResolverView::new(repo, owned, cx));
        let pane_id = self.active_pane;
        let subscription = cx.subscribe_in(
            &view,
            window,
            |this, _view, event: &MergeResolverEvent, window, cx| {
                this.handle_merge_resolver_event(event, window, cx);
            },
        );
        let Some(tab) = self.open_git_tab(Path::new(&key), title, "Merge") else {
            return;
        };
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            pane.merge_views.insert(tab, (view, subscription));
        }
        self.focus_git_tab(Path::new(&key), window, cx);
    }

    /// Opens the right Git view for a changed `path` of the Commit panel: the Merge Resolver
    /// for conflicts, the staged diff for fully staged files, else the local-changes diff.
    pub(super) fn open_changes_for(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let status = self.commit_panel.as_ref().and_then(|(panel, _)| {
            panel
                .read(cx)
                .model()
                .entries()
                .iter()
                .find(|entry| entry.path == path)
                .cloned()
        });
        match status {
            Some(entry) if entry.display_kind() == ChangeKind::Conflicted => {
                self.open_merge_view(path, window, cx);
            }
            Some(entry) if entry.is_fully_staged() => self.open_diff_view(
                DiffSource::Staged {
                    path: path.to_owned(),
                },
                window,
                cx,
            ),
            _ => self.open_diff_view(
                DiffSource::LocalChanges {
                    path: path.to_owned(),
                },
                window,
                cx,
            ),
        }
    }

    pub(super) fn after_git_write(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.reload_clean_open_files_from_disk(cx);
        self.refresh_open_editors_git(cx);
        if let Some((panel, _)) = &self.commit_panel {
            panel.update(cx, CommitPanel::refresh);
        } else {
            self.refresh_commit_dock(window, cx);
        }
    }

    fn handle_diff_viewer_event(
        &mut self,
        view: &Entity<DiffViewerView>,
        event: &DiffViewerEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            DiffViewerEvent::HunkStaged(path) => {
                self.after_git_write(window, cx);
                self.set_notice(StatusKind::Info, format!("Staged hunk of {path}"), cx);
            }
            DiffViewerEvent::RevertRequested { path, hunk } => {
                if self.is_document_dirty(Path::new(path)) {
                    self.set_notice(
                        StatusKind::Warning,
                        format!("Save {path} before reverting a hunk"),
                        cx,
                    );
                    return;
                }
                let hunk = *hunk;
                view.update(cx, |view, cx| view.perform_revert(hunk, cx));
            }
            DiffViewerEvent::HunkReverted(path) => {
                self.after_git_write(window, cx);
                self.set_notice(StatusKind::Info, format!("Reverted hunk of {path}"), cx);
            }
            DiffViewerEvent::OpenInEditor { path, line } => {
                let position = line.map(|line| (line, 1));
                self.open_path(Path::new(path), position, window, cx);
            }
        }
    }

    fn handle_merge_resolver_event(
        &mut self,
        event: &MergeResolverEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            MergeResolverEvent::ConflictResolved(path) => {
                self.after_git_write(window, cx);
                let key = merge_tab_key_for_worktree(self.active_worktree_id().as_ref(), path);
                let tab = self.panes.iter().find_map(|(pane_id, pane)| {
                    pane.tabs
                        .find_by_path(Path::new(&key))
                        .map(|tab| (*pane_id, tab.id))
                });
                if let Some((pane_id, tab)) = tab {
                    self.close_tab(pane_id, tab, window, cx);
                }
                self.set_notice(
                    StatusKind::Info,
                    format!("Resolved conflicts in {path}"),
                    cx,
                );
            }
            MergeResolverEvent::OpenInEditor(path) => {
                self.open_path(Path::new(path), None, window, cx);
            }
        }
    }

    /// `F7` / `Shift+F7`: next / previous change in the active Git view.
    pub(super) fn git_view_navigate(&mut self, forward: bool, cx: &mut Context<'_, Self>) {
        let Some(view) = self
            .panes
            .get(&self.active_pane)
            .and_then(PaneState::active_git_view)
        else {
            return;
        };
        match (view, forward) {
            (ActiveGitView::Diff(view), true) => view.update(cx, DiffViewerView::next_change),
            (ActiveGitView::Diff(view), false) => view.update(cx, DiffViewerView::prev_change),
            (ActiveGitView::Merge(view), true) => {
                view.update(cx, MergeResolverView::next_conflict);
            }
            (ActiveGitView::Merge(view), false) => {
                view.update(cx, MergeResolverView::prev_conflict);
            }
        }
    }

    /// `git.resolve_conflicts`: opens the Merge Resolver for the active file when conflicted.
    pub(super) fn resolve_conflicts_action(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(repo) = self.git_repo.clone() else {
            self.set_notice(StatusKind::Warning, "No Git repository".to_owned(), cx);
            return;
        };
        let rel = self
            .active_document_key()
            .and_then(|key| self.disk_path_for_key(&key))
            .and_then(|disk| repo.relative_path(disk).ok());
        let conflicted = self
            .commit_panel
            .as_ref()
            .map_or_else(Vec::new, |(panel, _)| {
                panel
                    .read(cx)
                    .model()
                    .entries()
                    .iter()
                    .filter(|e| e.display_kind() == ChangeKind::Conflicted)
                    .map(|e| e.path.clone())
                    .collect()
            });
        let target = rel
            .filter(|path| conflicted.contains(path))
            .or_else(|| conflicted.first().cloned());
        if let Some(path) = target {
            self.open_merge_view(&path, window, cx);
        } else {
            self.set_notice(StatusKind::Info, "No conflicted files".to_owned(), cx);
            self.refresh_commit_dock(window, cx);
        }
    }

    fn ensure_git_log_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<GitLogPanel> {
        if let Some((panel, _)) = &self.git_log_panel {
            return panel.clone();
        }
        let panel = cx.new(GitLogPanel::new);
        let repo = self.git_repo.clone();
        let worktree_id = self.active_worktree_id();
        panel.update(cx, |panel, cx| {
            panel.attach_repo_for_worktree(worktree_id, repo, cx);
        });
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |this, _panel, event: &GitLogEvent, window, cx| match event {
                GitLogEvent::OpenCommitDiff {
                    commit_id,
                    short_id,
                    path,
                } => this.open_diff_view(
                    DiffSource::Commit {
                        commit_id: commit_id.clone(),
                        short_id: short_id.clone(),
                        path: path.clone(),
                    },
                    window,
                    cx,
                ),
            },
        );
        self.git_log_panel = Some((panel.clone(), subscription));
        panel
    }

    /// Re-attaches the repository to the Git Log after discovery or a project switch.
    pub(super) fn attach_git_log_repo(&self, cx: &mut Context<'_, Self>) {
        if let Some((panel, _)) = &self.git_log_panel {
            let repo = self.git_repo.clone();
            let worktree_id = self.active_worktree_id();
            panel.update(cx, |panel, cx| {
                panel.attach_repo_for_worktree(worktree_id, repo, cx);
            });
        }
    }

    /// Switches the *Commit* dock tab, loading the log on first use.
    pub(super) fn set_commit_dock_tab(
        &mut self,
        tab: CommitDockTab,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.commit_dock_tab = tab;
        if tab == CommitDockTab::Log {
            let panel = self.ensure_git_log_panel(window, cx);
            panel.update(cx, GitLogPanel::refresh);
        }
        cx.notify();
    }

    /// `git.log`: opens the *Commit* dock on its `Log` tab.
    pub(super) fn show_git_log(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.dock_layout.left_open != Some(DockToolId::Commit) {
            self.toggle_tool(DockToolId::Commit, window, cx);
        }
        self.set_commit_dock_tab(CommitDockTab::Log, window, cx);
    }

    /// Opens the Log tab filtered to commits that changed `path` or selected text.
    pub(super) fn show_git_path_history(
        &mut self,
        path: String,
        selection: Option<String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.show_git_log(window, cx);
        if let Some((panel, _)) = &self.git_log_panel {
            panel.update(cx, |panel, cx| {
                panel.set_path_filter(Some(path), selection, cx);
            });
        }
    }

    /// `Changes | Log` switch rendered under the *Commit* dock header.
    pub(super) fn render_commit_dock_tabs(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let tab = |label: &'static str, which: CommitDockTab, active: bool| {
            div()
                .id(label)
                .px(px(10.0))
                .py(px(3.0))
                .rounded(px(4.0))
                .text_size(px(12.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { p.text_primary } else { p.text_muted })
                .when_active_bg(active, p.hover)
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.set_commit_dock_tab(which, window, cx);
                }))
                .child(label)
        };
        div()
            .flex_none()
            .px(px(6.0))
            .py(px(4.0))
            .flex()
            .gap(px(4.0))
            .border_b_1()
            .border_color(p.border_subtle)
            .child(tab(
                "Changes",
                CommitDockTab::Changes,
                self.commit_dock_tab == CommitDockTab::Changes,
            ))
            .child(tab(
                "Log",
                CommitDockTab::Log,
                self.commit_dock_tab == CommitDockTab::Log,
            ))
    }

    /// Git Log body of the *Commit* dock.
    pub(super) fn render_git_log_body(&self) -> Option<AnyElement> {
        let (panel, _) = self.git_log_panel.as_ref()?;
        Some(
            div()
                .flex_1()
                .w_full()
                .min_h(px(0.0))
                .overflow_hidden()
                .child(panel.clone())
                .into_any_element(),
        )
    }
}

/// Conditional background helper for the dock tab pills.
trait WhenActiveBg {
    fn when_active_bg(self, active: bool, color: gpui::Hsla) -> Self;
}

impl<E: gpui::Styled> WhenActiveBg for E {
    fn when_active_bg(self, active: bool, color: gpui::Hsla) -> Self {
        if active { self.bg(color) } else { self }
    }
}
