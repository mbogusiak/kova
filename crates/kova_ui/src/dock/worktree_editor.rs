//! Per-worktree editor tab/document UX and pinned tab-bar Run/Debug widget model (`KOVA-099`).
//!
//! Pure headless Rust models built directly on top of KOVA-092's [`ActiveWorkspaceContext`] and
//! [`WorktreeContextKey`] without reimplementing project/worktree identity derivation or atomic
//! workspace switching. Both regular file tabs and SQL console tabs (opened by `KOVA-109`) use
//! the same [`EditorDocumentKey`] identity contract.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kova_config::RunConfiguration;
use kova_core::{
    ActiveWorkspaceContext, CursorScrollState, EditorDocumentKey, EditorDocumentMode,
    EditorTabKind, PortLifecycleState, WorktreeContextKey, WorktreePortBadge,
};

use crate::dock::split::{PaneId, SplitAxis, SplitTree};
use crate::dock::status_bar::BadgeVariant;
use crate::dock::tabs::{TabGroupModel, TabId, TabItem};

/// User action dispatched by the pinned Run/Debug widget at the right edge of the editor tab bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunDebugWidgetAction {
    /// Opens or closes the configuration dropdown.
    ToggleDropdown,
    /// Selects a `kova.toml` run configuration by index.
    SelectConfiguration(usize),
    /// Starts the selected configuration or default worktree/document target (`▶ Run`).
    Run,
    /// Restarts or reruns the active/selected run target (`↻ Rerun/Restart`).
    Rerun,
    /// Stops the active run or debug session (`■ Stop`).
    Stop,
    /// Starts debugging the selected configuration or active document (`Debug`).
    Debug,
}

/// Enabled/available state of the four action buttons in the pinned Run/Debug widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "four independent action-button availability flags (Run, Rerun, Stop, Debug)"
)]
pub struct RunDebugActionAvailability {
    /// Whether `▶ Run` can be invoked.
    pub can_run: bool,
    /// Whether `↻ Rerun/Restart` can be invoked.
    pub can_rerun: bool,
    /// Whether `■ Stop` can be invoked.
    pub can_stop: bool,
    /// Whether `Debug` can be invoked.
    pub can_debug: bool,
}

/// Headless model for the pinned Run/Debug widget anchored at the right edge of the editor tab bar.
///
/// Tracks the active worktree context, active document, available run configurations, selected
/// configuration index, dropdown visibility, and action availability. Refreshing this widget on a
/// worktree switch never alters `DockLayoutState` (`left_open` / `bottom_open`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabBarRunWidgetModel {
    active_context: Option<WorktreeContextKey>,
    active_document: Option<PathBuf>,
    configurations: Vec<RunConfiguration>,
    selected_index: Option<usize>,
    default_label: String,
    is_running: bool,
    has_last_run: bool,
    dropdown_open: bool,
}

impl Default for TabBarRunWidgetModel {
    fn default() -> Self {
        Self {
            active_context: None,
            active_document: None,
            configurations: Vec::new(),
            selected_index: None,
            default_label: "Run Project".to_owned(),
            is_running: false,
            has_last_run: false,
            dropdown_open: false,
        }
    }
}

/// Context snapshot applied to [`TabBarRunWidgetModel::sync_context`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabBarRunContext {
    /// Active `(ProjectId, WorktreeId)` context, if any.
    pub context: Option<WorktreeContextKey>,
    /// Active document path in the active worktree, if any.
    pub active_document: Option<PathBuf>,
    /// Available `kova.toml` run configurations for the active worktree.
    pub configurations: Vec<RunConfiguration>,
    /// Selected configuration index, if any.
    pub selected_index: Option<usize>,
    /// Fallback label shown when no explicit run configuration is selected.
    pub default_label: String,
    /// Whether a run or debug session is currently active.
    pub is_running: bool,
    /// Whether a previous run target exists for rerun/restart.
    pub has_last_run: bool,
}

