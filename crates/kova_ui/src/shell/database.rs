//! Integration of `Database Results` (`KOVA-069`) into [`WorkspaceShell`].
//!
//! Coordinates [`DatabaseCommand`] emission, [`DatabaseEvent`] updates,
//! `uniform_list` 120 FPS row rendering, clipboard/file export, keyboard
//! shortcuts inside the data grid, and `Ln, Col` error jumps to `.sql` tabs.

use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    AnyElement, ClipboardItem, Context, IntoElement as _, ParentElement as _, ScrollStrategy,
    SharedString, Styled as _, Window, div, px, uniform_list,
};

use super::{DragState, DragTarget, Palette, WorkspaceShell};
use crate::controls::TextInputEvent;
use crate::database::export::{
    ExportFormat, ExportOptions, ExportScope, export_rows, export_tsv, write_export_to_path,
};
use crate::database::grid::{
    DataGridAction, DataGridActionHandler, GRID_COL_DEFAULT_WIDTH_PX,
    render_database_result_tab_content, render_database_results_panel, render_grid_row,
};
use crate::database::{
    DataSourceId, DatabaseCommand, DatabaseEvent, DatabaseResultsModel, Editability,
    EnvironmentTag, FilterMode, QueryOutcome,
};
use crate::dock::{DockToolId, FocusedRegion, PaneId, ProblemEntry, ProblemSeverity};
use crate::document::StatusKind;
use crate::theme::KovaTheme;

impl WorkspaceShell {
    /// Returns the headless `Database Results` multi-tab state.
    #[must_use]
    pub const fn database_results(&self) -> &DatabaseResultsModel {
        &self.db_results
    }

    /// Returns a mutable reference to the headless `Database Results` multi-tab state.
    pub const fn database_results_mut(&mut self) -> &mut DatabaseResultsModel {
        &mut self.db_results
    }

    fn send_db_command(&self, command: DatabaseCommand) {
        if let Some(sink) = &self.db_sink {
            sink(command);
        }
    }

    /// Returns the `query_id` if the active tab in the active center editor pane is a hosted DB table view.
    #[must_use]
    pub(super) fn active_db_result_tab_query_id(&self) -> Option<u64> {
        let pane = self.panes.get(&self.active_pane)?;
        let tab_id = pane.tabs.active_tab_id()?;
        pane.db_result_tabs.get(&tab_id).copied()
    }

    /// Returns `true` when `query_id` is hosted inside any center editor pane tab.
    #[must_use]
    pub(super) fn is_db_query_in_editor_tab(&self, query_id: u64) -> bool {
        self.panes
            .values()
            .any(|pane| pane.db_result_tabs.values().any(|&qid| qid == query_id))
    }

    pub(super) fn has_bottom_db_results(&self) -> bool {
        self.db_results
            .tabs
            .iter()
            .any(|tab| !self.is_db_query_in_editor_tab(tab.query_id))
    }

    fn bottom_active_db_query_id(&self) -> Option<u64> {
        if let Some(active_id) = self.db_results.active_tab_id
            && !self.is_db_query_in_editor_tab(active_id)
            && self.db_results.has_tab(active_id)
        {
            return Some(active_id);
        }
        self.db_results
            .tabs
            .iter()
            .rev()
            .find(|tab| !self.is_db_query_in_editor_tab(tab.query_id))
            .map(|tab| tab.query_id)
    }

    fn bottom_panel_db_results(&self) -> DatabaseResultsModel {
        let mut filtered = DatabaseResultsModel::new();
        filtered.tabs = self
            .db_results
            .tabs
            .iter()
            .filter(|tab| !self.is_db_query_in_editor_tab(tab.query_id))
            .cloned()
            .collect();
        filtered.active_tab_id = self.bottom_active_db_query_id();
        filtered
    }

    /// Opens or focuses a center editor tab displaying a database table / query result set.
    pub(super) fn open_or_update_db_result_editor_tab(
        &mut self,
        source_id: &DataSourceId,
        title: &str,
        query_id: u64,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let path = PathBuf::from(format!("<db-table>/{}/{title}", source_id.0));
        let existing_pane = self.panes.iter().find_map(|(&pane_id, pane)| {
            pane.tabs.find_by_path(&path).map(|tab| (pane_id, tab.id))
        });

        let target_pane = if let Some((pane_id, tab_id)) = existing_pane {
            if let Some(pane) = self.panes.get_mut(&pane_id) {
                pane.tabs.select_tab(tab_id);
                pane.db_result_tabs.insert(tab_id, query_id);
            }
            pane_id
        } else {
            let pane_id = self.active_pane;
            if let Some(pane) = self.panes.get_mut(&pane_id) {
                let tab_id = pane
                    .tabs
                    .open_or_focus(Some(path.as_path()), title.to_owned(), "SQL");
                pane.db_result_tabs.insert(tab_id, query_id);
            }
            pane_id
        };

        self.db_results.select_tab(query_id);
        if self.dock_layout.bottom_open == Some(DockToolId::DatabaseResults)
            && !self.has_bottom_db_results()
        {
            self.dock_layout.bottom_open = None;
        }
        self.set_active_pane(target_pane, cx);
        self.focus_active_editor(window, cx);
    }

