//! Git integration of [`WorkspaceShell`] (`KOVA-043`, `KOVA-060`): `gix` repository discovery,
//! status-bar branch display, per-editor gutter diff / inline blame attachment, the left
//! *Commit* dock, the `Cmd+K` Commit modal overlay, and the Git Branches popup.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AppContext as _, ClickEvent, Context, Div, Entity, FontWeight, InteractiveElement as _,
    MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Window, div, px,
};
use kova_core::ActiveWorkspaceContext;
use kova_theme::PluginVariant;
use kova_tools::git::{ChangeKind, GitRepository, HeadState};

use super::git_views::CommitDockTab;
use super::{Palette, WorkspaceShell};
use crate::controls::{Button, ControlPalette};
use crate::dock::{DockToolId, PinnedChangedFilesModel};
use crate::document::{DocumentState, StatusKind};
use crate::editor::{EditorView, SharedBuffer};
use crate::git::{
    AiCommitMessageSink, BranchesPopup, BranchesPopupEvent, CheckState, CommitPanel,
    CommitPanelEvent, ToggleBranchesPopup, ToggleCommitPanel, WorkspaceGitRepo,
};
use crate::markdown_preview::MarkdownPreviewView;
use crate::theme::KovaTheme;

/// Discovers Git repositories inside `root`:
/// 1. If `root` itself has a `.git` file/directory, returns that single repository.
/// 2. Otherwise scans immediate non-hidden subdirectories (`depth == 1`) containing `.git`
///    (supporting multi-repo workspaces such as `customer360-crm-api` + `customer360-crm-frontend`).
/// 3. Falls back to `GitRepository::discover(root)` when opening a subdirectory inside a larger repo.
pub(super) fn discover_workspace_git_repos(root: &Path) -> Vec<WorkspaceGitRepo> {
    if root.join(".git").exists()
        && let Ok(repo) = GitRepository::open_worktree(root)
    {
        let branch = repo
            .head()
            .ok()
            .map_or_else(String::new, |h| WorkspaceShell::format_head_state(&h));
        let name = root
            .file_name()
            .map_or_else(|| "repo".to_owned(), |n| n.to_string_lossy().into_owned());
        return vec![WorkspaceGitRepo {
            name,
            relative_path: PathBuf::new(),
            repo: Arc::new(repo),
            branch,
        }];
    }

    let mut nested = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        let mut subdirs: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let ft = entry.file_type().ok()?;
                if !ft.is_dir() {
                    return None;
                }
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with('.')
                    || matches!(
                        name_str.as_ref(),
                        "node_modules" | "target" | "build" | "dist" | "vendor"
                    )
                {
                    return None;
                }
                let path = entry.path();
                path.join(".git").exists().then_some(path)
            })
            .collect();
        subdirs.sort();
        for subdir in subdirs {
            if let Ok(repo) = GitRepository::open_worktree(&subdir) {
                let branch = repo
                    .head()
                    .ok()
                    .map_or_else(String::new, |h| WorkspaceShell::format_head_state(&h));
                let name = subdir
                    .file_name()
                    .map_or_else(|| "repo".to_owned(), |n| n.to_string_lossy().into_owned());
                let relative_path = subdir
                    .strip_prefix(root)
                    .map_or_else(|_| PathBuf::from(&name), Path::to_path_buf);
                nested.push(WorkspaceGitRepo {
                    name,
                    relative_path,
                    repo: Arc::new(repo),
                    branch,
                });
            }
        }
    }
    if !nested.is_empty() {
        return nested;
    }

    if let Ok(repo) = GitRepository::discover(root) {
        let branch = repo
            .head()
            .ok()
            .map_or_else(String::new, |h| WorkspaceShell::format_head_state(&h));
        let name = root
            .file_name()
            .map_or_else(|| "repo".to_owned(), |n| n.to_string_lossy().into_owned());
        return vec![WorkspaceGitRepo {
            name,
            relative_path: PathBuf::new(),
            repo: Arc::new(repo),
            branch,
        }];
    }
    Vec::new()
}

impl WorkspaceShell {
    /// Returns the discovered `gix` repository for the workspace, if any.
    #[must_use]
    pub const fn git_repository(&self) -> Option<&Arc<GitRepository>> {
        self.git_repo.as_ref()
    }

    /// Returns the pinned *Changed files* headless model for the active worktree (`KOVA-098`).
    #[must_use]
    pub const fn pinned_changed_files(&self) -> &PinnedChangedFilesModel {
        &self.pinned_changed_files
    }

    /// Installs or replaces the host AI commit message generator sink (`KOVA-098`).
    pub fn set_ai_commit_message_sink(
        &mut self,
        sink: Option<AiCommitMessageSink>,
        cx: &mut Context<'_, Self>,
    ) {
        self.ai_commit_message_sink.clone_from(&sink);
        if let Some((panel, _)) = &self.commit_panel {
            panel.update(cx, |panel, _| panel.set_ai_message_sink(sink));
        }
    }

    /// Switches the shell's active physical worktree context (Files tree, pinned changed files,
    /// Git repository/panels, `BuildTools`, and per-worktree tabs) (`KOVA-098`).
    pub fn switch_worktree_context(
        &mut self,
        ctx: &ActiveWorkspaceContext,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.activate_worktree_context(ctx, window, cx);
    }

    /// Resets and reloads worktree-bound Git, Files tree, pinned changed files, and `BuildTools`
    /// state so no previous repository or worktree data leaks during or after switching.
    ///
    /// When `restored_from_snapshot` is `true`, keeps the restored `ProjectTreeModel`, branch
    /// display, and `BuildToolsState` visible immediately without `Loading…` flicker and refreshes
    /// them silently in the background (`KOVA-123`).
    pub(super) fn switch_worktree_git_and_files(
        &mut self,
        ctx: &ActiveWorkspaceContext,
        restored_from_snapshot: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let worktree_id = Some(ctx.worktree_id.clone());
        self.git_discover_task = None;
        self.branch_reload_task = None;
        self.git_repo = None;
        self.workspace_git_repos.clear();
        if !restored_from_snapshot {
            self.status_bar.git_branch.clear();
        }
        self.pinned_changed_files
            .reset_for_worktree(worktree_id.clone());
        if let Some((panel, _)) = &self.commit_panel {
            panel.update(cx, |panel, cx| {
                panel.attach_repo_for_worktree(worktree_id.clone(), None, cx);
            });
        }
        if let Some((popup, _)) = &self.branches_popup {
            popup.update(cx, |popup, cx| popup.attach_repo(None, cx));
        }
        if let Some((log, _)) = &self.git_log_panel {
            log.update(cx, |log, cx| {
                log.attach_repo_for_worktree(worktree_id, None, cx);
            });
        }
        if restored_from_snapshot {
            self.refresh_worktree_in_background(cx);
        } else {
            self.build_tools.reload(Some(ctx.worktree_root.clone()));
            self.load_project(cx);
        }
    }