impl TabBarRunWidgetModel {
    /// Refreshes the widget for a worktree/document/configuration context.
    ///
    /// Closes any open configuration dropdown so stale items from a previous worktree never stay
    /// visible after switching.
    pub fn sync_context(&mut self, ctx: TabBarRunContext) {
        self.active_context = ctx.context;
        self.active_document = ctx.active_document;
        self.configurations = ctx.configurations;
        self.selected_index = ctx
            .selected_index
            .filter(|&idx| idx < self.configurations.len());
        if self.selected_index.is_none() && !self.configurations.is_empty() {
            self.selected_index = Some(0);
        }
        self.default_label = ctx.default_label;
        self.is_running = ctx.is_running;
        self.has_last_run = ctx.has_last_run;
        self.dropdown_open = false;
    }

    /// Updates only the active document and fallback label within the current worktree.
    pub fn set_active_document(
        &mut self,
        active_document: Option<PathBuf>,
        default_label: impl Into<String>,
    ) {
        self.active_document = active_document;
        self.default_label = default_label.into();
    }

    /// Updates the running/last-run flags without altering configuration selection.
    pub const fn set_running_state(&mut self, is_running: bool, has_last_run: bool) {
        self.is_running = is_running;
        self.has_last_run = has_last_run;
    }

    /// Returns the worktree context currently bound to the widget, if any.
    #[must_use]
    pub const fn active_context(&self) -> Option<&WorktreeContextKey> {
        self.active_context.as_ref()
    }

    /// Returns the active document path currently followed by the widget, if any.
    #[must_use]
    pub fn active_document(&self) -> Option<&Path> {
        self.active_document.as_deref()
    }

    /// Returns all run configurations available in the active worktree.
    #[must_use]
    pub fn configurations(&self) -> &[RunConfiguration] {
        &self.configurations
    }

    /// Returns the currently selected configuration index, if any.
    #[must_use]
    pub const fn selected_index(&self) -> Option<usize> {
        self.selected_index
    }

    /// Returns the currently selected [`RunConfiguration`], if any.
    #[must_use]
    pub fn selected_configuration(&self) -> Option<&RunConfiguration> {
        self.selected_index
            .and_then(|idx| self.configurations.get(idx))
    }

    /// Selects configuration `index` and closes the dropdown. Returns `false` if out of range.
    pub fn select_configuration(&mut self, index: usize) -> bool {
        if index < self.configurations.len() {
            self.selected_index = Some(index);
            self.dropdown_open = false;
            true
        } else {
            false
        }
    }

    /// Clears the explicit configuration selection so the widget targets the default run.
    pub fn select_default_target(&mut self) {
        self.selected_index = None;
        self.dropdown_open = false;
    }

    /// Returns the display label shown inside the configuration dropdown trigger.
    #[must_use]
    pub fn selected_label(&self) -> String {
        if let Some(config) = self.selected_configuration() {
            return config.name.clone();
        }
        if !self.default_label.is_empty() {
            return self.default_label.clone();
        }
        self.active_document
            .as_deref()
            .and_then(Path::file_name)
            .map_or_else(
                || "Run Project".to_owned(),
                |name| name.to_string_lossy().into_owned(),
            )
    }

    /// Returns whether the configuration dropdown menu is currently open.
    #[must_use]
    pub const fn is_dropdown_open(&self) -> bool {
        self.dropdown_open
    }

    /// Toggles the configuration dropdown menu.
    pub const fn toggle_dropdown(&mut self) {
        self.dropdown_open = !self.dropdown_open;
    }

    /// Closes the configuration dropdown menu.
    pub const fn close_dropdown(&mut self) {
        self.dropdown_open = false;
    }

    /// Returns whether a run or debug session is currently active for this widget.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.is_running
    }

    /// Returns the enabled/disabled state of `▶ Run`, `↻ Rerun/Restart`, `■ Stop`, and `Debug`.
    #[must_use]
    pub fn actions(&self) -> RunDebugActionAvailability {
        let has_target = !self.configurations.is_empty()
            || self.active_document.is_some()
            || !self.default_label.is_empty();
        RunDebugActionAvailability {
            can_run: has_target,
            can_rerun: self.is_running || self.has_last_run || self.selected_index.is_some(),
            can_stop: self.is_running,
            can_debug: has_target,
        }
    }
}