    /// Applies an asynchronous result/DML [`DatabaseEvent`] from the database host,
    /// routing to the owning worktree snapshot when the event targets an inactive worktree (`KOVA-109`).
    pub(super) fn apply_db_results_event(
        &mut self,
        event: DatabaseEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(target_wt) = self.resolve_db_results_target_worktree(&event)
            && !self.matches_active_worktree(Some(&target_wt))
        {
            if let Some(snapshot) = self.snapshot_for_worktree_mut(&target_wt) {
                snapshot.db_results.apply_event(event);
            }
            cx.notify();
            return;
        }

        let standalone_table_started = match &event {
            DatabaseEvent::QueryStarted {
                query_id,
                console_id: None,
                tab_title,
                source_id,
                ..
            } => Some((source_id.clone(), tab_title.clone(), *query_id)),
            _ => None,
        };
        let event_query_id = match &event {
            DatabaseEvent::QueryStarted { query_id, .. }
            | DatabaseEvent::QuerySucceeded { query_id, .. }
            | DatabaseEvent::StatementExecuted { query_id, .. }
            | DatabaseEvent::QueryFailed { query_id, .. }
            | DatabaseEvent::QueryCancelled { query_id, .. }
            | DatabaseEvent::DmlBatchFinished { query_id, .. } => Some(*query_id),
            _ => None,
        };
        let should_open_panel = matches!(
            event,
            DatabaseEvent::QueryStarted {
                console_id: Some(_),
                ..
            } | DatabaseEvent::QuerySucceeded { .. }
                | DatabaseEvent::StatementExecuted { .. }
                | DatabaseEvent::QueryFailed { .. }
        );

        if let DatabaseEvent::QueryFailed { ref error, .. } = event {
            self.sync_sql_error_to_problems(error);
        }

        if let DatabaseEvent::DmlBatchFinished {
            outcome: Ok(ref success),
            ..
        } = event
        {
            self.set_notice(
                StatusKind::Info,
                format!("✓ {} ({} ms)", success.message, success.execution_ms),
                cx,
            );
        }

        self.db_results.apply_event(event);
        if let Some((source_id, tab_title, query_id)) = standalone_table_started {
            self.db_studio_active_source = Some(source_id.clone());
            self.db_studio_active_tab = Some(super::db_studio::DbStudioTab::TableResult(query_id));
            if self.is_database_studio_active() {
                self.db_explorer.set_focused_source(Some(source_id));
                self.db_results.select_tab(query_id);
                self.dock_layout.focused = FocusedRegion::EditorPane(self.active_pane);
                window.focus(&self.focus_handle);
            } else {
                self.open_or_update_db_result_editor_tab(
                    &source_id, &tab_title, query_id, window, cx,
                );
            }
        } else if should_open_panel
            && !self.is_database_studio_active()
            && !event_query_id.is_some_and(|qid| self.is_db_query_in_editor_tab(qid))
        {
            self.dock_layout.bottom_open = Some(DockToolId::DatabaseResults);
            if self.dock_layout.focused != FocusedRegion::BottomPanel {
                let _ = window;
            }
        }
        cx.notify();
    }

    fn resolve_db_results_target_worktree(
        &self,
        event: &DatabaseEvent,
    ) -> Option<kova_core::WorktreeId> {
        match event {
            DatabaseEvent::QueryStarted {
                worktree_id: Some(wt),
                ..
            } => Some(wt.clone()),
            DatabaseEvent::QueryStarted { query_id, .. }
            | DatabaseEvent::QuerySucceeded { query_id, .. }
            | DatabaseEvent::StatementExecuted { query_id, .. }
            | DatabaseEvent::QueryFailed { query_id, .. }
            | DatabaseEvent::QueryCancelled { query_id, .. }
            | DatabaseEvent::DmlBatchFinished { query_id, .. } => {
                if self.db_results.has_tab(*query_id) {
                    return self.active_worktree_id();
                }
                if let Some(pending) = self.pending_sql_executions.get(query_id)
                    && let Some(wt) = pending.worktree_id.as_ref()
                {
                    return Some(wt.clone());
                }
                self.worktree_snapshots
                    .iter()
                    .find(|(_, snap)| snap.db_results.has_tab(*query_id))
                    .map(|(key, _)| key.worktree_id.clone())
            }
            _ => None,
        }
    }