    /// Whether the `Cmd+K` Commit modal overlay is open.
    #[must_use]
    pub const fn is_commit_panel_open(&self) -> bool {
        self.commit_panel_open
    }

    /// Whether the *Git Branches* popup overlay is open.
    #[must_use]
    pub const fn is_branches_popup_open(&self) -> bool {
        self.branches_popup_open
    }

    /// Returns display labels of open documents that currently have unsaved in-memory edits.
    #[must_use]
    pub fn dirty_document_labels(&self) -> Vec<String> {
        let mut labels: Vec<String> = self
            .doc_states
            .iter()
            .filter_map(|(key, doc)| {
                let buf = self.documents.get(key)?;
                doc.is_dirty(buf.version().as_u64())
                    .then(|| key.display().to_string())
            })
            .collect();
        labels.sort();
        labels
    }

    /// Formats a [`HeadState`] for the status bar and titlebar branch pill.
    pub(super) fn format_head_state(head: &HeadState) -> String {
        match head {
            HeadState::Branch(name) | HeadState::Unborn(name) => name.clone(),
            HeadState::Detached(sha) => format!("{sha} (detached)"),
        }
    }

    /// Installs the discovered Git repository and attaches it to all open editors, the
    /// Commit panel, and the Git Branches popup.
    pub(super) fn set_git_repo(
        &mut self,
        repo: Option<Arc<GitRepository>>,
        branch: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        let worktree_id = self.active_worktree_id();
        self.git_repo.clone_from(&repo);
        if let Some(branch) = branch {
            self.status_bar.git_branch = branch;
        } else if repo.is_none() {
            self.status_bar.git_branch.clear();
        }
        if repo.is_none() {
            self.pinned_changed_files
                .reset_for_worktree(worktree_id.clone());
        }
        if let Some((panel, _)) = &self.commit_panel {
            let wt = worktree_id.clone();
            panel.update(cx, |panel, cx| {
                panel.attach_repo_for_worktree(wt, repo.clone(), cx);
            });
        }
        if let Some((popup, _)) = &self.branches_popup {
            popup.update(cx, |popup, cx| popup.attach_repo(repo, cx));
        }
        self.attach_git_log_repo(cx);
        self.attach_open_editors_git(cx);
        cx.notify();
    }

    /// Installs all discovered workspace repositories (single-repo or multi-repo) and selects
    /// the preferred active repository for status bar, Commit dock, and editor gutters.
    pub(super) fn set_workspace_git_repos(
        &mut self,
        repos: Vec<WorkspaceGitRepo>,
        cx: &mut Context<'_, Self>,
    ) {
        self.workspace_git_repos = repos;
        let preferred_idx = self.preferred_workspace_repo_index();
        let active_repo = self
            .workspace_git_repos
            .get(preferred_idx)
            .map(|r| Arc::clone(&r.repo));
        let branch_label = self.format_workspace_branch_summary(preferred_idx);
        self.set_git_repo(active_repo, branch_label, cx);
        if let Some((popup, _)) = &self.branches_popup {
            let repos_clone = self.workspace_git_repos.clone();
            popup.update(cx, |popup, cx| {
                popup.set_workspace_repos(repos_clone, preferred_idx, cx);
            });
        }
    }

    /// Formats the status bar branch label across single-repo and multi-repo workspaces.
    pub(super) fn format_workspace_branch_summary(&self, active_idx: usize) -> Option<String> {
        match self.workspace_git_repos.len() {
            0 => None,
            1 => self
                .workspace_git_repos
                .first()
                .map(|entry| entry.branch.clone()),
            count => self
                .workspace_git_repos
                .get(active_idx)
                .or_else(|| self.workspace_git_repos.first())
                .map(|entry| format!("{}: {} ({count} repos)", entry.name, entry.branch)),
        }
    }

    /// Returns the index in `self.workspace_git_repos` matching the currently open file or
    /// selected Project tree row, defaulting to `0`.
    pub(super) fn preferred_workspace_repo_index(&self) -> usize {
        if self.workspace_git_repos.len() <= 1 {
            return 0;
        }
        let candidate_path = self.active_document_key().or_else(|| {
            self.project_tree
                .visible_row(self.project_tree.selected_index())
                .map(|node| node.path.clone())
        });
        if let Some(path) = candidate_path {
            let rel_path = self
                .project
                .root()
                .and_then(|root| path.strip_prefix(root).ok().map(Path::to_path_buf))
                .unwrap_or(path);
            if let Some(idx) = self.workspace_git_repos.iter().position(|entry| {
                !entry.relative_path.as_os_str().is_empty()
                    && rel_path.starts_with(&entry.relative_path)
            }) {
                return idx;
            }
        }
        0
    }

    /// Ensures `self.git_repo` (and `self.workspace_git_repos`) are populated when a Git
    /// project/worktree or multi-repo workspace root is open, falling back to fast synchronous
    /// discovery if the background project scan hasn't attached them yet.
    pub(super) fn ensure_git_repo_attached(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> Option<Arc<GitRepository>> {
        if let Some(repo) = self.git_repo.clone() {
            if self.workspace_git_repos.is_empty()
                && let Some(root) = self
                    .project
                    .root()
                    .map(Path::to_path_buf)
                    .or_else(|| self.active_project_root.clone())
            {
                let discovered = discover_workspace_git_repos(&root);
                if !discovered.is_empty() {
                    self.workspace_git_repos = discovered;
                }
            }
            return Some(repo);
        }
        let root = self
            .project
            .root()
            .map(Path::to_path_buf)
            .or_else(|| self.active_project_root.clone())?;
        let discovered = discover_workspace_git_repos(&root);
        if discovered.is_empty() {
            return None;
        }
        self.set_workspace_git_repos(discovered, cx);
        self.git_repo.clone()
    }

    /// Lazily discovers a Git repository when a single file is opened without a project root.
    pub(super) fn discover_git_for_path(&mut self, path: &Path, cx: &mut Context<'_, Self>) {
        if self.git_repo.is_some() || self.git_discover_task.is_some() {
            return;
        }
        let target = path.parent().unwrap_or(path).to_path_buf();
        let discover = cx.background_executor().spawn(async move {
            let repo = GitRepository::discover(&target).ok().map(Arc::new);
            let branch = repo
                .as_ref()
                .and_then(|r| r.head().ok())
                .map(|h| Self::format_head_state(&h));
            (repo, branch)
        });
        self.git_discover_task = Some(cx.spawn(async move |this, cx| {
            let (repo, branch) = discover.await;
            let _ignored = this.update(cx, |shell, cx| {
                shell.git_discover_task = None;
                if shell.git_repo.is_none() && repo.is_some() {
                    shell.set_git_repo(repo, branch, cx);
                }
            });
        }));
    }

    /// Resolves the disk path of a document key (`doc_states` path or `project_root/key`).
    pub(super) fn disk_path_for_key(&self, key: &Path) -> Option<PathBuf> {
        if let Some(path) = self.doc_states.get(key).and_then(|d| d.path.as_ref()) {
            return Some(path.clone());
        }
        self.project.root().map(|root| root.join(key))
    }

    /// Attaches Git gutter diff & inline blame to `editor` if `key` resides in any workspace repo.
    pub(super) fn attach_editor_git(
        &self,
        key: &Path,
        editor: &Entity<EditorView>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(disk_path) = self.disk_path_for_key(key) else {
            return;
        };
        let matched = self
            .workspace_git_repos
            .iter()
            .find_map(|entry| {
                entry
                    .repo
                    .relative_path(&disk_path)
                    .ok()
                    .map(|rel| (Arc::clone(&entry.repo), rel))
            })
            .or_else(|| {
                let repo = self.git_repo.as_ref()?;
                let rel = repo.relative_path(&disk_path).ok()?;
                Some((Arc::clone(repo), rel))
            });
        let Some((repo, rel_path)) = matched else {
            return;
        };
        editor.update(cx, |editor, cx| editor.attach_git(repo, rel_path, cx));
    }

    fn attach_open_editors_git(&self, cx: &mut Context<'_, Self>) {
        for pane in self.panes.values() {
            for tab in pane.tabs.tabs() {
                if let (Some(key), Some(editor)) = (tab.path.as_ref(), pane.editors.get(&tab.id)) {
                    self.attach_editor_git(key, editor, cx);
                }
            }
        }
    }

    pub(super) fn refresh_open_editors_git(&self, cx: &mut Context<'_, Self>) {
        for pane in self.panes.values() {
            for editor in pane.editors.values() {
                editor.update(cx, EditorView::refresh_git_base);
            }
        }
    }

    /// Returns the Commit panel entity, creating it lazily and attaching `self.git_repo`.
    fn ensure_commit_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<CommitPanel> {
        if let Some((panel, _)) = &self.commit_panel {
            return panel.clone();
        }
        let panel = cx.new(CommitPanel::new);
        let repo = self.git_repo.clone();
        let worktree_id = self.active_worktree_id();
        let ai_sink = self.ai_commit_message_sink.clone();
        panel.update(cx, |panel, cx| {
            panel.set_ai_message_sink(ai_sink);
            panel.attach_repo_for_worktree(worktree_id, repo, cx);
        });
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |this, _panel, event: &CommitPanelEvent, window, cx| {
                this.handle_commit_panel_event(event, window, cx);
            },
        );
        self.commit_panel = Some((panel.clone(), subscription));
        panel
    }