/// Per-document state stored inside a single worktree's editor workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeDocumentEntry {
    /// Context-scoped identity (`WorktreeContextKey` + `EditorTabKind` + relative/virtual path).
    pub key: EditorDocumentKey,
    /// Whether the document has unsaved edits.
    pub is_dirty: bool,
    /// Whether the document is read-only.
    pub is_read_only: bool,
    /// Saved caret line/column and top viewport scroll line.
    pub cursor_scroll: CursorScrollState,
    /// Active view mode (`Code` vs `Diff` toggle).
    pub view_mode: EditorDocumentMode,
    /// Optional in-memory buffer text snapshot (for headless/dirty-buffer verification).
    pub content_snapshot: Option<String>,
}

/// Complete editor workspace state owned by one physical worktree (`WorktreeContextKey`).
#[derive(Debug, Clone, PartialEq)]
pub struct WorktreeEditorState {
    /// Owning project/worktree identity.
    pub context: WorktreeContextKey,
    /// Split pane layout tree for this worktree.
    pub split_tree: SplitTree,
    /// Flat tab groups keyed by [`PaneId`].
    pub panes: BTreeMap<PaneId, TabGroupModel>,
    /// Currently focused editor pane in this worktree.
    pub active_pane: PaneId,
    /// Open documents keyed by worktree-relative or virtual path.
    pub documents: BTreeMap<PathBuf, WorktreeDocumentEntry>,
    /// Run configurations available in this worktree.
    pub run_configs: Vec<RunConfiguration>,
    /// Last selected run configuration index for this worktree.
    pub selected_run_config: Option<usize>,
    /// Fallback run target label for this worktree.
    pub default_run_label: String,
    /// Whether a run/debug process is active in this worktree.
    pub is_running: bool,
    /// Whether this worktree has a prior run target available for rerun.
    pub has_last_run: bool,
}

impl WorktreeEditorState {
    /// Creates an empty single-pane editor state for `context`.
    #[must_use]
    pub fn new(context: WorktreeContextKey) -> Self {
        let root_pane = PaneId(1);
        let mut panes = BTreeMap::new();
        panes.insert(root_pane, TabGroupModel::new(root_pane));
        Self {
            context,
            split_tree: SplitTree::new(root_pane),
            panes,
            active_pane: root_pane,
            documents: BTreeMap::new(),
            run_configs: Vec::new(),
            selected_run_config: None,
            default_run_label: "Run Project".to_owned(),
            is_running: false,
            has_last_run: false,
        }
    }

    /// Returns the active pane's [`TabGroupModel`], if present.
    #[must_use]
    pub fn active_tabs(&self) -> Option<&TabGroupModel> {
        self.panes.get(&self.active_pane)
    }

    /// Returns the currently active [`TabItem`], if any.
    #[must_use]
    pub fn active_tab(&self) -> Option<&TabItem> {
        self.active_tabs().and_then(TabGroupModel::active_tab)
    }

    /// Returns the path of the currently active document, if any.
    #[must_use]
    pub fn active_document_path(&self) -> Option<&Path> {
        self.active_tab().and_then(|tab| tab.path.as_deref())
    }

    /// Returns the active [`WorktreeDocumentEntry`], if any.
    #[must_use]
    pub fn active_document(&self) -> Option<&WorktreeDocumentEntry> {
        let path = self.active_document_path()?;
        self.documents.get(path)
    }