    fn sync_sql_error_to_problems(&mut self, error: &crate::database::SqlErrorInfo) {
        let (line_opt, col_opt) = error.resolved_line_col();
        let Some(line) = line_opt else {
            return;
        };
        let active_sql_file = self.active_document_key().filter(|p| {
            p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "sql" | "ddl" | "psql" | "hql"
                )
            })
        });
        let Some(sql_path) = active_sql_file else {
            return;
        };
        let key = sql_path.to_string_lossy().into_owned();
        self.bottom_panel.set_build_problems(
            &key,
            vec![ProblemEntry {
                file: key.clone(),
                line,
                col: col_opt.unwrap_or(1),
                severity: ProblemSeverity::Error,
                message: error.message.clone(),
            }],
        );
    }

    pub(super) fn render_db_results_badge(&self, p: Palette) -> Option<gpui::Div> {
        let bottom_results = self.bottom_panel_db_results();
        let (source, has_error) = bottom_results.bottom_tab_badge();
        if source.is_none() && !has_error {
            return None;
        }
        let dot_color = if has_error { p.error } else { p.run_icon };
        let label = if has_error {
            source.map_or_else(|| "SQL Error".to_owned(), |s| format!("{s} · Error"))
        } else {
            source.unwrap_or_default().to_owned()
        };
        Some(
            div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(if has_error { p.error } else { p.border_subtle })
                .flex()
                .items_center()
                .gap(px(4.0))
                .text_size(px(10.0))
                .text_color(if has_error { p.error } else { p.text_secondary })
                .child(div().size(px(5.0)).rounded(px(2.5)).bg(dot_color))
                .child(label),
        )
    }

    fn db_grid_handler(cx: &Context<'_, Self>) -> DataGridActionHandler {
        let listener = cx.listener(|this, action: &DataGridAction, window, cx| {
            this.dock_layout.focus(FocusedRegion::BottomPanel);
            if let Some(qid) = this.bottom_active_db_query_id() {
                this.db_results.select_tab(qid);
            }
            this.handle_db_grid_action(action, window, cx);
        });
        Rc::new(move |action, window, cx| listener(&action, window, cx))
    }

    fn db_editor_grid_handler(
        pane_id: PaneId,
        query_id: u64,
        cx: &Context<'_, Self>,
    ) -> DataGridActionHandler {
        let listener = cx.listener(move |this, action: &DataGridAction, window, cx| {
            this.set_active_pane(pane_id, cx);
            this.dock_layout.focus(FocusedRegion::EditorPane(pane_id));
            this.db_results.select_tab(query_id);
            this.handle_db_grid_action(action, window, cx);
        });
        Rc::new(move |action, window, cx| listener(&action, window, cx))
    }

    /// Renders a standalone DB table / result set directly inside a center editor tab.
    pub(super) fn render_db_result_editor_body(
        &self,
        pane_id: PaneId,
        query_id: u64,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let theme = cx.global::<KovaTheme>();
        let Some(tab) = self.db_results.tab(query_id) else {
            return div()
                .flex_1()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .child("Loading table data…")
                .into_any_element();
        };
        let handler = Self::db_editor_grid_handler(pane_id, query_id, cx);
        let scroll = self.db_grid_scroll.clone();
        let list_id = SharedString::from(format!("editor-db-grid-{}-{}", pane_id.0, query_id));
        render_database_result_tab_content(
            tab,
            self.db_export_menu_open,
            theme,
            &handler,
            &|row_count| {
                uniform_list(
                    list_id.clone(),
                    row_count,
                    cx.processor(move |this, range: Range<usize>, _window, cx| {
                        this.render_db_grid_rows_for(pane_id, query_id, range, cx)
                    }),
                )
                .track_scroll(scroll.clone())
                .flex_1()
                .w_full()
                .min_h(px(0.0))
                .into_any_element()
            },
        )
    }

    fn render_db_grid_rows_for(
        &mut self,
        pane_id: PaneId,
        query_id: u64,
        range: Range<usize>,
        cx: &mut Context<'_, Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.global::<KovaTheme>().clone();
        let handler = Self::db_editor_grid_handler(pane_id, query_id, cx);
        let Some(grid) = self.db_results.grid_for(query_id) else {
            return Vec::new();
        };
        let total = grid.visible_rows.len();
        let end = range.end.min(total);
        let start = range.start.min(end);
        (start..end)
            .map(|vis_row| render_grid_row(vis_row, grid, &theme, &handler))
            .collect()
    }

    /// Renders the `Database Results` bottom panel body with virtualized `uniform_list`.
    pub(super) fn render_db_results_body(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.global::<KovaTheme>();
        let handler = Self::db_grid_handler(cx);
        let scroll = self.db_grid_scroll.clone();
        let bottom_results = self.bottom_panel_db_results();
        render_database_results_panel(
            &bottom_results,
            self.db_export_menu_open,
            theme,
            &handler,
            &|row_count| {
                uniform_list(
                    "database-results-grid",
                    row_count,
                    cx.processor(Self::render_db_grid_rows),
                )
                .track_scroll(scroll.clone())
                .flex_1()
                .w_full()
                .min_h(px(0.0))
                .into_any_element()
            },
        )
    }

    fn render_db_grid_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.global::<KovaTheme>().clone();
        let handler = Self::db_grid_handler(cx);
        let Some(grid) = self
            .bottom_active_db_query_id()
            .and_then(|qid| self.db_results.grid_for(qid))
        else {
            return Vec::new();
        };
        let total = grid.visible_rows.len();
        let end = range.end.min(total);
        let start = range.start.min(end);
        (start..end)
            .map(|vis_row| render_grid_row(vis_row, grid, &theme, &handler))
            .collect()
    }

    #[allow(
        clippy::too_many_lines,
        reason = "central action router for Database Results toolbar, grid, inspector, export, and error jumps"
    )]
    pub(super) fn handle_db_grid_action(
        &mut self,
        action: &DataGridAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match *action {
            DataGridAction::SelectTab(qid) => {
                self.db_export_menu_open = false;
                self.db_results.select_tab(qid);
            }
            DataGridAction::TogglePinTab(qid) => self.db_results.toggle_pin(qid),
            DataGridAction::CloseTab(qid) => {
                self.db_export_menu_open = false;
                self.db_results.close_tab(qid);
            }
            DataGridAction::CancelQuery(qid) => {
                self.send_db_command(DatabaseCommand::CancelQuery { query_id: qid });
            }
            DataGridAction::GoToPage(page) => {
                self.db_export_menu_open = false;
                let Some(tab) = self.db_results.active_tab() else {
                    return;
                };
                let qid = tab.query_id;
                let source_id = tab.source_id.clone();
                if let Some(grid) = self.db_results.active_grid_mut() {
                    let page_size = grid.page.page_size;
                    grid.page_input_focused = false;
                    if let Ok(cmd) = grid.request_page_change(qid, &source_id, page, page_size) {
                        self.send_db_command(cmd);
                    }
                }
            }
            DataGridAction::ChangePageSize(page_size) => {
                self.db_export_menu_open = false;
                let Some(tab) = self.db_results.active_tab() else {
                    return;
                };
                let qid = tab.query_id;
                let source_id = tab.source_id.clone();
                if let Some(grid) = self.db_results.active_grid_mut()
                    && let Ok(cmd) = grid.request_page_change(qid, &source_id, 1, page_size)
                {
                    self.send_db_command(cmd);
                }
            }
            DataGridAction::FocusFilterInput => {
                self.db_export_menu_open = false;
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.filter.focused = true;
                    grid.page_input_focused = false;
                    grid.inspector.editor_focused = false;
                }
                window.focus(&self.focus_handle);
            }
            DataGridAction::ToggleFilterMode => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.filter.mode = match grid.filter.mode {
                        FilterMode::Local => FilterMode::ServerWhere,
                        FilterMode::ServerWhere => FilterMode::Local,
                    };
                    grid.rebuild_view_indices();
                }
            }
            DataGridAction::ClearFilter => {
                let Some(tab) = self.db_results.active_tab() else {
                    return;
                };
                let qid = tab.query_id;
                let source_id = tab.source_id.clone();
                let mut pending_cmd = None;
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.filter.input.clear();
                    if grid.filter.active_server_where.is_some()
                        && let Ok(cmd) = grid.submit_server_where(qid, &source_id, None)
                    {
                        pending_cmd = Some(cmd);
                    }
                    grid.rebuild_view_indices();
                }
                if let Some(cmd) = pending_cmd {
                    self.send_db_command(cmd);
                }
            }
            DataGridAction::FocusPageInput => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.page_input_focused = true;
                    grid.filter.focused = false;
                    grid.inspector.editor_focused = false;
                    let cur = grid.page.page.max(1).to_string();
                    grid.page_input = crate::controls::TextInputState::new(cur);
                }
                window.focus(&self.focus_handle);
            }
            DataGridAction::ToggleSort { col_idx, multi } => {
                let Some(tab) = self.db_results.active_tab() else {
                    return;
                };
                let qid = tab.query_id;
                let source_id = tab.source_id.clone();
                let mut cmd_to_send = None;
                if let Some(grid) = self.db_results.active_grid_mut()
                    && let Ok(Some(cmd)) = grid.toggle_sort(qid, &source_id, col_idx, multi)
                {
                    cmd_to_send = Some(cmd);
                }
                if let Some(cmd) = cmd_to_send {
                    self.send_db_command(cmd);
                }
            }
            DataGridAction::AutoFitColumn(col_idx) => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.auto_fit_column(col_idx);
                }
            }
            DataGridAction::StartColumnResize { col_idx, mouse_x } => {
                if let Some(grid) = self.db_results.active_grid() {
                    let start_w = grid
                        .column_widths
                        .get(col_idx)
                        .copied()
                        .unwrap_or(GRID_COL_DEFAULT_WIDTH_PX);
                    self.drag = Some(DragState {
                        target: DragTarget::DbColumn { col_idx },
                        start_mouse: mouse_x,
                        start_value: start_w,
                    });
                }
            }
            DataGridAction::SelectCell {
                vis_row,
                col_idx,
                extend,
            } => {
                self.db_export_menu_open = false;
                if let Some(grid) = self.db_results.active_grid_mut() {
                    drop(grid.commit_inline_edit());
                    grid.filter.focused = false;
                    grid.page_input_focused = false;
                    grid.inspector.editor_focused = false;
                    grid.selection.select_cell(vis_row, col_idx, extend);
                    if grid.inspector.is_open {
                        grid.inspect_cell(vis_row, col_idx);
                    }
                }
                window.focus(&self.focus_handle);
            }
            DataGridAction::StartInlineEdit { vis_row, col_idx } => {
                self.db_export_menu_open = false;
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.filter.focused = false;
                    grid.page_input_focused = false;
                    grid.inspector.editor_focused = false;
                    drop(grid.start_inline_edit(vis_row, col_idx));
                }
                window.focus(&self.focus_handle);
            }
            DataGridAction::OpenCellContextMenu {
                vis_row,
                col_idx,
                position,
            } => {
                self.open_db_grid_context_menu(vis_row, col_idx, position, window, cx);
                return;
            }
            DataGridAction::ScrollHorizontal(dx) => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.viewport_width_px = (self.viewport_px.0 - 120.0).max(320.0);
                    grid.scroll_horizontal_by(dx);
                }
            }
            DataGridAction::AddRow => {
                if let Some(grid) = self.db_results.active_grid_mut()
                    && let Ok(vis_row) = grid.add_inserted_row()
                {
                    self.db_grid_scroll
                        .scroll_to_item(vis_row, ScrollStrategy::Bottom);
                }
            }
            DataGridAction::DeleteSelectedRows => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    drop(grid.delete_selected_rows());
                }
            }
            DataGridAction::RevertAll => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.revert_all();
                }
            }
            DataGridAction::TogglePreviewSql => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.preview_sql_open = !grid.preview_sql_open;
                }
            }
            DataGridAction::RequestSubmitChanges => {
                self.request_submit_db_changes(false, cx);
            }
            DataGridAction::ConfirmProdSubmit => {
                self.request_submit_db_changes(true, cx);
            }
            DataGridAction::CancelProdSubmit => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.prod_confirm_open = false;
                }
            }
            DataGridAction::ToggleInspector => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    if grid.inspector.is_open {
                        grid.inspector.close();
                    } else {
                        grid.inspect_focused_cell();
                    }
                }
            }
            DataGridAction::CloseInspector => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.inspector.close();
                }
            }
            DataGridAction::SetInspectorMode(mode) => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.inspector.set_mode(mode);
                }
            }
            DataGridAction::ToggleInspectorWrap => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.inspector.word_wrap = !grid.inspector.word_wrap;
                }
            }
            DataGridAction::FocusInspectorEditor => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.inspector.editor_focused = true;
                    grid.filter.focused = false;
                    grid.page_input_focused = false;
                }
                window.focus(&self.focus_handle);
            }
            DataGridAction::ApplyInspectorToCell => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    drop(grid.apply_inspector_to_cell());
                }
            }
            DataGridAction::SetInspectorNull => {
                if let Some(grid) = self.db_results.active_grid_mut()
                    && let Some((row_ref, col_idx)) = grid.inspector.target
                    && grid
                        .apply_cell_edit(row_ref, col_idx, crate::database::DbValue::Null)
                        .is_ok()
                {
                    grid.inspector.is_null = true;
                    grid.inspector.set_text("");
                }
            }
            DataGridAction::CopyInspectorFormatted => {
                if let Some(grid) = self.db_results.active_grid() {
                    let text = grid.inspector.formatted_copy_text();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.set_notice(StatusKind::Info, "Copied formatted value".to_owned(), cx);
                }
            }
            DataGridAction::CopyInspectorMinified => {
                if let Some(grid) = self.db_results.active_grid()
                    && let Some(min) = grid.inspector.minified_copy_text()
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(min));
                    self.set_notice(StatusKind::Info, "Copied minified JSON".to_owned(), cx);
                }
            }
            DataGridAction::ToggleExportMenu => {
                self.db_export_menu_open = !self.db_export_menu_open;
            }
            DataGridAction::RunExport {
                format,
                scope,
                to_file,
            } => {
                self.db_export_menu_open = false;
                self.export_db_grid(format, scope, to_file, window, cx);
            }
            DataGridAction::JumpToSqlError { line, col } => {
                self.jump_to_sql_error(line, col, window, cx);
            }
            DataGridAction::CopySqlError => {
                if let Some(tab) = self.db_results.active_tab()
                    && let QueryOutcome::Error(err_state) = &tab.outcome
                {
                    let text = err_state.info.format_copy_text();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.set_notice(StatusKind::Info, "Copied SQL error details".to_owned(), cx);
                }
            }
            DataGridAction::DismissDmlError => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.dml_error = None;
                }
            }
            DataGridAction::SendResultToAgent => {
                drop(self.trigger_send_active_db_result_to_agent(cx));
            }
        }
        cx.notify();
    }

    fn request_submit_db_changes(&mut self, confirmed_prod: bool, cx: &mut Context<'_, Self>) {
        let Some(tab) = self.db_results.active_tab() else {
            return;
        };
        let qid = tab.query_id;
        let source_id = tab.source_id.clone();
        let env = tab.environment;

        let statements = {
            let Some(grid) = self.db_results.active_grid_mut() else {
                return;
            };
            drop(grid.commit_inline_edit());
            if env == EnvironmentTag::Prod && !confirmed_prod {
                if !grid.pending.is_empty() {
                    grid.prod_confirm_open = true;
                }
                return;
            }
            grid.prod_confirm_open = false;
            match grid.build_dml_batch() {
                Ok(stmts) => stmts,
                Err(reason) => {
                    grid.status_notice = Some(reason.to_string());
                    return;
                }
            }
        };

        let batch_id = self.db_results.next_batch_id();
        self.send_db_command(DatabaseCommand::SubmitChanges {
            batch_id,
            query_id: qid,
            source_id,
            statements,
        });
        self.set_notice(
            StatusKind::Info,
            format!("Submitting DML batch #{batch_id}…"),
            cx,
        );
    }

    pub(super) fn copy_db_grid_selection_as(
        &mut self,
        format: Option<ExportFormat>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(grid) = self.db_results.active_grid() else {
            return;
        };
        let (cols, owned_rows) = grid.export_scope_rows(ExportScope::SelectedRows);
        let row_refs: Vec<&[crate::database::DbValue]> =
            owned_rows.iter().map(Vec::as_slice).collect();
        let row_count = row_refs.len();
        let (text, label) = match format {
            None => (export_tsv(&cols, &row_refs, false), "TSV"),
            Some(fmt) => {
                let mut opts = ExportOptions {
                    format: fmt,
                    scope: ExportScope::SelectedRows,
                    engine: grid.engine,
                    ..ExportOptions::default()
                };
                if let Editability::Editable { target_table } = &grid.page.editability {
                    opts.schema_name.clone_from(&target_table.schema);
                    opts.table_name = Some(target_table.table.clone());
                }
                (export_rows(&cols, &row_refs, &opts), fmt.label())
            }
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.set_notice(
            StatusKind::Info,
            format!("Copied {row_count} row(s) as {label}"),
            cx,
        );
    }

    fn export_db_grid(
        &mut self,
        format: ExportFormat,
        scope: ExportScope,
        to_file: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(tab) = self.db_results.active_tab() else {
            return;
        };
        let default_stem = tab
            .title
            .replace([' ', '/', '\\', ':'], "_")
            .trim_matches('_')
            .to_owned();
        let Some(grid) = self.db_results.active_grid() else {
            return;
        };
        let (cols, owned_rows) = grid.export_scope_rows(scope);
        let row_refs: Vec<&[crate::database::DbValue]> =
            owned_rows.iter().map(Vec::as_slice).collect();
        let row_count = row_refs.len();
        let mut opts = ExportOptions {
            format,
            scope,
            engine: grid.engine,
            ..ExportOptions::default()
        };
        if let Editability::Editable { target_table } = &grid.page.editability {
            opts.schema_name.clone_from(&target_table.schema);
            opts.table_name = Some(target_table.table.clone());
        } else if !default_stem.is_empty() {
            opts.table_name = Some(default_stem.clone());
        }
        let payload = export_rows(&cols, &row_refs, &opts);

        if !to_file {
            cx.write_to_clipboard(ClipboardItem::new_string(payload));
            self.set_notice(
                StatusKind::Info,
                format!("Copied {row_count} row(s) as {}", format.label()),
                cx,
            );
            return;
        }

        let directory = self.project.root().map_or_else(
            || std::env::current_dir().unwrap_or_default(),
            PathBuf::from,
        );
        let stem = if default_stem.is_empty() {
            "export".to_owned()
        } else {
            default_stem
        };
        let suggested = format!("{stem}.{}", format.extension());
        let receiver = cx.prompt_for_new_path(&directory, Some(&suggested));
        cx.spawn_in(window, async move |this, cx| {
            let chosen = receiver.await;
            let Ok(Ok(Some(path))) = chosen else {
                return;
            };
            let filename = path.file_name().map_or_else(
                || path.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            let write_res = cx
                .background_executor()
                .spawn(async move { write_export_to_path(&path, &payload) })
                .await;
            drop(this.update(cx, |shell, cx| match write_res {
                Ok(()) => shell.set_notice(
                    StatusKind::Info,
                    format!("Exported {row_count} row(s) to {filename}"),
                    cx,
                ),
                Err(err) => {
                    shell.set_notice(StatusKind::Error, format!("Export failed: {err}"), cx);
                }
            }));
        })
        .detach();
    }

    fn jump_to_sql_error(
        &mut self,
        line: usize,
        col: usize,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(editor) = self.active_editor().cloned() {
            editor.update(cx, |ed, cx| ed.go_to_line_column(line, Some(col), cx));
            self.focus_active_editor(window, cx);
        }
    }

    /// Keyboard handler for `Database Results` (`⌘C`, `⌘F`, `⌘Enter`, `⌘⌫`, `⌘A`, arrows, `F2`, `Space`).
    #[allow(
        clippy::too_many_lines,
        reason = "routes grid navigation, modifier shortcuts, and focused sub-inputs (filter, inline editor, inspector)"
    )]
    pub(super) fn handle_db_grid_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let in_bottom = self.dock_layout.bottom_open == Some(DockToolId::DatabaseResults)
            && self.dock_layout.focused == FocusedRegion::BottomPanel;
        let studio_qid = self.active_studio_db_result_query_id();
        let in_studio = studio_qid.is_some()
            && self.dock_layout.focused == FocusedRegion::EditorPane(self.active_pane);
        let in_editor = !self.is_database_studio_active()
            && self.dock_layout.focused == FocusedRegion::EditorPane(self.active_pane)
            && self.active_db_result_tab_query_id().is_some();
        if !in_bottom && !in_editor && !in_studio {
            return false;
        }
        if let Some(qid) = studio_qid
            && in_studio
        {
            self.db_results.select_tab(qid);
        } else if let Some(qid) = self.active_db_result_tab_query_id()
            && in_editor
        {
            self.db_results.select_tab(qid);
        }
        let mods = &keystroke.modifiers;
        let key = keystroke.key.as_str();
        let primary = if cfg!(target_os = "macos") {
            mods.platform && !mods.control && !mods.alt
        } else {
            mods.control && !mods.platform && !mods.alt
        };

        // 1. Sub-input focus handling (inline cell editor, filter bar, page box, inspector editor).
        let sub_state = self.db_results.active_grid().map(|g| {
            (
                g.inline_editor.is_some(),
                g.filter.focused,
                g.page_input_focused,
                g.inspector.is_open && g.inspector.editor_focused,
            )
        });

        let Some((inline_open, filter_focused, page_focused, insp_focused)) = sub_state else {
            return match key {
                "escape" if !mods.platform && !mods.control && !mods.alt => {
                    self.focus_active_editor(window, cx);
                    true
                }
                _ => false,
            };
        };

        if inline_open {
            if primary && key == "backspace" {
                if let Some(grid) = self.db_results.active_grid_mut()
                    && let Some(ed) = &mut grid.inline_editor
                {
                    ed.input.clear();
                }
                return true;
            }
            if !mods.platform && !mods.control && !mods.alt {
                let Some(grid) = self.db_results.active_grid_mut() else {
                    return false;
                };
                if key == "tab" {
                    drop(grid.commit_inline_edit());
                    let max_r = grid.visible_rows.len();
                    let max_c = grid.page.columns.len();
                    grid.selection.move_cursor(
                        0,
                        if mods.shift { -1 } else { 1 },
                        max_r,
                        max_c,
                        false,
                    );
                    return true;
                }
                if let Some(ed) = &mut grid.inline_editor {
                    match ed.input.handle_named_key(key) {
                        TextInputEvent::Submit => {
                            drop(grid.commit_inline_edit());
                            return true;
                        }
                        TextInputEvent::Cancel => {
                            grid.cancel_inline_edit();
                            return true;
                        }
                        TextInputEvent::Edited => return true,
                        TextInputEvent::Ignored => {
                            if let Some(ch) = keystroke.key_char.as_deref()
                                && ed.input.insert(ch) == TextInputEvent::Edited
                            {
                                return true;
                            }
                        }
                    }
                }
            }
            return true;
        }

        if filter_focused {
            if primary && key == "backspace" {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.filter.input.clear();
                    grid.rebuild_view_indices();
                }
                return true;
            }
            if !mods.platform && !mods.control && !mods.alt {
                let mut server_cmd = None;
                let Some(tab) = self.db_results.active_tab() else {
                    return false;
                };
                let qid = tab.query_id;
                let source_id = tab.source_id.clone();
                if let Some(grid) = self.db_results.active_grid_mut() {
                    match grid.filter.input.handle_named_key(key) {
                        TextInputEvent::Submit => {
                            if grid.filter.mode == FilterMode::ServerWhere {
                                let expr = Some(grid.filter.input.text().to_owned());
                                if let Ok(cmd) = grid.submit_server_where(qid, &source_id, expr) {
                                    server_cmd = Some(cmd);
                                }
                            } else {
                                grid.filter.focused = false;
                            }
                        }
                        TextInputEvent::Cancel => {
                            if grid.filter.input.text().is_empty() {
                                grid.filter.focused = false;
                            } else {
                                grid.filter.input.clear();
                                if grid.filter.mode == FilterMode::Local {
                                    grid.rebuild_view_indices();
                                } else if grid.filter.active_server_where.is_some()
                                    && let Ok(cmd) = grid.submit_server_where(qid, &source_id, None)
                                {
                                    server_cmd = Some(cmd);
                                }
                            }
                        }
                        TextInputEvent::Edited => {
                            if grid.filter.mode == FilterMode::Local {
                                grid.rebuild_view_indices();
                            }
                        }
                        TextInputEvent::Ignored => {
                            if let Some(ch) = keystroke.key_char.as_deref()
                                && grid.filter.input.insert(ch) == TextInputEvent::Edited
                                && grid.filter.mode == FilterMode::Local
                            {
                                grid.rebuild_view_indices();
                            }
                        }
                    }
                }
                if let Some(cmd) = server_cmd {
                    self.send_db_command(cmd);
                }
                return true;
            }
            return false;
        }

        if page_focused {
            if !mods.platform && !mods.control && !mods.alt {
                let mut page_cmd = None;
                let Some(tab) = self.db_results.active_tab() else {
                    return false;
                };
                let qid = tab.query_id;
                let source_id = tab.source_id.clone();
                if let Some(grid) = self.db_results.active_grid_mut() {
                    match grid.page_input.handle_named_key(key) {
                        TextInputEvent::Submit => {
                            if let Ok(target) = grid.page_input.text().trim().parse::<usize>()
                                && let Ok(cmd) = grid.request_page_change(
                                    qid,
                                    &source_id,
                                    target,
                                    grid.page.page_size,
                                )
                            {
                                page_cmd = Some(cmd);
                            }
                            grid.page_input_focused = false;
                        }
                        TextInputEvent::Cancel => {
                            grid.page_input_focused = false;
                        }
                        TextInputEvent::Edited => {}
                        TextInputEvent::Ignored => {
                            if let Some(ch) = keystroke.key_char.as_deref()
                                && ch.chars().all(|c| c.is_ascii_digit())
                            {
                                let _ = grid.page_input.insert(ch);
                            }
                        }
                    }
                }
                if let Some(cmd) = page_cmd {
                    self.send_db_command(cmd);
                }
                return true;
            }
            return false;
        }

        if insp_focused {
            if primary && key == "enter" {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    drop(grid.apply_inspector_to_cell());
                }
                return true;
            }
            if key == "escape" && !mods.platform && !mods.control && !mods.alt {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.inspector.editor_focused = false;
                }
                return true;
            }
            if !mods.platform && !mods.control && !mods.alt {
                let text = keystroke.key_char.as_deref();
                if let Some(grid) = self.db_results.active_grid_mut() {
                    return grid.inspector.handle_key(key, text);
                }
            }
            return false;
        }

        // 2. Grid cell-level modifier shortcuts (handled BEFORE shell's modifier early-return!).
        if primary {
            match key {
                "c" => {
                    if let Some(text) = self
                        .db_results
                        .active_grid()
                        .and_then(crate::database::DataGridState::copy_selection_text)
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        self.set_notice(
                            StatusKind::Info,
                            "Copied selection to clipboard".to_owned(),
                            cx,
                        );
                    }
                    return true;
                }
                "f" => {
                    if let Some(grid) = self.db_results.active_grid_mut() {
                        grid.filter.focused = true;
                    }
                    return true;
                }
                "a" => {
                    if let Some(grid) = self.db_results.active_grid_mut() {
                        let r = grid.visible_rows.len();
                        let c = grid.page.columns.len();
                        grid.selection.select_all(r, c);
                    }
                    return true;
                }
                "enter" => {
                    self.request_submit_db_changes(false, cx);
                    return true;
                }
                "backspace" => {
                    if let Some(grid) = self.db_results.active_grid_mut()
                        && let Some((vr, c)) = grid.selection.focus
                    {
                        drop(grid.set_cell_null(vr, c));
                    }
                    return true;
                }
                "home" => {
                    if let Some(grid) = self.db_results.active_grid_mut() {
                        let r = grid.visible_rows.len();
                        let c = grid.page.columns.len();
                        grid.selection.select_cell(0, 0, mods.shift);
                        if r > 0 && c > 0 {
                            self.db_grid_scroll.scroll_to_item(0, ScrollStrategy::Top);
                        }
                    }
                    return true;
                }
                "end" => {
                    if let Some(grid) = self.db_results.active_grid_mut() {
                        let r = grid.visible_rows.len();
                        let c = grid.page.columns.len();
                        if r > 0 && c > 0 {
                            grid.selection.select_cell(r - 1, c - 1, mods.shift);
                            self.db_grid_scroll
                                .scroll_to_item(r - 1, ScrollStrategy::Bottom);
                        }
                    }
                    return true;
                }
                _ => return false,
            }
        }

        if mods.alt && !mods.platform && !mods.control && key == "space" {
            if let Some(grid) = self.db_results.active_grid_mut() {
                if grid.inspector.is_open {
                    grid.inspector.close();
                } else {
                    grid.inspect_focused_cell();
                }
            }
            return true;
        }

        if mods.platform || mods.control || mods.alt {
            return false;
        }

        // 3. Plain cell-navigation & action keys.
        let Some(grid) = self.db_results.active_grid_mut() else {
            return false;
        };
        let max_r = grid.visible_rows.len();
        let max_c = grid.page.columns.len();
        match key {
            "up" => {
                grid.selection.move_cursor(-1, 0, max_r, max_c, mods.shift);
            }
            "down" => {
                grid.selection.move_cursor(1, 0, max_r, max_c, mods.shift);
            }
            "left" => {
                grid.selection.move_cursor(0, -1, max_r, max_c, mods.shift);
            }
            "right" => {
                grid.selection.move_cursor(0, 1, max_r, max_c, mods.shift);
            }
            "tab" => {
                grid.selection
                    .move_cursor(0, if mods.shift { -1 } else { 1 }, max_r, max_c, false);
            }
            "home" => {
                if let Some((vr, _)) = grid.selection.focus {
                    grid.selection.select_cell(vr, 0, mods.shift);
                }
            }
            "end" => {
                if let Some((vr, _)) = grid.selection.focus
                    && max_c > 0
                {
                    grid.selection.select_cell(vr, max_c - 1, mods.shift);
                }
            }
            "pageup" => {
                grid.selection.move_cursor(-10, 0, max_r, max_c, mods.shift);
            }
            "pagedown" => {
                grid.selection.move_cursor(10, 0, max_r, max_c, mods.shift);
            }
            "space" => {
                if grid.inspector.is_open {
                    grid.inspector.close();
                } else {
                    grid.inspect_focused_cell();
                }
                return true;
            }
            "f2" | "enter" => {
                if let Some((vr, c)) = grid.selection.focus {
                    drop(grid.start_inline_edit(vr, c));
                }
                return true;
            }
            "delete" => {
                if let Some((vr, c)) = grid.selection.focus {
                    drop(grid.set_cell_null(vr, c));
                }
                return true;
            }
            "/" => {
                grid.filter.focused = true;
                return true;
            }
            "escape" => {
                if grid.inspector.is_open {
                    grid.inspector.close();
                } else if grid.preview_sql_open {
                    grid.preview_sql_open = false;
                } else if grid.prod_confirm_open {
                    grid.prod_confirm_open = false;
                } else {
                    self.focus_active_editor(window, cx);
                }
                return true;
            }
            _ => return false,
        }

        if let Some((vr, _)) = self
            .db_results
            .active_grid()
            .and_then(|g| g.selection.focus)
        {
            self.db_grid_scroll
                .scroll_to_item(vr, ScrollStrategy::Center);
            if let Some(grid) = self.db_results.active_grid_mut()
                && grid.inspector.is_open
            {
                grid.inspect_focused_cell();
            }
        }
        true
    }
}
