//! Per-worktree live editor restoration, `Code | Diff` toggle, and pinned tab-bar Run/Debug
//! widget for [`WorkspaceShell`] (`KOVA-099`).
//!
//! Consumes KOVA-092's [`ActiveWorkspaceContext`] without reimplementing `ProjectId`/`WorktreeId`
//! derivation or atomic workspace activation. Switching worktrees restores that worktree's tabs,
//! dirty buffers, cursor/scroll positions, split tree, active document, and run configuration
//! selection while leaving `dock_layout.left_open` and `dock_layout.bottom_open` untouched.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AppContext as _, ClickEvent, Context, Div, FontWeight, InteractiveElement as _, IntoElement,
    MouseButton, MouseDownEvent, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use kova_config::RunConfiguration;
use kova_core::{
    ActiveWorkspaceContext, EditorDocumentKey, EditorDocumentMode, EditorTabKind,
    QueryConsoleState, WorktreeContextKey, WorktreeId,
};

use crate::theme::{KovaTheme, hsla_from_rgba};

use super::build_tools::BuildToolsState;
use super::{
    LastRunTarget, LastTestRun, Palette, PaneState, ProjectRunStatus, WorkspaceShell, play_target,
};
use crate::database::DatabaseResultsModel;
use crate::debugger::DebuggerModel;
use crate::dock::{
    BottomPanelModel, DockToolId, LspStatusState, PaneId, ProjectTreeModel, PullMainState,
    RunDebugWidgetAction, SplitTree, StatusBarPortState, TabBarRunContext, TabBarRunWidgetModel,
    render_run_play_icon, render_stop_icon, render_tool_icon,
};
use crate::document::DocumentState;
use crate::editor::shared::SharedBuffer;
use crate::git::DiffSource;
use crate::test_runner::TestRunnerModel;

/// Live in-memory editor and runtime state preserved for an inactive worktree across switches
/// (`A → B → A`).
pub(super) struct WorktreeLiveSnapshot {
    pub(super) split_tree: SplitTree,
    pub(super) panes: HashMap<PaneId, PaneState>,
    pub(super) active_pane: PaneId,
    pub(super) documents: HashMap<PathBuf, SharedBuffer>,
    pub(super) doc_states: HashMap<PathBuf, DocumentState>,
    pub(super) read_only_docs: HashSet<PathBuf>,
    pub(super) query_consoles: HashMap<PathBuf, QueryConsoleState>,
    pub(super) db_results: DatabaseResultsModel,
    pub(super) db_export_menu_open: bool,
    pub(super) document_modes: HashMap<PathBuf, EditorDocumentMode>,
    pub(super) run_configs: Vec<RunConfiguration>,
    pub(super) last_run: Option<LastRunTarget>,
    pub(super) bottom_panel: BottomPanelModel,
    pub(super) test_runner: TestRunnerModel,
    pub(super) debugger: DebuggerModel,
    pub(super) active_build_run_id: Option<u64>,
    pub(super) active_project_run_id: Option<u64>,
    pub(super) project_run_status: Option<ProjectRunStatus>,
    pub(super) active_port_badge: Option<kova_core::WorktreePortBadge>,
    pub(super) lsp_status: LspStatusState,
    pub(super) run_panel_shows_project: bool,
    pub(super) last_test_run: Option<LastTestRun>,
    pub(super) project_tree: ProjectTreeModel,
    pub(super) git_branch: String,
    pub(super) build_tools: BuildToolsState,
}

impl WorkspaceShell {
    /// Returns the active worktree context key bound to the shell, if any.
    #[must_use]
    pub const fn active_worktree_context(&self) -> Option<&WorktreeContextKey> {
        self.active_worktree.as_ref()
    }

    /// Returns the active [`WorktreeId`], if bound to a worktree context (`KOVA-104`).
    #[must_use]
    pub fn active_worktree_id(&self) -> Option<WorktreeId> {
        self.active_worktree.as_ref().map(|k| k.worktree_id.clone())
    }