    /// Opens or focuses a document in `active_pane` without creating duplicate tabs.
    pub fn open_or_focus_document(
        &mut self,
        path: impl Into<PathBuf>,
        title: impl Into<String>,
        language_label: impl Into<String>,
        kind: EditorTabKind,
    ) -> Option<TabId> {
        let path = path.into();
        let tab_id = {
            let pane = self.panes.get_mut(&self.active_pane)?;
            pane.open_or_focus_with_kind(Some(&path), title, language_label, kind)
        };
        let key = match kind {
            EditorTabKind::File => EditorDocumentKey::file(self.context.clone(), path.clone()),
            EditorTabKind::SqlConsole => {
                EditorDocumentKey::sql_console(self.context.clone(), path.clone())
            }
        };
        let entry = self
            .documents
            .entry(path)
            .or_insert_with(|| WorktreeDocumentEntry {
                key,
                is_dirty: false,
                is_read_only: false,
                cursor_scroll: CursorScrollState::default(),
                view_mode: EditorDocumentMode::Code,
                content_snapshot: None,
            });
        if let Some(pane) = self.panes.get_mut(&self.active_pane) {
            pane.set_dirty(tab_id, entry.is_dirty);
            pane.set_read_only(tab_id, entry.is_read_only);
        }
        Some(tab_id)
    }

    /// Closes `tab_id` in `pane_id`, collapsing empty split panes and dropping unused documents.
    pub fn close_tab(&mut self, pane_id: PaneId, tab_id: TabId) -> bool {
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return false;
        };
        if !pane.close_tab(tab_id) {
            return false;
        }
        let now_empty = pane.tab_count() == 0;
        if now_empty && self.split_tree.close(pane_id) {
            self.panes.remove(&pane_id);
            if self.active_pane == pane_id {
                self.active_pane = self.split_tree.first_pane();
            }
        }
        self.drop_unused_documents();
        true
    }

    /// Splits `active_pane` along `axis`, creating a new pane and optionally mirroring the active
    /// tab into it. Returns the new [`PaneId`].
    pub fn split_active_pane(&mut self, axis: SplitAxis) -> Option<PaneId> {
        let new_pane = PaneId(self.split_tree.max_pane_id() + 1);
        if !self.split_tree.split_pane(self.active_pane, axis, new_pane) {
            return None;
        }
        let mut group = TabGroupModel::new(new_pane);
        if let Some(active) = self.active_tab().cloned() {
            let tab_id = group.open_or_focus_with_kind(
                active.path.as_deref(),
                active.title,
                active.language_label,
                active.kind,
            );
            group.set_dirty(tab_id, active.is_dirty);
            group.set_read_only(tab_id, active.is_read_only);
        }
        self.panes.insert(new_pane, group);
        self.active_pane = new_pane;
        Some(new_pane)
    }

    /// Updates the dirty flag of `path` and synchronizes every pane tab showing it.
    pub fn set_dirty(&mut self, path: &Path, dirty: bool) -> bool {
        let Some(entry) = self.documents.get_mut(path) else {
            return false;
        };
        entry.is_dirty = dirty;
        for pane in self.panes.values_mut() {
            if let Some(tab_id) = pane.find_by_path(path).map(|tab| tab.id) {
                pane.set_dirty(tab_id, dirty);
            }
        }
        true
    }

    /// Updates the saved cursor and scroll position of `path`.
    pub fn set_cursor_scroll(&mut self, path: &Path, cursor_scroll: CursorScrollState) -> bool {
        let Some(entry) = self.documents.get_mut(path) else {
            return false;
        };
        entry.cursor_scroll = cursor_scroll;
        true
    }

    /// Updates the in-memory text snapshot of `path` (and marks it dirty if `mark_dirty` is set).
    pub fn set_content_snapshot(
        &mut self,
        path: &Path,
        content: impl Into<String>,
        mark_dirty: bool,
    ) -> bool {
        let Some(entry) = self.documents.get_mut(path) else {
            return false;
        };
        entry.content_snapshot = Some(content.into());
        if mark_dirty {
            self.set_dirty(path, true);
        }
        true
    }

    /// Toggles `Code`/`Diff` mode on the active document.
    pub fn toggle_active_code_diff(&mut self) -> Option<EditorDocumentMode> {
        let path = self.active_document_path()?.to_path_buf();
        let entry = self.documents.get_mut(&path)?;
        entry.view_mode = entry.view_mode.toggle();
        Some(entry.view_mode)
    }

    fn drop_unused_documents(&mut self) {
        let panes = &self.panes;
        self.documents
            .retain(|path, _| panes.values().any(|pane| pane.find_by_path(path).is_some()));
    }
}

