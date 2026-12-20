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
use kova_tools::git::{
    ChangeKind, create_shadow_checkpoint, list_shadow_checkpoints, restore_latest_shadow_checkpoint,
};

use super::{Palette, PaneState, WorkspaceShell};
use crate::dock::{DockToolId, FocusedRegion, TabId};
use crate::document::StatusKind;
use crate::git::{
    BatchReviewFile, BatchReviewHandoffOutcome, BatchReviewHostCommand, BatchReviewHostSink,
    BatchReviewStore, CommitPanel, DiffSource, DiffViewerEvent, DiffViewerView, GitLogEvent,
    GitLogPanel, MergeResolverEvent, MergeResolverView, format_handoff_payload,
    merge_tab_key_for_worktree,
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
    /// Returns a read-only reference to the per-worktree [`BatchReviewStore`] (`KOVA-100`).
    #[must_use]
    pub const fn batch_review(&self) -> &BatchReviewStore {
        &self.batch_review
    }

    /// Returns a mutable reference to the per-worktree [`BatchReviewStore`] (`KOVA-100`).
    pub const fn batch_review_mut(&mut self) -> &mut BatchReviewStore {
        &mut self.batch_review
    }

    /// Attaches the host sink receiving [`BatchReviewHostCommand`] handoffs (`KOVA-100`).
    pub fn set_batch_review_host_sink(&mut self, sink: BatchReviewHostSink) {
        self.batch_review_host_sink = Some(sink);
    }

    /// Applies an agent handoff outcome from `kova_app` (`KOVA-100`).
    ///
    /// Clears the worktree's comment basket ONLY on [`BatchReviewHandoffOutcome::Delivered`];
    /// preserves all comments and shows a readable error on [`BatchReviewHandoffOutcome::Failed`].
    pub fn apply_batch_review_handoff_outcome(
        &mut self,
        outcome: &BatchReviewHandoffOutcome,
        cx: &mut Context<'_, Self>,
    ) {
        self.batch_review.apply_handoff_outcome(outcome);
        match outcome {
            BatchReviewHandoffOutcome::Delivered {
                session_id,
                comment_count,
                ..
            } => {
                let plural = if *comment_count == 1 { "" } else { "s" };
                self.set_notice(
                    StatusKind::Info,
                    format!(
                        "Sent {comment_count} review comment{plural} to agent {}",
                        session_id.as_str()
                    ),
                    cx,
                );
                self.focus_mini_herdr_session(session_id.as_str(), cx);
            }
            BatchReviewHandoffOutcome::Failed { reason, .. } => {
                self.set_notice(StatusKind::Error, reason.clone(), cx);
            }
        }
        self.sync_open_diff_view_reviews(cx);
        cx.notify();
    }

    /// Syncs the active worktree's Batch Review file stepper from [`Self::pinned_changed_files`].
    pub(super) fn sync_batch_review_files(&mut self, cx: &mut Context<'_, Self>) {
        let Some(active_key) = self.active_worktree.clone() else {
            return;
        };
        self.batch_review.set_active_worktree(active_key);
        let files: Vec<BatchReviewFile> = self
            .pinned_changed_files
            .entries()
            .iter()
            .filter(|entry| entry.display_kind() != ChangeKind::Conflicted)
            .map(|entry| {
                let source = if entry.is_fully_staged() {
                    DiffSource::Staged {
                        path: entry.path.clone(),
                    }
                } else {
                    DiffSource::LocalChanges {
                        path: entry.path.clone(),
                    }
                };
                BatchReviewFile {
                    path: entry.path.clone(),
                    source,
                    change_kind: entry.display_kind(),
                }
            })
            .collect();
        if let Some(state) = self.batch_review.active_state_mut() {
            state.sync_files(files);
        }
        self.sync_open_diff_view_reviews(cx);
    }

    /// Pushes the latest worktree-scoped [`crate::git::BatchReviewDiffSnapshot`] into every open
    /// [`DiffViewerView`] in the active workspace.
    pub(super) fn sync_open_diff_view_reviews(&self, cx: &mut Context<'_, Self>) {
        let checkpoint_count = self
            .git_repo
            .as_deref()
            .map_or(0, |repo| list_shadow_checkpoints(repo.workdir()).len());
        let views: Vec<Entity<DiffViewerView>> = self
            .panes
            .values()
            .flat_map(|pane| pane.diff_views.values().map(|(view, _)| view.clone()))
            .collect();
        for view in views {
            let path = view.read(cx).model().source().path().to_owned();
            let snapshot = self.batch_review.snapshot_for_path(&path);
            view.update(cx, |v, cx| {
                v.set_batch_review_snapshot(snapshot, cx);
                v.set_checkpoint_count(checkpoint_count, cx);
            });
        }
    }

    /// Opens the Sequenced Diff Review (`⌘⇧D` / `Ctrl+Shift+D`, `KOVA-157`) on the first (or
    /// active) changed file in the current worktree so the user can step through files and
    /// accept/revert hunks sequentially.
    pub fn open_sequenced_diff_review(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.sync_batch_review_files(cx);
        let source = self.batch_review.active_state().and_then(|state| {
            state
                .current_file()
                .or_else(|| state.files.first())
                .map(|file| file.source.clone())
        });
        if let Some(source) = source {
            self.open_diff_view(source, window, cx);
        } else {
            self.set_notice(
                StatusKind::Info,
                "No uncommitted changes to review in this worktree".to_owned(),
                cx,
            );
        }
    }

    /// Saves a lightweight local Shadow Checkpoint for the active worktree (`KOVA-157`).
    pub fn save_shadow_checkpoint(&mut self, label: &str, cx: &mut Context<'_, Self>) {
        let Some(root) = self
            .git_repo
            .as_deref()
            .map(|repo| repo.workdir().to_path_buf())
        else {
            self.set_notice(
                StatusKind::Warning,
                "Open a Git worktree before saving a shadow checkpoint".to_owned(),
                cx,
            );
            return;
        };
        match create_shadow_checkpoint(&root, label) {
            Ok(cp) => {
                let plural = if cp.file_count == 1 { "" } else { "s" };
                self.set_notice(
                    StatusKind::Info,
                    format!(
                        "Saved shadow checkpoint '{}' ({} file{plural})",
                        cp.label, cp.file_count
                    ),
                    cx,
                );
                self.sync_open_diff_view_reviews(cx);
            }
            Err(err) => {
                self.set_notice(
                    StatusKind::Error,
                    format!("Failed to save shadow checkpoint: {err}"),
                    cx,
                );
            }
        }
    }

    /// Restores the most recent Shadow Checkpoint for the active worktree (`KOVA-157`).
    pub fn restore_latest_shadow_checkpoint(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(root) = self
            .git_repo
            .as_deref()
            .map(|repo| repo.workdir().to_path_buf())
        else {
            self.set_notice(
                StatusKind::Warning,
                "Open a Git worktree before restoring a shadow checkpoint".to_owned(),
                cx,
            );
            return;
        };
        match restore_latest_shadow_checkpoint(&root) {
            Ok((cp, restored)) => {
                self.after_git_write(window, cx);
                self.sync_open_diff_view_reviews(cx);
                let plural = if restored == 1 { "" } else { "s" };
                self.set_notice(
                    StatusKind::Info,
                    format!(
                        "Restored shadow checkpoint '{}' ({restored} file{plural})",
                        cp.label
                    ),
                    cx,
                );
            }
            Err(err) => {
                self.set_notice(
                    StatusKind::Warning,
                    format!("Could not restore shadow checkpoint: {err}"),
                    cx,
                );
            }
        }
    }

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
        if let Some(active_key) = self.active_worktree.clone() {
            self.batch_review.set_active_worktree(active_key);
            if let Some(state) = self.batch_review.active_state_mut() {
                let _ = state.select_file_by_path(source.path());
            }
        }
        let key = source.tab_key_for_worktree(self.active_worktree_id().as_ref());
        if self.focus_git_tab(Path::new(&key), window, cx) {
            if let Some(ActiveGitView::Diff(view)) = self
                .panes
                .get(&self.active_pane)
                .and_then(PaneState::active_git_view)
            {
                let snapshot = self.batch_review.snapshot_for_path(source.path());
                view.update(cx, |v, cx| {
                    v.set_batch_review_snapshot(snapshot, cx);
                    v.reload(cx);
                });
            }
            return;
        }
        let title = source.tab_title();
        let initial_snapshot = self.batch_review.snapshot_for_path(source.path());
        let checkpoint_count = self
            .git_repo
            .as_deref()
            .map_or(0, |repo| list_shadow_checkpoints(repo.workdir()).len());
        let repo = self.git_repo.clone();
        let view = cx.new(|cx| {
            let mut v = DiffViewerView::new(repo, source, cx);
            v.set_batch_review_snapshot(initial_snapshot, cx);
            v.set_checkpoint_count(checkpoint_count, cx);
            v
        });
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
                self.set_notice(StatusKind::Info, format!("Accepted hunk of {path}"), cx);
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
                if let Some(repo) = self.git_repo.as_deref() {
                    drop(create_shadow_checkpoint(
                        repo.workdir(),
                        &format!("Before revert hunk ({path})"),
                    ));
                }
                let hunk = *hunk;
                view.update(cx, |view, cx| view.perform_revert(hunk, cx));
            }
            DiffViewerEvent::HunkReverted(path) => {
                self.after_git_write(window, cx);
                self.sync_open_diff_view_reviews(cx);
                self.set_notice(StatusKind::Info, format!("Reverted hunk of {path}"), cx);
            }
            DiffViewerEvent::SaveCheckpoint => {
                self.save_shadow_checkpoint("Manual snapshot", cx);
            }
            DiffViewerEvent::RestoreLatestCheckpoint => {
                self.restore_latest_shadow_checkpoint(window, cx);
            }
            DiffViewerEvent::CloseRequested => {
                let target = self.panes.iter().find_map(|(pane_id, pane)| {
                    pane.diff_views
                        .iter()
                        .find(|(_, (v, _))| v.entity_id() == view.entity_id())
                        .map(|(tab_id, _)| (*pane_id, *tab_id))
                });
                if let Some((pane_id, tab_id)) = target {
                    self.close_tab(pane_id, tab_id, window, cx);
                }
            }
            DiffViewerEvent::OpenInEditor { path, line } => {
                let position = line.map(|line| (line, 1));
                self.open_path(Path::new(path), position, window, cx);
            }
            other => self.handle_batch_review_diff_event(other, window, cx),
        }
    }

    fn handle_batch_review_diff_event(
        &mut self,
        event: &DiffViewerEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            DiffViewerEvent::StepFile { forward } => {
                self.sync_batch_review_files(cx);
                let next_source = self.batch_review.active_state_mut().and_then(|state| {
                    let file = if *forward {
                        state.next_file()
                    } else {
                        state.prev_file()
                    };
                    file.map(|f| f.source.clone())
                });
                if let Some(source) = next_source {
                    self.open_diff_view(source, window, cx);
                }
            }
            DiffViewerEvent::OpenCommentDraft {
                path,
                side,
                range,
                diff_excerpt,
                hunk_index,
            } => {
                if let Some(key) = self.active_worktree.clone() {
                    self.batch_review.set_active_worktree(key);
                }
                if let Err(err) = self.batch_review.open_draft(
                    path.clone(),
                    *side,
                    *range,
                    diff_excerpt.clone(),
                    *hunk_index,
                ) {
                    self.set_notice(StatusKind::Warning, err.to_string(), cx);
                }
                self.sync_open_diff_view_reviews(cx);
            }
            DiffViewerEvent::DraftTextChanged(text) => {
                if let Some(state) = self.batch_review.active_state_mut()
                    && let Some(draft) = &mut state.draft
                {
                    draft.text.clone_from(text);
                }
                self.sync_open_diff_view_reviews(cx);
            }
            DiffViewerEvent::SubmitCommentDraft => {
                if let Err(err) = self.batch_review.submit_active_draft() {
                    self.set_notice(StatusKind::Warning, err.to_string(), cx);
                }
                self.sync_open_diff_view_reviews(cx);
            }
            DiffViewerEvent::CancelCommentDraft => {
                self.batch_review.cancel_active_draft();
                self.sync_open_diff_view_reviews(cx);
            }
            DiffViewerEvent::EditComment(id) => {
                if let Err(err) = self.batch_review.start_edit_comment(*id) {
                    self.set_notice(StatusKind::Warning, err.to_string(), cx);
                }
                self.sync_open_diff_view_reviews(cx);
            }
            DiffViewerEvent::DeleteComment(id) => {
                if let Some(state) = self.batch_review.active_state_mut() {
                    drop(state.remove_comment(*id));
                }
                self.sync_open_diff_view_reviews(cx);
            }
            DiffViewerEvent::ToggleBasket => {
                if let Some(state) = self.batch_review.active_state_mut() {
                    state.basket_open = !state.basket_open;
                }
                self.sync_open_diff_view_reviews(cx);
            }
            DiffViewerEvent::SelectBasketFile(path) => {
                self.open_changes_for(path, window, cx);
            }
            DiffViewerEvent::SendBatchReview => {
                self.dispatch_batch_review_handoff(cx);
            }
            DiffViewerEvent::DiffLoaded { .. } => {
                self.sync_open_diff_view_reviews(cx);
            }
            DiffViewerEvent::HunkStaged(_)
            | DiffViewerEvent::RevertRequested { .. }
            | DiffViewerEvent::HunkReverted(_)
            | DiffViewerEvent::OpenInEditor { .. }
            | DiffViewerEvent::SaveCheckpoint
            | DiffViewerEvent::RestoreLatestCheckpoint
            | DiffViewerEvent::CloseRequested => {}
        }
    }

    /// Formats the active worktree's Batch Review basket into a secret-safe prompt and dispatches
    /// it to the active worktree's Herdr agent session (`KOVA-100`).
    pub fn dispatch_batch_review_handoff(&mut self, cx: &mut Context<'_, Self>) {
        let Some(key) = self.active_worktree.clone() else {
            self.set_notice(
                StatusKind::Error,
                "No active worktree selected for Batch Review handoff".to_owned(),
                cx,
            );
            return;
        };
        let comments = self
            .batch_review
            .state_for(&key)
            .map(|s| s.comments.clone())
            .unwrap_or_default();
        let branch =
            (!self.status_bar.git_branch.is_empty()).then_some(self.status_bar.git_branch.as_str());
        let payload = match format_handoff_payload(&key, branch, &comments) {
            Ok(payload) => payload,
            Err(err) => {
                self.set_notice(StatusKind::Warning, err.to_string(), cx);
                return;
            }
        };
        let preferred_session_id = self
            .mini_herdr
            .active_state()
            .and_then(|s| s.focused_session())
            .filter(|s| s.tab_kind == crate::mini_herdr::MiniHerdrTabKind::Agent)
            .map(|s| s.session_id.clone());

        let Some(sink) = &self.batch_review_host_sink else {
            let outcome = BatchReviewHandoffOutcome::Failed {
                project_id: key.project_id,
                worktree_id: key.worktree_id,
                reason: "Agent handoff host is unavailable; review comments were kept.".to_owned(),
            };
            self.apply_batch_review_handoff_outcome(&outcome, cx);
            return;
        };
        sink(BatchReviewHostCommand::HandoffToAgent {
            project_id: key.project_id,
            worktree_id: key.worktree_id,
            preferred_session_id,
            comment_count: payload.comment_count,
            prompt: payload.prompt,
        });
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