    /// Returns `true` when an incoming event's `worktree_id` targets the active worktree.
    pub(super) fn matches_active_worktree(&self, worktree_id: Option<&WorktreeId>) -> bool {
        match (self.active_worktree.as_ref(), worktree_id) {
            (Some(active), Some(id)) => &active.worktree_id == id,
            (None, None) => true,
            _ => false,
        }
    }

    /// Finds the inactive worktree snapshot matching `worktree_id`, if any.
    pub(super) fn snapshot_for_worktree_mut(
        &mut self,
        worktree_id: &WorktreeId,
    ) -> Option<&mut WorktreeLiveSnapshot> {
        self.worktree_snapshots
            .iter_mut()
            .find(|(key, _)| &key.worktree_id == worktree_id)
            .map(|(_, snapshot)| snapshot)
    }

    /// Returns the pinned tab-bar Run/Debug widget model.
    #[must_use]
    pub const fn tab_bar_run_widget(&self) -> &TabBarRunWidgetModel {
        &self.tab_bar_run_widget
    }

    /// Returns the context-scoped [`EditorDocumentKey`] for the currently active tab, if a
    /// worktree context and document are active.
    #[must_use]
    pub fn active_worktree_document_key(&self) -> Option<EditorDocumentKey> {
        let context = self.active_worktree.clone()?;
        let active_tab = self.active_tabs()?.active_tab()?;
        let path = active_tab.path.clone()?;
        Some(match active_tab.kind {
            EditorTabKind::File => EditorDocumentKey::file(context, path),
            EditorTabKind::SqlConsole => EditorDocumentKey::sql_console(context, path),
        })
    }

    /// Returns the active document's `Code` vs `Diff` mode (defaults to [`EditorDocumentMode::Code`]).
    #[must_use]
    pub fn active_document_mode(&self) -> EditorDocumentMode {
        if self.git_view_active() {
            return EditorDocumentMode::Diff;
        }
        self.active_document_key()
            .and_then(|path| self.document_modes.get(&path).copied())
            .unwrap_or(EditorDocumentMode::Code)
    }