/// Manages per-worktree editor states and the pinned tab-bar Run/Debug widget across worktree
/// switches (`A → B → A`).
#[derive(Debug, Clone, Default)]
pub struct WorktreeEditorManager {
    states: BTreeMap<WorktreeContextKey, WorktreeEditorState>,
    active_context: Option<WorktreeContextKey>,
    run_widget: TabBarRunWidgetModel,
}

impl WorktreeEditorManager {
    /// Creates an empty [`WorktreeEditorManager`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Switches the active editor workspace to the context selected by `WorkspaceContexts::activate`.
    ///
    /// Preserves the outgoing worktree's tabs, dirty state, cursor/scroll, split tree, active
    /// document, and selected run configuration, restores the incoming worktree's state (or
    /// initializes a clean single pane on first visit), and refreshes [`Self::run_widget`] without
    /// modifying any dock drawer state.
    pub fn activate_worktree(&mut self, active: &ActiveWorkspaceContext) {
        if let Some(prev_key) = self.active_context.clone()
            && let Some(prev_state) = self.states.get_mut(&prev_key)
        {
            prev_state.selected_run_config = self.run_widget.selected_index();
            prev_state.is_running = self.run_widget.is_running();
        }

        let next_key = WorktreeContextKey::from_active(active);
        let state = self
            .states
            .entry(next_key.clone())
            .or_insert_with(|| WorktreeEditorState::new(next_key.clone()));
        let active_doc = state.active_document_path().map(Path::to_path_buf);
        let configs = state.run_configs.clone();
        let selected = state.selected_run_config;
        let default_label = state.default_run_label.clone();
        let is_running = state.is_running;
        let has_last_run = state.has_last_run;

        self.active_context = Some(next_key.clone());
        self.run_widget.sync_context(TabBarRunContext {
            context: Some(next_key),
            active_document: active_doc,
            configurations: configs,
            selected_index: selected,
            default_label,
            is_running,
            has_last_run,
        });
    }

    /// Returns the currently active [`WorktreeContextKey`], if any.
    #[must_use]
    pub const fn active_context(&self) -> Option<&WorktreeContextKey> {
        self.active_context.as_ref()
    }

    /// Returns the active worktree's [`WorktreeEditorState`], if a worktree is active.
    #[must_use]
    pub fn active_state(&self) -> Option<&WorktreeEditorState> {
        self.active_context
            .as_ref()
            .and_then(|key| self.states.get(key))
    }

    /// Returns a mutable reference to the active worktree's [`WorktreeEditorState`].
    pub fn active_state_mut(&mut self) -> Option<&mut WorktreeEditorState> {
        let key = self.active_context.as_ref()?;
        self.states.get_mut(key)
    }

    /// Returns the stored editor state for a specific worktree `key`, if visited.
    #[must_use]
    pub fn state_for(&self, key: &WorktreeContextKey) -> Option<&WorktreeEditorState> {
        self.states.get(key)
    }

    /// Returns the pinned tab-bar Run/Debug widget model.
    #[must_use]
    pub const fn run_widget(&self) -> &TabBarRunWidgetModel {
        &self.run_widget
    }

    /// Returns a mutable reference to the pinned tab-bar Run/Debug widget model.
    pub fn run_widget_mut(&mut self) -> &mut TabBarRunWidgetModel {
        &mut self.run_widget
    }

    /// Opens or focuses a file tab in the active worktree without duplicating an existing tab.
    pub fn open_file(
        &mut self,
        rel_path: impl Into<PathBuf>,
        title: impl Into<String>,
        language_label: impl Into<String>,
    ) -> Option<TabId> {
        let tab_id = self.active_state_mut()?.open_or_focus_document(
            rel_path,
            title,
            language_label,
            EditorTabKind::File,
        )?;
        self.refresh_run_widget_active_doc();
        Some(tab_id)
    }