    fn handle_commit_panel_event(
        &mut self,
        event: &CommitPanelEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            CommitPanelEvent::CloseRequested => {
                self.close_commit_panel(window, cx);
            }
            CommitPanelEvent::Committed(summary) => {
                self.close_commit_panel(window, cx);
                self.refresh_open_editors_git(cx);
                self.set_notice(
                    StatusKind::Info,
                    format!("Committed {}: {}", summary.short_id(), summary.summary),
                    cx,
                );
            }
            CommitPanelEvent::CommittedAndPushed(outcome) => {
                self.close_commit_panel(window, cx);
                self.refresh_open_editors_git(cx);
                match &outcome.push_result {
                    Ok(_) => self.set_notice(
                        StatusKind::Info,
                        format!(
                            "Committed & pushed {}: {}",
                            outcome.commit.short_id(),
                            outcome.commit.summary
                        ),
                        cx,
                    ),
                    Err(push_err) => self.set_notice(
                        StatusKind::Warning,
                        format!(
                            "Committed {}, push failed: {push_err}",
                            outcome.commit.short_id()
                        ),
                        cx,
                    ),
                }
            }
            CommitPanelEvent::StatusUpdated {
                worktree_id,
                branch,
                entries,
                ..
            } => {
                if worktree_id.as_ref() != self.active_worktree_id().as_ref() {
                    return;
                }
                if !branch.is_empty() && self.status_bar.git_branch != *branch {
                    self.status_bar.git_branch.clone_from(branch);
                }
                let epoch = self
                    .pinned_changed_files
                    .reset_for_worktree(worktree_id.clone());
                let _applied = self.pinned_changed_files.apply_status(
                    worktree_id.as_ref(),
                    epoch,
                    entries.clone(),
                );
                self.sync_batch_review_files(cx);
                cx.notify();
            }
            CommitPanelEvent::OpenFile(rel_path) => {
                self.close_commit_panel(window, cx);
                self.open_path(Path::new(rel_path), None, window, cx);
            }
            CommitPanelEvent::OpenDiff(rel_path) => {
                self.close_commit_panel(window, cx);
                self.open_changes_for(rel_path, window, cx);
            }
        }
    }

    /// GPUI action handler for `ToggleCommitPanel` (`Cmd+K` / `Ctrl+K`).
    pub(super) fn toggle_commit_panel_action(
        &mut self,
        _: &ToggleCommitPanel,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.toggle_commit_panel(window, cx);
    }

    /// Toggles the `Cmd+K` Commit modal overlay.
    pub fn toggle_commit_panel(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.commit_panel_open {
            self.close_commit_panel(window, cx);
        } else {
            self.open_commit_panel(window, cx);
        }
    }

    /// Opens the `Cmd+K` Commit modal overlay and refreshes Git status in the background.
    pub fn open_commit_panel(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let panel = self.ensure_commit_panel(window, cx);
        self.close_completion_popup(cx);
        self.close_parameter_info(cx);
        self.branches_popup_open = false;
        self.commit_panel_open = true;
        self.ex_line = None;
        self.keymap.reset();
        self.chord_hint = None;
        panel.update(cx, |panel, cx| {
            panel.refresh(cx);
            panel.focus_message(window, cx);
        });
        cx.notify();
    }

    /// Closes the `Cmd+K` Commit modal overlay and restores focus to the active editor.
    pub fn close_commit_panel(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.commit_panel_open {
            return;
        }
        self.commit_panel_open = false;
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    /// Refreshes the Commit panel when the *Commit* left dock (`Alt+0`) is opened.
    pub(super) fn refresh_commit_dock(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.dock_layout.left_open == Some(DockToolId::Commit) {
            let panel = self.ensure_commit_panel(window, cx);
            panel.update(cx, CommitPanel::refresh);
        }
    }

    /// Refreshes the Commit panel after a file save when it is visible.
    pub(super) fn on_git_file_saved(&mut self, cx: &mut Context<'_, Self>) {
        if (self.commit_panel_open || self.dock_layout.left_open == Some(DockToolId::Commit))
            && let Some((panel, _)) = &self.commit_panel
        {
            panel.update(cx, CommitPanel::refresh);
        }
    }

    /// Intercepts capture-phase keys while the Commit modal is open.
    ///
    /// Returns `true` when `handle_key_capture` should stop here (either consuming `Cmd+Shift+K`
    /// / `Ctrl+Shift+K` to toggle closed, or letting the focused [`CommitPanel`] receive the key
    /// unhindered).
    pub(super) fn handle_commit_panel_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.commit_panel_open {
            return false;
        }
        let mods = &keystroke.modifiers;
        let primary = if cfg!(target_os = "macos") {
            mods.platform && !mods.control && !mods.alt
        } else {
            mods.control && !mods.platform && !mods.alt
        };
        if primary && keystroke.key == "k" && mods.shift {
            self.close_commit_panel(window, cx);
            cx.stop_propagation();
            return true;
        }
        // Let the focused CommitPanel receive all other keys (message typing, Tab, Esc, Cmd+Enter).
        true
    }

    /// Renders the `Cmd+K` Commit modal overlay when open.
    pub(super) fn render_commit_overlay(&self) -> Option<Div> {
        if !self.commit_panel_open {
            return None;
        }
        let (panel, _) = self.commit_panel.as_ref()?;
        Some(div().absolute().inset_0().child(panel.clone()))
    }

    /// Returns the *Git Branches* popup entity, creating it lazily and attaching `self.git_repo`.
    fn ensure_branches_popup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<BranchesPopup> {
        if let Some((popup, _)) = &self.branches_popup {
            return popup.clone();
        }
        let popup = cx.new(BranchesPopup::new);
        let repo = self.git_repo.clone();
        let weak_shell = cx.weak_entity();
        popup.update(cx, |popup, cx| {
            popup.attach_repo(repo, cx);
            popup.set_unsaved_files_check(Rc::new(move |app| {
                weak_shell
                    .read_with(app, |shell, _| shell.dirty_document_labels())
                    .unwrap_or_default()
            }));
        });
        let subscription = cx.subscribe_in(
            &popup,
            window,
            |this, _popup, event: &BranchesPopupEvent, window, cx| {
                this.handle_branches_popup_event(event, window, cx);
            },
        );
        self.branches_popup = Some((popup.clone(), subscription));
        popup
    }

    fn handle_branches_popup_event(
        &mut self,
        event: &BranchesPopupEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            BranchesPopupEvent::CloseRequested => {
                self.close_branches_popup(window, cx);
            }
            BranchesPopupEvent::BranchChanged {
                head,
                files_changed,
            } => {
                self.handle_branch_changed(head, *files_changed, window, cx);
            }
            BranchesPopupEvent::RemoteUpdated { summary } => {
                self.set_notice(StatusKind::Info, summary.clone(), cx);
            }
            BranchesPopupEvent::UpdateAllRequested => {
                self.close_branches_popup(window, cx);
                self.pull_main_from_status_bar(cx);
            }
        }
    }

    /// GPUI action handler for `ToggleBranchesPopup`.
    pub(super) fn toggle_branches_popup_action(
        &mut self,
        _: &ToggleBranchesPopup,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.toggle_branches_popup(window, cx);
    }

    /// Toggles the *Git Branches* popup overlay.
    pub fn toggle_branches_popup(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.branches_popup_open {
            self.close_branches_popup(window, cx);
        } else {
            self.open_branches_popup(window, cx);
        }
    }

    /// Opens the *Git Branches* popup, focuses the filter input, and refreshes branches in the
    /// background.
    pub fn open_branches_popup(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.open_branches_popup_for_repo(None, window, cx);
    }

    /// Opens the *Git Branches* popup focused on a specific repository index in multi-repo
    /// workspaces (or auto-selects the repository matching the active file when `None`).
    pub fn open_branches_popup_for_repo(
        &mut self,
        repo_index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let repo = self.ensure_git_repo_attached(cx);
        let preferred_idx = repo_index.unwrap_or_else(|| self.preferred_workspace_repo_index());
        let repos_snapshot = self.workspace_git_repos.clone();
        let popup = self.ensure_branches_popup(window, cx);
        self.close_completion_popup(cx);
        self.close_parameter_info(cx);
        self.commit_panel_open = false;
        self.branches_popup_open = true;
        self.ex_line = None;
        self.keymap.reset();
        self.chord_hint = None;
        popup.update(cx, |popup, cx| {
            if repos_snapshot.is_empty() {
                popup.attach_repo(repo, cx);
            } else {
                popup.set_workspace_repos(repos_snapshot, preferred_idx, cx);
            }
            popup.open(window, cx);
        });
        cx.notify();
    }

    /// Closes the *Git Branches* popup and restores focus to the active editor.
    pub fn close_branches_popup(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.branches_popup_open {
            return;
        }
        self.branches_popup_open = false;
        if let Some((popup, _)) = &self.branches_popup {
            popup.update(cx, BranchesPopup::close);
        }
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    /// Intercepts capture-phase keys while the *Git Branches* popup is open.
    pub(super) fn handle_branches_popup_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.branches_popup_open {
            return false;
        }
        let mods = &keystroke.modifiers;
        let toggle_shortcut = if cfg!(target_os = "macos") {
            (mods.control && !mods.platform && !mods.alt && !mods.shift && keystroke.key == "v")
                || (mods.platform
                    && mods.shift
                    && !mods.control
                    && !mods.alt
                    && (keystroke.key == "`" || keystroke.key == "~"))
        } else {
            (mods.alt && !mods.platform && !mods.control && !mods.shift && keystroke.key == "`")
                || (mods.control
                    && mods.shift
                    && !mods.platform
                    && !mods.alt
                    && (keystroke.key == "`" || keystroke.key == "~"))
        };
        if toggle_shortcut {
            self.close_branches_popup(window, cx);
            cx.stop_propagation();
            return true;
        }
        // Let the focused BranchesPopup receive all other keys (filter typing, Up/Down, Enter, Esc).
        true
    }

    /// Renders the *Git Branches* popup overlay when open.
    pub(super) fn render_branches_overlay(&self) -> Option<Div> {
        if !self.branches_popup_open {
            return None;
        }
        let (popup, _) = self.branches_popup.as_ref()?;
        Some(div().absolute().inset_0().child(popup.clone()))
    }

    fn handle_branch_changed(
        &mut self,
        head: &HeadState,
        files_changed: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let changed_idx = self
            .branches_popup
            .as_ref()
            .map_or(0, |(popup, _)| popup.read(cx).active_repo_index());
        let changed_repo_name = self
            .branches_popup
            .as_ref()
            .and_then(|(popup, _)| popup.read(cx).active_repo_name().map(str::to_owned));
        self.close_branches_popup(window, cx);
        let formatted_head = Self::format_head_state(head);
        if let Some(entry) = self.workspace_git_repos.get_mut(changed_idx) {
            entry.branch.clone_from(&formatted_head);
        }
        if self.workspace_git_repos.len() >= 2 {
            if let Some(summary) = self.format_workspace_branch_summary(changed_idx) {
                self.status_bar.git_branch = summary;
            }
        } else {
            self.status_bar.git_branch = formatted_head;
            self.worktree_bar.set_active_branch(head.label());
        }
        self.refresh_open_editors_git(cx);
        if let Some((panel, _)) = &self.commit_panel {
            panel.update(cx, CommitPanel::refresh);
        }
        if files_changed {
            self.reload_clean_open_files_from_disk(cx);
            self.load_project(cx);
        }
        let notice = if self.workspace_git_repos.len() >= 2
            && let Some(repo_name) = changed_repo_name
        {
            format!("{repo_name}: switched to branch {}", head.label())
        } else {
            format!("Switched to branch {}", head.label())
        };
        self.set_notice(StatusKind::Info, notice, cx);
    }

    /// Asynchronously reads all unmodified (`!is_dirty`) path-backed open documents from disk
    /// and updates changed buffers cleanly without marking them dirty.
    pub(super) fn reload_clean_open_files_from_disk(&mut self, cx: &mut Context<'_, Self>) {
        let targets: Vec<(PathBuf, PathBuf, u64)> = self
            .doc_states
            .iter()
            .filter_map(|(key, doc)| {
                let disk_path = doc.path.as_ref()?.clone();
                let buf = self.documents.get(key)?;
                if doc.is_dirty(buf.version().as_u64()) {
                    return None;
                }
                Some((key.clone(), disk_path, doc.generation()))
            })
            .collect();
        if targets.is_empty() {
            return;
        }

        let job = cx.background_executor().spawn(async move {
            targets
                .into_iter()
                .map(|(key, disk_path, generation)| {
                    let disk_state = match std::fs::read_to_string(&disk_path) {
                        Ok(text) => DiskFileReload::Content(text),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            DiskFileReload::Missing
                        }
                        Err(err) => DiskFileReload::Error(err.to_string()),
                    };
                    (key, generation, disk_state)
                })
                .collect::<Vec<_>>()
        });

        self.branch_reload_task = Some(cx.spawn(async move |this, cx| {
            let results = job.await;
            let _ignored = this.update(cx, |shell, cx| {
                shell.branch_reload_task = None;
                let outcome =
                    apply_reloaded_clean_files(&shell.documents, &mut shell.doc_states, results);
                for key in &outcome.reloaded {
                    shell.sync_dirty_flag(key);
                    if let Some(buffer) = shell.documents.get(key) {
                        for pane in shell.panes.values() {
                            for editor in pane.editors.values() {
                                if editor.read(cx).shared_buffer().same_document(buffer) {
                                    editor.update(cx, EditorView::sync_reloaded_buffer);
                                }
                            }
                            for entry in pane.markdown_previews.values() {
                                if entry.preview.read(cx).shared_buffer().same_document(buffer) {
                                    entry
                                        .preview
                                        .update(cx, MarkdownPreviewView::refresh_if_needed);
                                }
                            }
                        }
                    }
                }
                if !outcome.reloaded.is_empty() {
                    shell.refresh_analysis(Duration::ZERO, cx);
                }
                if !outcome.missing.is_empty() {
                    let names: Vec<String> = outcome
                        .missing
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect();
                    shell.set_notice(
                        StatusKind::Warning,
                        format!("File(s) absent on current branch: {}", names.join(", ")),
                        cx,
                    );
                } else if let Some(first_err) = outcome.errors.first() {
                    shell.set_notice(
                        StatusKind::Warning,
                        format!(
                            "Could not reload {}: {}",
                            first_err.0.display(),
                            first_err.1
                        ),
                        cx,
                    );
                }
                cx.notify();
            });
        }));
    }

    /// Renders the left *Commit* dock (`⌘9` / `Alt+9`) with live `gix` status and a
    /// `Commit… (⌘⇧K)` / `Commit… (Ctrl+Shift+K)` button.
    /// button.
    #[allow(
        clippy::too_many_lines,
        reason = "renders Commit dock header, Changes / Unversioned Files groups, toolbar, and inline commit footer"
    )]
    pub(super) fn render_commit_dock(
        &self,
        island: Div,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let theme = cx.global::<KovaTheme>().clone();
        let cp = ControlPalette::from_theme(&theme);
        let entries = self
            .commit_panel
            .as_ref()
            .map(|(panel, _)| panel.read(cx).model().entries().to_vec())
            .unwrap_or_default();
        let detail = if self.git_repo.is_some() {
            format!("{} changed", entries.len())
        } else {
            "No repo".to_owned()
        };

        let mut list = div()
            .id("commit-dock-files-scroll")
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .p(px(6.0))
            .gap(px(2.0));

        if self.git_repo.is_none() {
            list = list.child(
                div()
                    .p(px(8.0))
                    .text_size(px(12.0))
                    .text_color(p.text_muted)
                    .child("Open a Git repository to view changes."),
            );
        } else if entries.is_empty() {
            list = list.child(
                div()
                    .p(px(8.0))
                    .text_size(px(12.0))
                    .text_color(p.text_muted)
                    .child("Working tree clean."),
            );
        } else {
            let tracked: Vec<(usize, &kova_tools::git::FileStatus)> = entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.display_kind() != ChangeKind::Untracked)
                .collect();
            let untracked: Vec<(usize, &kova_tools::git::FileStatus)> = entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.display_kind() == ChangeKind::Untracked)
                .collect();

            if !tracked.is_empty() {
                list = list.child(self.render_commit_group_header(
                    "Changes",
                    &tracked,
                    self.commit_changes_collapsed,
                    true,
                    &cp,
                    p,
                    cx,
                ));
                if !self.commit_changes_collapsed {
                    for (idx, entry) in tracked {
                        list = list
                            .child(Self::render_commit_dock_row(idx, entry, &theme, &cp, p, cx));
                    }
                }
            }
            if !untracked.is_empty() {
                list = list.child(self.render_commit_group_header(
                    "Unversioned Files",
                    &untracked,
                    self.commit_unversioned_collapsed,
                    false,
                    &cp,
                    p,
                    cx,
                ));
                if !self.commit_unversioned_collapsed {
                    for (idx, entry) in untracked {
                        list = list
                            .child(Self::render_commit_dock_row(idx, entry, &theme, &cp, p, cx));
                    }
                }
            }
        }

        let (staged_count, can_commit, ai_generating, msg_before, msg_after, commit_error) = self
            .commit_panel
            .as_ref()
            .map(|(panel, _)| {
                let model = panel.read(cx).model();
                let (before, after) = model.message().split_at_cursor();
                (
                    model.staged_count(),
                    model.can_commit()
                        || (self.commit_dock_amend && !model.message().text().trim().is_empty()),
                    model.is_ai_generating(),
                    before.to_owned(),
                    after.to_owned(),
                    model.error().map(str::to_owned),
                )
            })
            .unwrap_or_default();
        let commit_variant = if can_commit {
            PluginVariant::Primary
        } else {
            PluginVariant::Muted
        };

        let island = island
            .child(Self::dock_header("Commit", detail, p))
            .child(self.render_commit_dock_tabs(p, cx));
        if self.commit_dock_tab == CommitDockTab::Log
            && let Some(log) = self.render_git_log_body()
        {
            return island.child(log);
        }
        island
            .child(Self::render_commit_dock_toolbar(staged_count, &cp, p, cx))
            .child(list)
            .child(self.render_commit_dock_footer(
                &msg_before,
                &msg_after,
                commit_error.as_deref(),
                ai_generating,
                commit_variant,
                &cp,
                p,
                cx,
            ))
    }

    fn render_commit_dock_toolbar(
        staged_count: usize,
        cp: &ControlPalette,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        div()
            .flex_none()
            .px(px(6.0))
            .py(px(4.0))
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child(format!("{staged_count} staged")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        Button::ghost("Stage All", PluginVariant::Muted)
                            .render("dock-git-stage-all", cp)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                let panel = this.ensure_commit_panel(window, cx);
                                panel.update(cx, CommitPanel::stage_all);
                            })),
                    )
                    .child(
                        Button::ghost("Unstage", PluginVariant::Muted)
                            .render("dock-git-unstage-all", cp)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                let panel = this.ensure_commit_panel(window, cx);
                                panel.update(cx, CommitPanel::unstage_all);
                            })),
                    ),
            )
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "renders IntelliJ-style inline Commit message box, Amend toggle, AI message, and Commit / Commit & Push buttons"
    )]
    fn render_commit_dock_footer(
        &self,
        msg_before: &str,
        msg_after: &str,
        commit_error: Option<&str>,
        ai_generating: bool,
        commit_variant: PluginVariant,
        cp: &ControlPalette,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let focused = self.commit_dock_message_focused;
        let is_empty = msg_before.is_empty() && msg_after.is_empty();
        let placeholder = if cfg!(target_os = "macos") {
            "Commit message (⌘↵ to commit)"
        } else {
            "Commit message (Ctrl+↵ to commit)"
        };
        let msg_content = if is_empty && !focused {
            div()
                .text_size(px(11.5))
                .text_color(p.text_muted)
                .child(placeholder)
        } else {
            let caret = if focused { "▏" } else { "" };
            div()
                .text_size(px(11.5))
                .text_color(p.text_primary)
                .child(format!("{msg_before}{caret}{msg_after}"))
        };

        let amend = self.commit_dock_amend;
        let (amend_bg, amend_border) = if amend {
            (cp.primary.background, cp.primary.border)
        } else {
            (cp.input, cp.border)
        };

        div()
            .flex_none()
            .p(px(8.0))
            .border_t_1()
            .border_color(p.border_subtle)
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0))
                    .child(
                        div()
                            .id("dock-git-amend")
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.toggle_commit_dock_amend(window, cx);
                                }),
                            )
                            .child(
                                div()
                                    .size(px(13.0))
                                    .rounded(px(3.0))
                                    .border_1()
                                    .border_color(amend_border)
                                    .bg(amend_bg)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(9.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(cp.primary.foreground)
                                    .child(if amend { "✓" } else { "" }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(if amend {
                                        p.text_primary
                                    } else {
                                        p.text_secondary
                                    })
                                    .child("Amend"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                Button::ghost(
                                    if ai_generating { "✦ …" } else { "✦ AI" },
                                    PluginVariant::Muted,
                                )
                                .render("dock-git-ai-msg", cp)
                                .on_click(cx.listener(
                                    |this, _: &ClickEvent, window, cx| {
                                        let panel = this.ensure_commit_panel(window, cx);
                                        panel.update(cx, CommitPanel::request_ai_message);
                                    },
                                )),
                            )
                            .child(
                                Button::ghost("↻", PluginVariant::Muted)
                                    .render("dock-git-refresh", cp)
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        let panel = this.ensure_commit_panel(window, cx);
                                        panel.update(cx, CommitPanel::refresh);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("dock-git-message-input")
                    .w_full()
                    .min_h(px(68.0))
                    .max_h(px(110.0))
                    .overflow_hidden()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(p.input)
                    .border_1()
                    .border_color(if focused {
                        p.border_focus
                    } else {
                        p.border_island
                    })
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            drop(this.ensure_commit_panel(window, cx));
                            this.commit_dock_message_focused = true;
                            window.focus(&this.focus_handle);
                            cx.notify();
                        }),
                    )
                    .child(msg_content),
            )
            .children(commit_error.map(|err| {
                div()
                    .px(px(6.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(cp.danger.subtle_bg)
                    .border_1()
                    .border_color(cp.danger.border)
                    .text_size(px(10.5))
                    .text_color(cp.danger.subtle_fg)
                    .child(err.to_owned())
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Button::new(if amend { "Amend" } else { "Commit" }, commit_variant)
                            .render("dock-git-commit", cp)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.submit_commit_dock(false, window, cx);
                            })),
                    )
                    .child(
                        Button::ghost(
                            if amend {
                                "Amend & Push"
                            } else {
                                "Commit & Push"
                            },
                            commit_variant,
                        )
                        .render("dock-git-commit-push", cp)
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, window, cx| {
                                this.submit_commit_dock(true, window, cx);
                            },
                        )),
                    ),
            )
    }

    /// Toggles `Amend` mode in the left Commit dock and preloads the last commit message when
    /// the message box is empty.
    fn toggle_commit_dock_amend(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.commit_dock_amend = !self.commit_dock_amend;
        if self.commit_dock_amend {
            let panel = self.ensure_commit_panel(window, cx);
            let is_empty = panel.read(cx).model().message().text().trim().is_empty();
            if is_empty
                && let Some(repo) = self.git_repo.as_deref()
                && let Ok(out) = std::process::Command::new("git")
                    .arg("-C")
                    .arg(repo.workdir())
                    .args(["log", "-1", "--pretty=%B"])
                    .output()
                && out.status.success()
            {
                let last_msg = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if !last_msg.is_empty() {
                    panel.update(cx, |p, cx| {
                        p.model_mut().message_mut().set_text(last_msg);
                        cx.notify();
                    });
                }
            }
        }
        cx.notify();
    }

    /// Submits a Commit (or Amend) directly from the left Commit dock without opening a modal.
    pub(super) fn submit_commit_dock(
        &mut self,
        push: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let panel = self.ensure_commit_panel(window, cx);
        if !self.commit_dock_amend {
            let ready = panel.read(cx).model().can_commit();
            if !ready {
                let staged = panel.read(cx).model().staged_count();
                let msg = if staged == 0 {
                    "Select at least one file to commit"
                } else {
                    "Enter a commit message"
                };
                self.set_notice(StatusKind::Warning, msg.to_owned(), cx);
                self.commit_dock_message_focused = true;
                window.focus(&self.focus_handle);
                cx.notify();
                return;
            }
            if push {
                panel.update(cx, CommitPanel::commit_and_push);
            } else {
                panel.update(cx, CommitPanel::commit_staged);
            }
            return;
        }

        let message = panel.read(cx).model().message().text().trim().to_owned();
        if message.is_empty() {
            self.set_notice(
                StatusKind::Warning,
                "Enter a commit message before amending".to_owned(),
                cx,
            );
            return;
        }
        let Some(root) = self.git_repo.as_deref().map(|r| r.workdir().to_path_buf()) else {
            return;
        };
        let bg = cx.background_executor().clone();
        let task = bg.spawn(async move {
            let amend_out = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["commit", "--amend", "-m", &message])
                .output()
                .map_err(|e| e.to_string())?;
            if !amend_out.status.success() {
                return Err(String::from_utf8_lossy(&amend_out.stderr).trim().to_owned());
            }
            if push {
                let push_out = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&root)
                    .args(["push", "--force-with-lease"])
                    .output()
                    .map_err(|e| e.to_string())?;
                if !push_out.status.success() {
                    return Err(format!(
                        "Amended locally, push failed: {}",
                        String::from_utf8_lossy(&push_out.stderr).trim()
                    ));
                }
            }
            Ok(())
        });
        cx.spawn(async move |this, cx| {
            let res = task.await;
            drop(this.update(cx, |shell, cx| {
                match res {
                    Ok(()) => {
                        shell.commit_dock_amend = false;
                        if let Some((panel, _)) = &shell.commit_panel {
                            panel.update(cx, |p, cx| {
                                p.model_mut().message_mut().clear();
                                p.refresh(cx);
                            });
                        }
                        shell.set_notice(
                            StatusKind::Info,
                            if push {
                                "Amended commit and pushed".to_owned()
                            } else {
                                "Amended last commit".to_owned()
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        shell.set_notice(StatusKind::Error, format!("Amend failed: {err}"), cx);
                    }
                }
                cx.notify();
            }));
        })
        .detach();
    }

    /// Handles keyboard input while the inline Commit message box in the left Git dock is focused.
    pub(super) fn handle_commit_dock_message_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.commit_dock_message_focused
            || self.dock_layout.left_open != Some(DockToolId::Commit)
        {
            return false;
        }
        let mods = keystroke.modifiers;
        let key = keystroke.key.as_str();
        if key == "escape" {
            self.commit_dock_message_focused = false;
            cx.notify();
            return true;
        }
        if (mods.platform || mods.control) && key == "enter" {
            self.submit_commit_dock(mods.shift, window, cx);
            return true;
        }
        if mods.platform || mods.control || mods.alt {
            return false;
        }
        let panel = self.ensure_commit_panel(window, cx);
        let text = keystroke.key_char.as_deref();
        let edited = panel.update(cx, |panel, cx| {
            let changed = match text {
                Some(t) if !t.is_empty() && key != "enter" && !t.chars().any(char::is_control) => {
                    panel.model_mut().message_mut().insert(t)
                }
                _ => panel.model_mut().message_mut().handle_named_key(key),
            };
            if changed {
                panel.model_mut().set_error(None);
                cx.notify();
            }
            changed
        });
        if edited {
            cx.notify();
        }
        true
    }

    /// Rolls back a single modified/untracked file in the working tree (creating a Shadow
    /// Checkpoint first so it can always be undone).
    pub(super) fn rollback_changed_file(
        &mut self,
        rel_path: &str,
        is_untracked: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(root) = self.git_repo.as_deref().map(|r| r.workdir().to_path_buf()) else {
            return;
        };
        drop(kova_tools::git::create_shadow_checkpoint(
            &root,
            &format!("Before rollback ({rel_path})"),
        ));
        let target = root.join(rel_path);
        let res = if is_untracked {
            std::fs::remove_file(&target).map_err(|e| e.to_string())
        } else {
            drop(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&root)
                    .args(["reset", "HEAD", "--", rel_path])
                    .output(),
            );
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["checkout", "--", rel_path])
                .output()
                .map_err(|e| e.to_string());
            match out {
                Ok(o) if o.status.success() => Ok(()),
                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_owned()),
                Err(e) => Err(e),
            }
        };
        match res {
            Ok(()) => {
                self.after_git_write(window, cx);
                self.set_notice(StatusKind::Info, format!("Rolled back {rel_path}"), cx);
            }
            Err(err) => {
                self.set_notice(
                    StatusKind::Error,
                    format!("Rollback failed for {rel_path}: {err}"),
                    cx,
                );
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "renders IntelliJ-style collapsible Changes / Unversioned Files group header with tri-state checkbox"
    )]
    fn render_commit_group_header(
        &self,
        title: &'static str,
        group_entries: &[(usize, &kova_tools::git::FileStatus)],
        collapsed: bool,
        is_tracked_group: bool,
        cp: &ControlPalette,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> gpui::Stateful<Div> {
        let _ = self;
        let count = group_entries.len();
        let staged_in_group = group_entries
            .iter()
            .filter(|(_, e)| CheckState::from_status(e) != CheckState::Unchecked)
            .count();
        let all_checked = count > 0 && staged_in_group == count;
        let some_checked = staged_in_group > 0 && staged_in_group < count;
        let (box_bg, box_border, glyph) = if all_checked {
            (cp.primary.background, cp.primary.border, "✓")
        } else if some_checked {
            (cp.primary.background, cp.primary.border, "–")
        } else {
            (cp.input, cp.border, "")
        };
        let indices: Vec<usize> = group_entries.iter().map(|(idx, _)| *idx).collect();
        let target_stage = !all_checked;
        let count_label = if count == 1 {
            "1 file".to_owned()
        } else {
            format!("{count} files")
        };
        let header_id = if is_tracked_group {
            "dock-git-group-changes"
        } else {
            "dock-git-group-unversioned"
        };
        let chk_id = if is_tracked_group {
            "dock-git-group-chk-changes"
        } else {
            "dock-git-group-chk-unversioned"
        };

        div()
            .id(header_id)
            .h(px(24.0))
            .w_full()
            .px(px(4.0))
            .mt(px(2.0))
            .rounded(px(4.0))
            .flex()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if is_tracked_group {
                    this.commit_changes_collapsed = !this.commit_changes_collapsed;
                } else {
                    this.commit_unversioned_collapsed = !this.commit_unversioned_collapsed;
                }
                cx.notify();
            }))
            .child(
                div()
                    .w(px(12.0))
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(p.text_muted)
                    .child(if collapsed { "▸" } else { "▾" }),
            )
            .child(
                div()
                    .id(chk_id)
                    .size(px(14.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(box_border)
                    .bg(box_bg)
                    .text_size(px(9.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(cp.primary.foreground)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        let panel = this.ensure_commit_panel(window, cx);
                        panel.update(cx, |panel, cx| {
                            for &row_idx in &indices {
                                let checked = panel
                                    .model()
                                    .check_state(row_idx)
                                    .is_some_and(|st| st != CheckState::Unchecked);
                                if checked != target_stage {
                                    panel.toggle_row(row_idx, cx);
                                }
                            }
                        });
                    }))
                    .child(glyph),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_primary)
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child(count_label),
            )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders checkbox, status-colored filename, muted parent dir, and inline rollback button"
    )]
    fn render_commit_dock_row(
        idx: usize,
        entry: &kova_tools::git::FileStatus,
        theme: &KovaTheme,
        cp: &ControlPalette,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> gpui::Stateful<Div> {
        let check = CheckState::from_status(entry);
        let kind = entry.display_kind();
        let name_color = match kind {
            ChangeKind::Added => crate::theme::hsla_from_rgba(theme.gutter().git_added),
            ChangeKind::Untracked => crate::theme::hsla_from_rgba(theme.gutter().git_deleted),
            ChangeKind::Modified | ChangeKind::Renamed => {
                crate::theme::hsla_from_rgba(theme.gutter().git_modified)
            }
            ChangeKind::Deleted | ChangeKind::Conflicted => {
                crate::theme::hsla_from_rgba(theme.gutter().git_deleted)
            }
        };
        let (file_name, parent_dir) = match entry.path.rsplit_once('/') {
            Some((dir, file)) => (file.to_owned(), Some(dir.to_owned())),
            None => (entry.path.clone(), None),
        };
        let rel = entry.path.clone();
        let rollback_rel = entry.path.clone();
        let is_untracked = kind == ChangeKind::Untracked;
        let (box_bg, box_border) = match check {
            CheckState::Checked | CheckState::Partial => (cp.primary.background, cp.primary.border),
            CheckState::Unchecked => (cp.input, cp.border),
        };
        div()
            .id(SharedString::from(format!("dock-git-row-{idx}")))
            .h(px(23.0))
            .w_full()
            .pl(px(18.0))
            .pr(px(4.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .rounded(px(4.0))
            .hover(|s| s.bg(p.hover))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.commit_dock_message_focused = false;
                this.open_changes_for(&rel, window, cx);
            }))
            .child(
                div()
                    .id(SharedString::from(format!("dock-git-chk-{idx}")))
                    .size(px(14.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(box_border)
                    .bg(box_bg)
                    .text_size(px(9.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(cp.primary.foreground)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        let panel = this.ensure_commit_panel(window, cx);
                        panel.update(cx, |panel, cx| panel.toggle_row(idx, cx));
                    }))
                    .child(check.glyph()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.0))
                            .text_color(name_color)
                            .child(file_name),
                    )
                    .children(parent_dir.map(|dir| {
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(11.0))
                            .text_color(p.text_muted)
                            .child(dir)
                    })),
            )
            .child(
                div()
                    .id(SharedString::from(format!("dock-git-rollback-{idx}")))
                    .flex_none()
                    .w(px(18.0))
                    .h(px(18.0))
                    .rounded(px(3.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .hover(move |s| s.bg(p.active).text_color(p.text_primary))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.rollback_changed_file(&rollback_rel, is_untracked, window, cx);
                    }))
                    .child("↩"),
            )
    }
}