    /// Switches the shell's visible editor tabs, splits, dirty buffers, and pinned Run/Debug
    /// widget to `active` (produced by `WorkspaceContexts::activate`).
    ///
    /// Preserves the outgoing worktree's live editor state for later restoration (`A → B → A`) and
    /// explicitly leaves `self.dock_layout.left_open` and `self.dock_layout.bottom_open` unchanged.
    pub fn activate_worktree_context(
        &mut self,
        active: &ActiveWorkspaceContext,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let next_key = WorktreeContextKey::from_active(active);
        // Switch Mini-Herdr active worktree without clearing outgoing tabs, scroll, or output.
        self.mini_herdr.set_active_worktree(next_key.clone());
        // Switch Batch Review active worktree without losing or leaking outgoing comments.
        self.batch_review.set_active_worktree(next_key.clone());
        // Sync active project in Database Explorer: switching worktrees of the same project
        // preserves source selection; switching projects filters and restores remembered source.
        self.db_explorer
            .set_active_project(Some(active.project_id.as_str()));
        if self.active_worktree.as_ref() == Some(&next_key) {
            self.sync_tab_bar_run_widget();
            cx.notify();
            return;
        }
        if self.worktree_bar.set_project(active.project_id.clone()) {
            self.finish_menu.reset();
            self.new_task_modal = None;
        } else {
            self.worktree_bar.close_item_menu();
            self.finish_menu.close();
        }

        // Snapshot outgoing worktree state without touching dock drawer modes.
        if let Some(prev_key) = self.active_worktree.take() {
            self.snapshot_outgoing_worktree(prev_key);
        }

        // Restore incoming worktree state or start a clean single-pane editor workspace.
        let restored_tree = self.restore_or_reset_worktree_snapshot(&next_key);

        let project_changed = self
            .active_worktree
            .as_ref()
            .is_none_or(|prev| prev.project_id != next_key.project_id);
        self.active_worktree = Some(next_key.clone());
        self.active_project_root = Some(active.project_root.clone());
        self.sync_status_bar_for_active_worktree(next_key, &active.worktree_root, project_changed);
        self.project.set_root(&active.worktree_root);
        self.sync_project_rail();
        self.switch_worktree_git_and_files(active, restored_tree, cx);
        self.project_run_label.borrow_mut().take();
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_parameter_info(cx);
        self.close_context_menu(cx);

        self.refresh_debug_gutters(cx);
        self.sync_tab_bar_run_widget();
        let title = self.active_window_title();
        if self.window_title != title {
            self.window_title.clone_from(&title);
            window.set_window_title(&title);
        }
        self.refresh_analysis(Duration::ZERO, cx);
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    fn sync_status_bar_for_active_worktree(
        &mut self,
        next_key: WorktreeContextKey,
        worktree_root: &Path,
        project_changed: bool,
    ) {
        self.pull_main_task = None;
        let active_slot = self
            .worktree_bar
            .items()
            .iter()
            .find(|item| item.worktree_id == next_key.worktree_id)
            .map_or(super::WorktreeAccentSlot::Main, |item| item.accent);
        self.status_bar.context = Some(next_key);
        self.status_bar.worktree_path = Some(worktree_root.to_path_buf());
        self.status_bar.worktree_slot = active_slot;
        self.status_bar.pull_main_state = PullMainState::Idle;
        self.status_bar.port_state =
            StatusBarPortState::from_badge(self.active_port_badge.as_ref());
        if project_changed {
            self.status_bar.project_health = crate::dock::ProjectHealthStatus::Active;
            self.status_bar.active_project_ram_mb = None;
        }
    }

    fn restore_or_reset_worktree_snapshot(&mut self, next_key: &WorktreeContextKey) -> bool {
        if let Some(restored) = self.worktree_snapshots.remove(next_key) {
            self.split_tree = restored.split_tree;
            self.panes = restored.panes;
            self.active_pane = restored.active_pane;
            self.documents = restored.documents;
            self.doc_states = restored.doc_states;
            self.read_only_docs = restored.read_only_docs;
            self.query_consoles = restored.query_consoles;
            self.db_results = restored.db_results;
            self.db_export_menu_open = restored.db_export_menu_open;
            self.document_modes = restored.document_modes;
            self.run_configs = restored.run_configs;
            self.last_run = restored.last_run;
            self.bottom_panel = restored.bottom_panel;
            self.test_runner = restored.test_runner;
            self.debugger = restored.debugger;
            self.active_build_run_id = restored.active_build_run_id;
            self.active_project_run_id = restored.active_project_run_id;
            self.project_run_status = restored.project_run_status;
            self.active_port_badge = restored.active_port_badge;
            self.status_bar.lsp_status = restored.lsp_status;
            self.run_panel_shows_project = restored.run_panel_shows_project;
            self.last_test_run = restored.last_test_run;
            self.project_tree = restored.project_tree;
            self.status_bar.git_branch = restored.git_branch;
            self.build_tools = restored.build_tools;
            return self.project_tree.node_count() > 0;
        }
        let root_pane = PaneId(1);
        self.split_tree = SplitTree::new(root_pane);
        self.panes.clear();
        self.panes.insert(root_pane, PaneState::new(root_pane));
        self.active_pane = root_pane;
        self.documents.clear();
        self.doc_states.clear();
        self.read_only_docs.clear();
        self.query_consoles.clear();
        self.db_results = DatabaseResultsModel::new();
        self.db_export_menu_open = false;
        self.document_modes.clear();
        self.run_configs.clear();
        self.last_run = None;
        self.bottom_panel = BottomPanelModel::default();
        self.test_runner = TestRunnerModel::default();
        self.debugger = DebuggerModel::default();
        self.active_build_run_id = None;
        self.active_project_run_id = None;
        self.project_run_status = None;
        self.active_port_badge = None;
        self.status_bar.lsp_status = LspStatusState::none();
        self.run_panel_shows_project = false;
        self.last_test_run = None;
        self.project_tree = ProjectTreeModel::default();
        self.status_bar.git_branch.clear();
        self.build_tools = BuildToolsState::default();
        false
    }

    pub(super) fn snapshot_outgoing_worktree(&mut self, prev_key: WorktreeContextKey) {
        let root_pane = PaneId(1);
        let mut fresh_panes = HashMap::new();
        fresh_panes.insert(root_pane, PaneState::new(root_pane));
        let snapshot = WorktreeLiveSnapshot {
            split_tree: std::mem::replace(&mut self.split_tree, SplitTree::new(root_pane)),
            panes: std::mem::replace(&mut self.panes, fresh_panes),
            active_pane: self.active_pane,
            documents: std::mem::take(&mut self.documents),
            doc_states: std::mem::take(&mut self.doc_states),
            read_only_docs: std::mem::take(&mut self.read_only_docs),
            query_consoles: std::mem::take(&mut self.query_consoles),
            db_results: std::mem::replace(&mut self.db_results, DatabaseResultsModel::new()),
            db_export_menu_open: std::mem::take(&mut self.db_export_menu_open),
            document_modes: std::mem::take(&mut self.document_modes),
            run_configs: std::mem::take(&mut self.run_configs),
            last_run: self.last_run.take(),
            bottom_panel: std::mem::take(&mut self.bottom_panel),
            test_runner: std::mem::take(&mut self.test_runner),
            debugger: std::mem::take(&mut self.debugger),
            active_build_run_id: self.active_build_run_id.take(),
            active_project_run_id: self.active_project_run_id.take(),
            project_run_status: self.project_run_status.take(),
            active_port_badge: self.active_port_badge.take(),
            lsp_status: std::mem::take(&mut self.status_bar.lsp_status),
            run_panel_shows_project: std::mem::take(&mut self.run_panel_shows_project),
            last_test_run: self.last_test_run.take(),
            project_tree: std::mem::take(&mut self.project_tree),
            git_branch: std::mem::take(&mut self.status_bar.git_branch),
            build_tools: std::mem::take(&mut self.build_tools),
        };
        self.worktree_snapshots.insert(prev_key, snapshot);
    }

    /// Synchronizes [`Self::tab_bar_run_widget`] with the active worktree, active document, run
    /// configurations, and running state without modifying any drawer state.
    pub(super) fn sync_tab_bar_run_widget(&mut self) {
        let active_doc = self.active_document_key();
        let selected = play_target(self.last_run, self.run_configs.len());
        let default_label = self.titlebar_run_label();
        let is_running = self.is_any_run_active();
        let has_last_run = self.last_run.is_some() || self.project_run_status.is_some();
        self.tab_bar_run_widget.sync_context(TabBarRunContext {
            context: self.active_worktree.clone(),
            active_document: active_doc,
            configurations: self.run_configs.clone(),
            selected_index: selected,
            default_label,
            is_running,
            has_last_run,
        });
    }

    /// Executes an action from the pinned Run/Debug widget at the right edge of the editor tab bar.
    pub fn handle_tab_bar_run_widget_action(
        &mut self,
        action: RunDebugWidgetAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            RunDebugWidgetAction::ToggleDropdown => {
                self.tab_bar_run_widget.toggle_dropdown();
                cx.notify();
            }
            RunDebugWidgetAction::SelectConfiguration(index) => {
                if self.tab_bar_run_widget.select_configuration(index) {
                    self.last_run = Some(LastRunTarget::RunConfig(index));
                }
                cx.notify();
            }
            RunDebugWidgetAction::Run => {
                self.tab_bar_run_widget.close_dropdown();
                if let Some(idx) = self.tab_bar_run_widget.selected_index() {
                    self.run_configuration(idx, cx);
                } else {
                    self.run_last_action(cx);
                }
                self.sync_tab_bar_run_widget();
            }
            RunDebugWidgetAction::Rerun => {
                self.tab_bar_run_widget.close_dropdown();
                if self.is_any_run_active() {
                    self.stop_active_run_action(cx);
                }
                if let Some(idx) = self.tab_bar_run_widget.selected_index() {
                    self.run_configuration(idx, cx);
                } else {
                    self.run_last_action(cx);
                }
                self.sync_tab_bar_run_widget();
            }
            RunDebugWidgetAction::Stop => {
                self.tab_bar_run_widget.close_dropdown();
                self.stop_active_run_action(cx);
                self.sync_tab_bar_run_widget();
            }
            RunDebugWidgetAction::Debug => {
                self.tab_bar_run_widget.close_dropdown();
                self.debug_selected_configuration_or_context(window, cx);
                self.sync_tab_bar_run_widget();
            }
        }
    }