    /// Opens or focuses a SQL console tab in the active worktree using the same context identity
    /// contract as file tabs (`KOVA-109`).
    pub fn open_sql_tab(
        &mut self,
        virtual_path: impl Into<PathBuf>,
        title: impl Into<String>,
    ) -> Option<TabId> {
        let tab_id = self.active_state_mut()?.open_or_focus_document(
            virtual_path,
            title,
            "SQL",
            EditorTabKind::SqlConsole,
        )?;
        self.refresh_run_widget_active_doc();
        Some(tab_id)
    }

    /// Selects `tab_id` in `pane_id` of the active worktree and refreshes the run widget document.
    pub fn select_tab(&mut self, pane_id: PaneId, tab_id: TabId) -> bool {
        let Some(state) = self.active_state_mut() else {
            return false;
        };
        let Some(pane) = state.panes.get_mut(&pane_id) else {
            return false;
        };
        if !pane.select_tab(tab_id) {
            return false;
        }
        state.active_pane = pane_id;
        self.refresh_run_widget_active_doc();
        true
    }

    /// Closes `tab_id` in `pane_id` of the active worktree and refreshes the run widget document.
    pub fn close_tab(&mut self, pane_id: PaneId, tab_id: TabId) -> bool {
        let Some(state) = self.active_state_mut() else {
            return false;
        };
        let closed = state.close_tab(pane_id, tab_id);
        if closed {
            self.refresh_run_widget_active_doc();
        }
        closed
    }

    /// Splits the active pane of the active worktree along `axis`.
    pub fn split_active_pane(&mut self, axis: SplitAxis) -> Option<PaneId> {
        let pane_id = self.active_state_mut()?.split_active_pane(axis)?;
        self.refresh_run_widget_active_doc();
        Some(pane_id)
    }

    /// Changes the active pane of the active worktree.
    pub fn set_active_pane(&mut self, pane_id: PaneId) -> bool {
        let Some(state) = self.active_state_mut() else {
            return false;
        };
        if !state.panes.contains_key(&pane_id) {
            return false;
        }
        state.active_pane = pane_id;
        self.refresh_run_widget_active_doc();
        true
    }

    /// Sets the dirty state of `path` in the active worktree.
    pub fn set_dirty(&mut self, path: &Path, dirty: bool) -> bool {
        self.active_state_mut()
            .is_some_and(|state| state.set_dirty(path, dirty))
    }

    /// Updates cursor/scroll position of `path` in the active worktree.
    pub fn set_cursor_scroll(&mut self, path: &Path, cursor_scroll: CursorScrollState) -> bool {
        self.active_state_mut()
            .is_some_and(|state| state.set_cursor_scroll(path, cursor_scroll))
    }

    /// Updates the in-memory text snapshot of `path` in the active worktree.
    pub fn set_content_snapshot(
        &mut self,
        path: &Path,
        content: impl Into<String>,
        mark_dirty: bool,
    ) -> bool {
        self.active_state_mut()
            .is_some_and(|state| state.set_content_snapshot(path, content, mark_dirty))
    }

    /// Toggles `Code`/`Diff` mode for the active document of the active worktree.
    pub fn toggle_active_code_diff(&mut self) -> Option<EditorDocumentMode> {
        self.active_state_mut()?.toggle_active_code_diff()
    }

    /// Returns the active document's [`EditorDocumentMode`], if any.
    #[must_use]
    pub fn active_document_mode(&self) -> Option<EditorDocumentMode> {
        self.active_state()?
            .active_document()
            .map(|doc| doc.view_mode)
    }

    /// Returns the active document's context-scoped [`EditorDocumentKey`], if any.
    #[must_use]
    pub fn active_document_key(&self) -> Option<EditorDocumentKey> {
        self.active_state()?
            .active_document()
            .map(|doc| doc.key.clone())
    }

    /// Returns the breadcrumb string for the active document of the active worktree.
    #[must_use]
    pub fn active_breadcrumbs(&self) -> Option<String> {
        let path = self.active_state()?.active_document_path()?;
        Some(format_breadcrumb_label(path))
    }