enum DiskFileReload {
    Content(String),
    Missing,
    Error(String),
}

#[derive(Default)]
struct ReloadFilesOutcome {
    reloaded: Vec<PathBuf>,
    missing: Vec<PathBuf>,
    errors: Vec<(PathBuf, String)>,
}

fn apply_reloaded_clean_files(
    documents: &HashMap<PathBuf, SharedBuffer>,
    doc_states: &mut HashMap<PathBuf, DocumentState>,
    results: Vec<(PathBuf, u64, DiskFileReload)>,
) -> ReloadFilesOutcome {
    let mut outcome = ReloadFilesOutcome::default();
    for (key, expected_gen, disk_state) in results {
        let Some(buffer) = documents.get(&key) else {
            continue;
        };
        let Some(doc) = doc_states.get_mut(&key) else {
            continue;
        };
        if doc.generation() != expected_gen || doc.is_dirty(buffer.version().as_u64()) {
            continue;
        }
        match disk_state {
            DiskFileReload::Content(text) => {
                if buffer.snapshot().text() == text {
                    continue;
                }
                if let Ok(new_version) = buffer.reset_to_text(&text) {
                    let path = doc.path.clone();
                    doc.reset_for(path, new_version.as_u64(), false);
                    outcome.reloaded.push(key);
                }
            }
            DiskFileReload::Missing => outcome.missing.push(key),
            DiskFileReload::Error(err) => outcome.errors.push((key, err)),
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use kova_buffer::Buffer;

    #[test]
    fn reload_clean_open_files_updates_clean_buffers_and_preserves_dirty_ones() {
        let clean_key = PathBuf::from("src/Main.java");
        let dirty_key = PathBuf::from("src/Dirty.java");
        let missing_key = PathBuf::from("src/RemovedOnBranch.java");

        let clean_buf = SharedBuffer::new(Buffer::from_text("class Main { int a = 1; }\n"));
        let dirty_buf = SharedBuffer::new(Buffer::from_text("class Dirty {}\n"));
        let missing_buf = SharedBuffer::new(Buffer::from_text("class Old {}\n"));

        let mut doc_states = HashMap::new();
        let clean_doc = DocumentState::opened(
            Some(PathBuf::from("/repo/src/Main.java")),
            clean_buf.version().as_u64(),
            false,
        );
        let clean_gen = clean_doc.generation();
        doc_states.insert(clean_key.clone(), clean_doc);

        let dirty_doc = DocumentState::opened(
            Some(PathBuf::from("/repo/src/Dirty.java")),
            dirty_buf.version().as_u64(),
            false,
        );
        let dirty_gen = dirty_doc.generation();
        doc_states.insert(dirty_key.clone(), dirty_doc);
        // Simulate an in-memory edit making Dirty.java dirty.
        dirty_buf
            .apply_edit(0..0, "// unsaved\n")
            .expect("edit succeeds");

        let missing_doc = DocumentState::opened(
            Some(PathBuf::from("/repo/src/RemovedOnBranch.java")),
            missing_buf.version().as_u64(),
            false,
        );
        let missing_gen = missing_doc.generation();
        doc_states.insert(missing_key.clone(), missing_doc);

        let mut documents = HashMap::new();
        documents.insert(clean_key.clone(), clean_buf.clone());
        documents.insert(dirty_key.clone(), dirty_buf.clone());
        documents.insert(missing_key.clone(), missing_buf);

        let outcome = apply_reloaded_clean_files(
            &documents,
            &mut doc_states,
            vec![
                (
                    clean_key.clone(),
                    clean_gen,
                    DiskFileReload::Content("class Main { int b = 2; }\n".to_owned()),
                ),
                (
                    dirty_key.clone(),
                    dirty_gen,
                    DiskFileReload::Content("class Dirty { /* disk */ }\n".to_owned()),
                ),
                (missing_key.clone(), missing_gen, DiskFileReload::Missing),
            ],
        );

        assert_eq!(outcome.reloaded, vec![clean_key.clone()]);
        assert_eq!(outcome.missing, vec![missing_key]);
        assert_eq!(outcome.errors, Vec::new());

        // Clean buffer updated and remains completely clean on both SharedBuffer and DocumentState.
        assert_eq!(clean_buf.snapshot().text(), "class Main { int b = 2; }\n");
        assert!(!clean_buf.is_dirty());
        assert!(
            !doc_states
                .get(&clean_key)
                .expect("doc state")
                .is_dirty(clean_buf.version().as_u64())
        );

        // Dirty buffer was NOT overwritten.
        assert_eq!(dirty_buf.snapshot().text(), "// unsaved\nclass Dirty {}\n");
        assert!(
            doc_states
                .get(&dirty_key)
                .expect("doc state")
                .is_dirty(dirty_buf.version().as_u64())
        );
    }
}