    /// Toggles `Code` vs `Diff` mode for the active document.
    pub fn toggle_active_code_diff(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let next = self.active_document_mode().toggle();
        self.set_active_document_mode(next, window, cx);
    }

    /// Sets `Code` or `Diff` mode for the active document.
    pub fn set_active_document_mode(
        &mut self,
        mode: EditorDocumentMode,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(path) = self.active_document_key() else {
            return;
        };
        self.document_modes.insert(path.clone(), mode);
        if mode == EditorDocumentMode::Diff && !self.git_view_active() {
            let rel = path.to_string_lossy().into_owned();
            if !rel.starts_with("kova-diff://") && !rel.starts_with("kova-merge://") {
                self.open_diff_view(DiffSource::LocalChanges { path: rel }, window, cx);
            }
        } else if mode == EditorDocumentMode::Code
            && self.git_view_active()
            && let Some(pane) = self.panes.get(&self.active_pane)
            && let Some(tab_id) = pane.tabs.active_tab_id()
        {
            let active_pane = self.active_pane;
            self.close_tab(active_pane, tab_id, window, cx);
        }
        cx.notify();
    }

    /// Renders the compact `Code | Diff` segmented toggle for the active document in the tab bar.
    pub(super) fn render_code_diff_toggle(
        &self,
        pane_id: PaneId,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let active_mode = self.active_document_mode();
        let mut switcher = div()
            .h(px(22.0))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(1.0))
            .p(px(2.0))
            .rounded(px(5.0))
            .bg(p.input)
            .border_1()
            .border_color(p.border_subtle);
        for mode in EditorDocumentMode::ALL {
            let is_selected = mode == active_mode;
            let mut btn = div()
                .id(SharedString::from(format!(
                    "code-diff-{}-{}",
                    pane_id.0,
                    mode.label()
                )))
                .h_full()
                .px(px(6.0))
                .rounded(px(3.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.0))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.set_active_pane(pane_id, cx);
                    this.set_active_document_mode(mode, window, cx);
                }))
                .child(mode.label());
            btn = if is_selected {
                btn.bg(p.tab_active)
                    .text_color(p.text_primary)
                    .font_weight(FontWeight::SEMIBOLD)
            } else {
                btn.text_color(p.text_muted)
                    .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
            };
            switcher = switcher.child(btn);
        }
        switcher
    }

    /// Renders the pinned Run/Debug widget anchored at the right edge of the editor tab bar:
    /// configuration dropdown (`▾`) plus `▶ Run`, `↻ Rerun/Restart`, `■ Stop`, and `Debug`.
    #[allow(
        clippy::too_many_lines,
        reason = "renders the pinned tab-bar Run/Debug widget controls as one cohesive GPUI strip"
    )]
    pub(super) fn render_tab_bar_run_widget(
        &self,
        pane_id: PaneId,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let label = self.tab_bar_run_widget.selected_label();
        let actions = self.tab_bar_run_widget.actions();
        let dropdown_open = self.tab_bar_run_widget.is_dropdown_open();

        let run_shortcut = if cfg!(target_os = "macos") {
            "⌃R"
        } else {
            "Shift+F10"
        };
        let debug_shortcut = if cfg!(target_os = "macos") {
            "⌃D"
        } else {
            "Shift+F9"
        };
        let stop_shortcut = if cfg!(target_os = "macos") {
            "⌘F2"
        } else {
            "Ctrl+F2"
        };

        let btn_bounds = Rc::clone(&self.run_config_btn_bounds);
        let dropdown_btn = div()
            .id(SharedString::from(format!(
                "tabbar-run-config-{}",
                pane_id.0
            )))
            .relative()
            .h(px(22.0))
            .max_w(px(185.0))
            .px(px(7.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .rounded(px(5.0))
            .border_1()
            .border_color(if dropdown_open {
                p.border_focus
            } else {
                p.border_subtle
            })
            .bg(if dropdown_open { p.hover } else { p.input })
            .text_size(px(11.0))
            .text_color(p.text_primary)
            .cursor_pointer()
            .hover(|s| s.bg(p.hover).border_color(p.text_muted))
            .tooltip(|_window, cx| {
                let tip = RunWidgetTooltip::new(
                    "Run/Debug Configurations",
                    None,
                    cx.global::<KovaTheme>(),
                );
                cx.new(|_| tip).into()
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.handle_tab_bar_run_widget_action(
                        RunDebugWidgetAction::ToggleDropdown,
                        window,
                        cx,
                    );
                }),
            )
            .child(
                gpui::canvas(
                    move |bounds, _window, _cx| {
                        btn_bounds.set(Some(bounds));
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(
                div()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(label.clone()),
            )
            .child(crate::dock::project_icons::vector_icon(
                10.0,
                10.0,
                move |ox, oy, window| {
                    crate::dock::project_icons::stroke_segments(
                        window,
                        1.3,
                        p.text_muted,
                        &[&[(2.4, 3.8), (5.0, 6.4), (7.6, 3.8)]],
                        ox,
                        oy,
                    );
                },
            ));

        let run_tip_label = format!("Run '{label}'");
        let run_btn = div()
            .id(SharedString::from(format!("tabbar-run-play-{}", pane_id.0)))
            .w(px(22.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.0))
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .tooltip(move |_window, cx| {
                let tip = RunWidgetTooltip::new(
                    run_tip_label.clone(),
                    Some(run_shortcut),
                    cx.global::<KovaTheme>(),
                );
                cx.new(|_| tip).into()
            })
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.handle_tab_bar_run_widget_action(RunDebugWidgetAction::Run, window, cx);
            }))
            .child(render_run_play_icon(if actions.can_run {
                p.run_icon
            } else {
                p.text_muted
            }));

        let rerun_tip_label = format!("Rerun '{label}'");
        let rerun_icon_color = if actions.can_rerun {
            p.run_icon
        } else {
            p.text_muted
        };
        let rerun_btn = div()
            .id(SharedString::from(format!(
                "tabbar-run-rerun-{}",
                pane_id.0
            )))
            .w(px(22.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.0))
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .tooltip(move |_window, cx| {
                let tip = RunWidgetTooltip::new(
                    rerun_tip_label.clone(),
                    Some(run_shortcut),
                    cx.global::<KovaTheme>(),
                );
                cx.new(|_| tip).into()
            })
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.handle_tab_bar_run_widget_action(RunDebugWidgetAction::Rerun, window, cx);
            }))
            .child(crate::dock::project_icons::vector_icon(
                12.0,
                12.0,
                move |ox, oy, window| {
                    crate::dock::project_icons::stroke_segments(
                        window,
                        1.3,
                        rerun_icon_color,
                        &[
                            &[
                                (9.5, 5.2),
                                (8.6, 2.8),
                                (6.0, 2.0),
                                (3.4, 3.0),
                                (2.2, 5.6),
                                (3.0, 8.6),
                                (5.8, 9.8),
                                (8.8, 8.8),
                            ],
                            &[(7.4, 5.2), (9.8, 5.2), (9.8, 2.8)],
                        ],
                        ox,
                        oy,
                    );
                },
            ));

        let stop_tip_label = format!("Stop '{label}'");
        let stop_btn = div()
            .id(SharedString::from(format!("tabbar-run-stop-{}", pane_id.0)))
            .w(px(22.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.0))
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .tooltip(move |_window, cx| {
                let tip = RunWidgetTooltip::new(
                    stop_tip_label.clone(),
                    Some(stop_shortcut),
                    cx.global::<KovaTheme>(),
                );
                cx.new(|_| tip).into()
            })
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.handle_tab_bar_run_widget_action(RunDebugWidgetAction::Stop, window, cx);
            }))
            .child(render_stop_icon(if actions.can_stop {
                p.error
            } else {
                p.text_muted
            }));

        let debug_tip_label = format!("Debug '{label}'");
        let debug_btn = div()
            .id(SharedString::from(format!(
                "tabbar-run-debug-{}",
                pane_id.0
            )))
            .w(px(22.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.0))
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .tooltip(move |_window, cx| {
                let tip = RunWidgetTooltip::new(
                    debug_tip_label.clone(),
                    Some(debug_shortcut),
                    cx.global::<KovaTheme>(),
                );
                cx.new(|_| tip).into()
            })
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.handle_tab_bar_run_widget_action(RunDebugWidgetAction::Debug, window, cx);
            }))
            .child(render_tool_icon(
                DockToolId::Debug,
                if actions.can_debug {
                    p.text_secondary
                } else {
                    p.text_muted
                },
            ));

        let run_tests_btn = div()
            .id(SharedString::from(format!(
                "tabbar-run-all-tests-{}",
                pane_id.0
            )))
            .w(px(22.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.0))
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .tooltip(|_window, cx| {
                let tip = RunWidgetTooltip::new("Run All Tests", None, cx.global::<KovaTheme>());
                cx.new(|_| tip).into()
            })
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.run_all_tests_action(cx);
            }))
            .child(render_tool_icon(DockToolId::Tests, p.run_icon));

        let mut actions_pill = div()
            .h(px(24.0))
            .px(px(2.0))
            .rounded(px(6.0))
            .bg(p.input)
            .border_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .gap(px(1.0));
        if actions.can_stop {
            actions_pill = actions_pill.child(rerun_btn).child(stop_btn);
        } else {
            actions_pill = actions_pill.child(run_btn);
        }
        actions_pill = actions_pill.child(debug_btn).child(run_tests_btn);

        let mut strip = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.0))
            .child(div().w(px(1.0)).h(px(14.0)).mx(px(2.0)).bg(p.border_subtle))
            .child(dropdown_btn)
            .child(actions_pill);

        if let Some(badge_vm) = self.active_port_badge_view_model() {
            let (bg_rgb, border_rgb, fg_rgb) = badge_vm.variant.colors_rgb();
            let mut port_pill = div()
                .h(px(22.0))
                .px(px(6.0))
                .ml(px(2.0))
                .rounded(px(4.0))
                .bg(gpui::rgb(bg_rgb))
                .border_1()
                .border_color(gpui::rgb(border_rgb))
                .flex()
                .items_center()
                .gap(px(4.0))
                .text_size(px(10.5))
                .text_color(gpui::rgb(fg_rgb))
                .child(badge_vm.label);
            if badge_vm.can_open {
                port_pill = port_pill.child(
                    div()
                        .id(SharedString::from(format!(
                            "tabbar-port-open-{}",
                            pane_id.0
                        )))
                        .px(px(4.0))
                        .rounded(px(3.0))
                        .bg(p.hover)
                        .text_color(p.text_primary)
                        .font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.open_listening_service_action(cx);
                        }))
                        .child("↗"),
                );
            }
            strip = strip.child(port_pill);
        }

        strip
    }

    /// Renders the floating configuration dropdown menu when the pinned Run/Debug widget dropdown
    /// is open.
    pub(super) fn render_tab_bar_run_dropdown_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        if !self.tab_bar_run_widget.is_dropdown_open() {
            return None;
        }
        let selected = self.tab_bar_run_widget.selected_index();
        let configs = self.tab_bar_run_widget.configurations();
        let (menu_left, menu_top) = self.run_config_btn_bounds.get().map_or_else(
            || (px(280.0), px(72.0)),
            |b| (b.left(), b.bottom() + px(4.0)),
        );
        let menu_bounds = Rc::clone(&self.run_config_menu_bounds);
        let mut menu = div()
            .id("tabbar-run-config-menu")
            .absolute()
            .top(menu_top)
            .left(menu_left)
            .w(px(280.0))
            .max_h(px(360.0))
            .overflow_y_scroll()
            .py(px(4.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(p.border_focus)
            .bg(p.island)
            .shadow_md()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                gpui::canvas(
                    move |bounds, _window, _cx| {
                        menu_bounds.set(Some(bounds));
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            );

        if configs.is_empty() {
            menu = menu
                .child(
                    div()
                        .px(px(10.0))
                        .py(px(5.0))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_secondary)
                        .child(self.tab_bar_run_widget.selected_label()),
                )
                .child(
                    div()
                        .px(px(10.0))
                        .pb(px(6.0))
                        .text_size(px(10.5))
                        .text_color(p.text_muted)
                        .child(
                            "No runnable goals found (pom.xml, build.gradle, package.json, or kova.toml)",
                        ),
                );
        } else {
            for (idx, config) in configs.iter().enumerate() {
                let is_selected = selected == Some(idx);
                let mut row = div()
                    .id(SharedString::from(format!("tabbar-run-config-item-{idx}")))
                    .px(px(10.0))
                    .py(px(5.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.5))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.handle_tab_bar_run_widget_action(
                                RunDebugWidgetAction::SelectConfiguration(idx),
                                window,
                                cx,
                            );
                        }),
                    )
                    .child(config.name.clone());
                row = if is_selected {
                    row.bg(p.tab_active)
                        .text_color(p.text_primary)
                        .font_weight(FontWeight::SEMIBOLD)
                } else {
                    row.text_color(p.text_secondary)
                };
                menu = menu.child(row);
            }
        }
        Some(menu)
    }

    /// Closes the pinned Run/Debug configuration dropdown if open.
    pub(super) fn close_tab_bar_run_dropdown(&mut self) {
        self.tab_bar_run_widget.close_dropdown();
        self.run_config_menu_bounds.set(None);
    }

    /// Helper used by `open_query_console` to ensure SQL tabs carry `EditorTabKind::SqlConsole`.
    pub(super) fn mark_active_tab_as_sql_console(
        &mut self,
        path: &Path,
        title: String,
    ) -> Option<crate::dock::TabId> {
        let pane_id = self.active_pane;
        let pane = self.panes.get_mut(&pane_id)?;
        let id = pane.tabs.find_by_path(path).map(|t| t.id)?;
        pane.tabs.set_title(id, title);
        // Ensure the tab kind is SqlConsole if it was created through `show_document`.
        let existing_dirty = pane.tabs.find_by_path(path).is_some_and(|t| t.is_dirty);
        let existing_ro = pane.tabs.find_by_path(path).is_some_and(|t| t.is_read_only);
        if pane
            .tabs
            .find_by_path(path)
            .is_some_and(|t| t.kind != EditorTabKind::SqlConsole)
        {
            // Re-open with SqlConsole kind preserving state isn't needed if we update kind directly;
            // TabGroupModel stores `kind` on `TabItem`.
            pane.tabs.set_kind(id, EditorTabKind::SqlConsole);
            pane.tabs.set_dirty(id, existing_dirty);
            pane.tabs.set_read_only(id, existing_ro);
        }
        Some(id)
    }
}

struct RunWidgetTooltip {
    title: String,
    shortcut: Option<&'static str>,
    bg: gpui::Hsla,
    border: gpui::Hsla,
    text_primary: gpui::Hsla,
    text_muted: gpui::Hsla,
}

impl RunWidgetTooltip {
    fn new(title: impl Into<String>, shortcut: Option<&'static str>, theme: &KovaTheme) -> Self {
        Self {
            title: title.into(),
            shortcut,
            bg: hsla_from_rgba(theme.surfaces().elevated),
            border: hsla_from_rgba(theme.borders().strong),
            text_primary: hsla_from_rgba(theme.text().primary),
            text_muted: hsla_from_rgba(theme.text().muted),
        }
    }
}

impl gpui::Render for RunWidgetTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<'_, Self>) -> impl IntoElement {
        let mut tip = div()
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(5.0))
            .bg(self.bg)
            .border_1()
            .border_color(self.border)
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(px(11.0))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(self.text_primary)
                    .child(self.title.clone()),
            );
        if let Some(shortcut) = self.shortcut {
            tip = tip.child(div().text_color(self.text_muted).child(shortcut));
        }
        tip
    }
}