    /// Returns the `⌘B` (*Go to Definition*) document identity and cursor location for the active
    /// document of the active worktree.
    #[must_use]
    pub fn active_goto_definition_target(&self) -> Option<(EditorDocumentKey, CursorScrollState)> {
        let doc = self.active_state()?.active_document()?;
        Some((doc.key.clone(), doc.cursor_scroll))
    }

    /// Sets run configurations and default run label for `context`; if `context` is currently
    /// active, refreshes the pinned tab-bar Run/Debug widget immediately.
    pub fn set_worktree_run_configs(
        &mut self,
        context: &WorktreeContextKey,
        configs: Vec<RunConfiguration>,
        default_label: impl Into<String>,
    ) {
        let default_label = default_label.into();
        let state = self
            .states
            .entry(context.clone())
            .or_insert_with(|| WorktreeEditorState::new(context.clone()));
        state.run_configs = configs;
        state.default_run_label = default_label;
        state.selected_run_config = state
            .selected_run_config
            .filter(|&idx| idx < state.run_configs.len());
        if state.selected_run_config.is_none() && !state.run_configs.is_empty() {
            state.selected_run_config = Some(0);
        }

        if self.active_context.as_ref() == Some(context) {
            let active_doc = state.active_document_path().map(Path::to_path_buf);
            self.run_widget.sync_context(TabBarRunContext {
                context: Some(context.clone()),
                active_document: active_doc,
                configurations: state.run_configs.clone(),
                selected_index: state.selected_run_config,
                default_label: state.default_run_label.clone(),
                is_running: state.is_running,
                has_last_run: state.has_last_run,
            });
        }
    }

    /// Sets the running/last-run flags for `context`; if active, refreshes the pinned run widget.
    pub fn set_worktree_run_state(
        &mut self,
        context: &WorktreeContextKey,
        is_running: bool,
        has_last_run: bool,
    ) {
        let state = self
            .states
            .entry(context.clone())
            .or_insert_with(|| WorktreeEditorState::new(context.clone()));
        state.is_running = is_running;
        state.has_last_run = has_last_run;

        if self.active_context.as_ref() == Some(context) {
            self.run_widget.set_running_state(is_running, has_last_run);
        }
    }

    /// Selects a run configuration in the active worktree's pinned Run/Debug widget.
    pub fn select_run_configuration(&mut self, index: usize) -> bool {
        if !self.run_widget.select_configuration(index) {
            return false;
        }
        if let Some(state) = self.active_state_mut() {
            state.selected_run_config = Some(index);
        }
        true
    }

    fn refresh_run_widget_active_doc(&mut self) {
        let Some(state) = self.active_state() else {
            return;
        };
        let active_doc = state.active_document_path().map(Path::to_path_buf);
        let default_label = state.default_run_label.clone();
        self.run_widget
            .set_active_document(active_doc, default_label);
    }
}

/// Headless presentation model for a worktree's listening-service port badge (`KOVA-105`).
///
/// Always distinguishes configured offset/port from the actual confirmed listening port, and
/// exposes `open_url` / `can_open` **only** when the listener is confirmed active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortBadgeViewModel {
    /// Human-readable configured target (`":8180"` or `"+100"`).
    pub configured_label: String,
    /// Confirmed active listening port (`Some(":8180")` only while listening).
    pub active_label: Option<String>,
    /// Concise badge pill label combining configured and active port state.
    pub label: String,
    /// Openable URL (`Some(...)` only when listener is confirmed).
    pub open_url: Option<String>,
    /// Whether the UI should render an enabled Open link/action.
    pub can_open: bool,
    /// Colour variant for the badge pill.
    pub variant: BadgeVariant,
}

impl PortBadgeViewModel {
    /// Builds a presentation model from a headless [`WorktreePortBadge`].
    #[must_use]
    pub fn from_badge(badge: &WorktreePortBadge) -> Self {
        let configured_label = badge.configured_port.map_or_else(
            || format!("+{}", badge.configured_offset),
            |port| format!(":{port}"),
        );
        let active_label = badge.active_port.map(|port| format!(":{port}"));
        let can_open = badge.can_open();
        let open_url = can_open.then(|| badge.open_url.clone()).flatten();
        let variant = match &badge.state {
            PortLifecycleState::Listening { .. } => {
                if badge.active_matches_configured() == Some(false) {
                    BadgeVariant::Warning
                } else {
                    BadgeVariant::Success
                }
            }
            PortLifecycleState::Reserved => BadgeVariant::Accent,
            PortLifecycleState::Exited { .. } => BadgeVariant::Muted,
        };
        Self {
            configured_label,
            active_label,
            label: badge.label(),
            open_url,
            can_open,
            variant,
        }
    }
}

/// Formats the discrete breadcrumb label (`src › main › java`) for an editor tab bar.
#[must_use]
pub fn format_breadcrumb_label(path: &Path) -> String {
    let parts: Vec<String> = path
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if parts.len() > 3 {
        let tail = &parts[parts.len() - 2..];
        format!("{} › … › {}", parts[0], tail.join(" › "))
    } else {
        parts.join(" › ")
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert deterministic port badge presentation"
)]
mod port_badge_tests {
    use kova_core::{
        ListeningEndpoint, PortOffsetConfig, PortReservationRequest, WorktreeId,
        WorktreePortRegistry,
    };

    use super::*;

    fn worktree_id() -> WorktreeId {
        let dir = std::env::temp_dir();
        let paths = kova_config::KovaPaths::from_roots(
            dir.join("cfg"),
            dir.join("data"),
            dir.join("cache"),
        )
        .expect("valid paths");
        WorktreeId::from_root(&dir, &paths).expect("valid worktree id")
    }

    #[test]
    fn port_badge_view_model_gates_open_action_on_confirmed_listener() {
        let mut registry = WorktreePortRegistry::new();
        let wt = worktree_id();
        let reserved = registry
            .reserve(PortReservationRequest {
                worktree_id: wt.clone(),
                run_id: 1,
                service_label: "API".to_owned(),
                config: PortOffsetConfig::explicit(Some(8080), 20),
            })
            .unwrap();

        let starting_vm = PortBadgeViewModel::from_badge(&reserved.to_badge());
        assert_eq!(starting_vm.configured_label, ":8100");
        assert_eq!(starting_vm.active_label, None);
        assert!(!starting_vm.can_open);
        assert_eq!(starting_vm.open_url, None);
        assert_eq!(starting_vm.variant, BadgeVariant::Accent);

        // Listener confirmed on matching configured port -> Success + open_url enabled.
        let listening = registry
            .mark_listening(&wt, 1, ListeningEndpoint::http_localhost(8100))
            .unwrap();
        let listening_vm = PortBadgeViewModel::from_badge(&listening.to_badge());
        assert_eq!(listening_vm.configured_label, ":8100");
        assert_eq!(listening_vm.active_label.as_deref(), Some(":8100"));
        assert!(listening_vm.can_open);
        assert_eq!(
            listening_vm.open_url.as_deref(),
            Some("http://127.0.0.1:8100")
        );
        assert_eq!(listening_vm.variant, BadgeVariant::Success);

        // Listener confirmed on a different port -> Warning + distinguishes cfg and active.
        let drifted = registry
            .mark_listening(&wt, 1, ListeningEndpoint::http_localhost(9000))
            .unwrap();
        let drifted_vm = PortBadgeViewModel::from_badge(&drifted.to_badge());
        assert_eq!(drifted_vm.configured_label, ":8100");
        assert_eq!(drifted_vm.active_label.as_deref(), Some(":9000"));
        assert!(drifted_vm.can_open);
        assert_eq!(drifted_vm.variant, BadgeVariant::Warning);
        assert!(drifted_vm.label.contains("8100"));
        assert!(drifted_vm.label.contains("9000"));

        // On exit, open action is immediately disabled.
        let exited = registry.release_on_exit(&wt, 1, Some(0)).unwrap();
        let exited_vm = PortBadgeViewModel::from_badge(&exited);
        assert!(!exited_vm.can_open);
        assert_eq!(exited_vm.open_url, None);
        assert_eq!(exited_vm.active_label, None);
        assert_eq!(exited_vm.variant, BadgeVariant::Muted);
    }
}
