//! Dedicated full-focus **Database Studio** workspace mode (`⌘6`).
//!
//! When the user activates Database (`⌘6` or clicking the cylinder icon on the left rail),
//! Kova switches the entire main area into a dedicated `TablePlus` / `DataGrip`-style workspace:
//! - Left column: `Database Explorer` (schemas, tables, columns, indexes).
//! - Main + right area (100% width, Terminal hidden, Code tabs hidden):
//!   - Dedicated Database-only tab bar (Tables + SQL Query Consoles + `+ New SQL` + `← Code`).
//!   - Full-width Data Grid for open tables (with `WHERE`, pagination, DML, `Inspect`, `Export`, `Send to Agent`).
//!   - Vertical SQL Console split (SQL Editor + `render_console_header` on top, live Data Grid results below).
//!   - Modern Connections Hub empty state when no database tabs are open yet.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement as _, IntoElement as _,
    MouseButton, MouseDownEvent, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use super::{ISLAND_RADIUS_PX, Palette, WorkspaceShell, render_small_close_icon};
use crate::controls::ControlPalette;
use crate::database::console::{render_console_header, render_env_badge};
use crate::database::explorer::{render_engine_icon, render_header_database_icon};
use crate::database::{
    ConnectionStatus, DataSourceId, DatabaseCommand, DbObjectKind, EnvironmentTag, LoadState,
    RefreshScope,
};
use crate::dock::{DockToolId, FocusedRegion, PaneId, TabId};
use crate::document::StatusKind;
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Active tab selected inside the dedicated Database Studio workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DbStudioTab {
    /// Standalone table / query result hosted in `self.db_results`.
    TableResult(u64),
    /// Interactive SQL Query Console hosted in `self.query_consoles`.
    Console(PathBuf),
}

/// Vertical split layout mode for a Database Studio SQL Console tab when results are present.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum DbStudioConsoleLayout {
    /// SQL editor takes 100% of the studio canvas.
    SqlOnly,
    /// Balanced vertical split with SQL editor on top and results Data Grid below.
    #[default]
    Split,
    /// Results Data Grid takes 100% of the studio canvas.
    ResultsOnly,
}

impl DbStudioConsoleLayout {
    const ALL: [Self; 3] = [Self::SqlOnly, Self::Split, Self::ResultsOnly];

    const fn label(self) -> &'static str {
        match self {
            Self::SqlOnly => "SQL",
            Self::Split => "Split",
            Self::ResultsOnly => "Grid",
        }
    }
}

impl WorkspaceShell {
    /// Returns `true` when Kova is currently in dedicated full-focus **Database Studio** mode.
    #[must_use]
    pub(super) fn is_database_studio_active(&self) -> bool {
        self.dock_layout.left_open == Some(DockToolId::Database)
    }

    /// Returns `true` if `tab_id` in `pane` is a database table or virtual SQL console tab
    /// that belongs in Database Studio rather than the Code editor tab strip.
    pub(super) fn is_database_studio_pane_tab(
        &self,
        pane_id: PaneId,
        tab_id: TabId,
        path: Option<&Path>,
    ) -> bool {
        if self
            .panes
            .get(&pane_id)
            .is_some_and(|pane| pane.db_result_tabs.contains_key(&tab_id))
        {
            return true;
        }
        path.is_some_and(|p| p.to_string_lossy().starts_with("kova-console://"))
    }

    /// Returns the active standalone table/result `query_id` currently displayed in Database Studio.
    ///
    /// Returns `None` while a SQL Console editor is active so typing and cursor navigation stay
    /// bound to the SQL editor rather than the results grid.
    #[must_use]
    pub(super) fn active_studio_db_result_query_id(&self) -> Option<u64> {
        if !self.is_database_studio_active() {
            return None;
        }
        match self.resolved_db_studio_active_tab()? {
            DbStudioTab::TableResult(qid) => Some(qid),
            DbStudioTab::Console(_) => None,
        }
    }

    /// Called right before entering Database Studio (`⌘6`): remembers the user's current code tab
    /// so returning to Code (`⌘1`) lands back on the exact file they were editing.
    pub(super) fn on_enter_database_studio(&mut self) {
        if let Some(pane) = self.panes.get(&self.active_pane)
            && let Some(active_id) = pane.tabs.active_tab_id()
            && let Some(tab) = pane.tabs.active_tab()
            && !self.is_database_studio_pane_tab(self.active_pane, active_id, tab.path.as_deref())
        {
            self.last_code_tab_id = Some(active_id);
        }
        // Ensure a valid studio tab is focused if any DB tab is open.
        self.db_studio_active_tab = self.resolved_db_studio_active_tab();
        self.db_explorer
            .set_focused_source(self.db_studio_active_source.clone());
    }

    /// Called when switching back from Database Studio to Code (`⌘1`, `⌘9`, or `← Code`).
    pub(super) fn on_leave_database_studio(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.db_explorer.set_focused_source(None);
        let pane_id = self.active_pane;
        let current_is_db = self
            .panes
            .get(&pane_id)
            .and_then(|pane| {
                let id = pane.tabs.active_tab_id()?;
                let tab = pane.tabs.active_tab()?;
                Some(self.is_database_studio_pane_tab(pane_id, id, tab.path.as_deref()))
            })
            .unwrap_or(false);
        if !current_is_db {
            return;
        }
        let restore_id = self.last_code_tab_id.filter(|&id| {
            self.panes
                .get(&pane_id)
                .is_some_and(|pane| pane.tabs.tabs().iter().any(|t| t.id == id))
        });
        let fallback_code_id = restore_id.or_else(|| {
            self.panes.get(&pane_id).and_then(|pane| {
                pane.tabs.tabs().iter().find_map(|tab| {
                    (!self.is_database_studio_pane_tab(pane_id, tab.id, tab.path.as_deref()))
                        .then_some(tab.id)
                })
            })
        });
        if let Some(code_tab_id) = fallback_code_id {
            self.select_tab(pane_id, code_tab_id, window, cx);
        }
    }

    /// Switches back from Database Studio to the Code workspace (`Files` dock).
    pub(super) fn return_to_code_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.is_database_studio_active() {
            self.toggle_tool(DockToolId::Project, window, cx);
        }
    }

    /// Resolves the currently active Database Studio tab, falling back to the most recent open
    /// SQL console or table result if the previously active tab was closed.
    pub(super) fn resolved_db_studio_active_tab(&self) -> Option<DbStudioTab> {
        if let Some(ref current) = self.db_studio_active_tab {
            let valid = match current {
                DbStudioTab::TableResult(qid) => self.db_results.has_tab(*qid),
                DbStudioTab::Console(path) => self.query_consoles.contains_key(path),
            };
            if valid {
                return Some(current.clone());
            }
        }
        if let Some(qid) = self.db_results.active_tab_id
            && self.db_results.has_tab(qid)
            && self.is_standalone_studio_result(qid)
        {
            return Some(DbStudioTab::TableResult(qid));
        }
        if let Some(tab) = self
            .db_results
            .tabs
            .iter()
            .rev()
            .find(|t| self.is_standalone_studio_result(t.query_id))
        {
            return Some(DbStudioTab::TableResult(tab.query_id));
        }
        self.studio_console_paths()
            .into_iter()
            .next()
            .map(DbStudioTab::Console)
    }

    fn is_standalone_studio_result(&self, query_id: u64) -> bool {
        self.db_results
            .tab(query_id)
            .is_some_and(|t| t.console_id.is_none())
    }

    fn latest_result_for_console(&self, console_path: &Path) -> Option<u64> {
        let console = self.query_consoles.get(console_path)?;
        let cid = console.console_id;
        self.db_results
            .tabs
            .iter()
            .rev()
            .find(|t| t.console_id == Some(cid))
            .map(|t| t.query_id)
    }

    fn studio_console_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<(u64, PathBuf)> = self
            .query_consoles
            .iter()
            .filter(|(p, _)| p.to_string_lossy().starts_with("kova-console://"))
            .map(|(p, c)| (c.console_id.0, p.clone()))
            .collect();
        paths.sort_by_key(|(id, _)| *id);
        paths.into_iter().map(|(_, p)| p).collect()
    }

    fn select_db_studio_tab(
        &mut self,
        tab: DbStudioTab,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.db_studio_active_tab = Some(tab.clone());
        match tab {
            DbStudioTab::TableResult(qid) => {
                self.db_results.select_tab(qid);
                self.dock_layout.focused = FocusedRegion::EditorPane(self.active_pane);
                window.focus(&self.focus_handle);
            }
            DbStudioTab::Console(path) => {
                let target = self.panes.iter().find_map(|(&pane_id, pane)| {
                    pane.tabs.find_by_path(&path).map(|t| (pane_id, t.id))
                });
                if let Some((pane_id, tab_id)) = target {
                    self.select_tab(pane_id, tab_id, window, cx);
                }
            }
        }
        cx.notify();
    }

    fn close_db_studio_tab(
        &mut self,
        tab: DbStudioTab,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match tab {
            DbStudioTab::TableResult(qid) => {
                self.db_results.close_tab(qid);
                for pane in self.panes.values_mut() {
                    let matching_tabs: Vec<TabId> = pane
                        .db_result_tabs
                        .iter()
                        .filter_map(|(&tid, &id)| (id == qid).then_some(tid))
                        .collect();
                    for tid in matching_tabs {
                        pane.db_result_tabs.remove(&tid);
                        pane.tabs.close_tab(tid);
                    }
                }
            }
            DbStudioTab::Console(path) => {
                let console_id = self.query_consoles.remove(&path).map(|c| c.console_id);
                if let Some(cid) = console_id {
                    let attached: Vec<u64> = self
                        .db_results
                        .tabs
                        .iter()
                        .filter_map(|t| (t.console_id == Some(cid)).then_some(t.query_id))
                        .collect();
                    for qid in attached {
                        self.db_results.close_tab(qid);
                    }
                }
                let target = self.panes.iter().find_map(|(&pane_id, pane)| {
                    pane.tabs.find_by_path(&path).map(|t| (pane_id, t.id))
                });
                if let Some((pane_id, tab_id)) = target {
                    self.close_tab(pane_id, tab_id, window, cx);
                }
            }
        }
        self.db_studio_active_tab = self.resolved_db_studio_active_tab();
        cx.notify();
    }

    /// Enters a specific data source inside Database Studio, automatically connecting if needed.
    pub(super) fn enter_db_studio_source(
        &mut self,
        source_id: DataSourceId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let already_connected = self.db_explorer.source_entry(&source_id).is_some_and(|e| {
            matches!(
                e.summary.status,
                ConnectionStatus::Connected { .. } | ConnectionStatus::Connecting
            )
        });
        self.db_studio_active_source = Some(source_id.clone());
        self.db_explorer.set_focused_source(Some(source_id.clone()));
        if !already_connected {
            self.dispatch_database_command(
                DatabaseCommand::Refresh {
                    source_id,
                    scope: RefreshScope::Source,
                },
                window,
                cx,
            );
            self.set_notice(
                StatusKind::Info,
                "Connecting to data source…".to_owned(),
                cx,
            );
        } else if let Some(schema) = self.db_explorer.preferred_unloaded_schema(&source_id) {
            self.dispatch_database_command(
                DatabaseCommand::Refresh {
                    source_id,
                    scope: RefreshScope::Schema(schema),
                },
                window,
                cx,
            );
        }
        cx.notify();
    }

    /// Leaves the active connection and returns to the full-screen Connections Launcher.
    pub(super) fn leave_db_studio_source(&mut self, cx: &mut Context<'_, Self>) {
        self.db_studio_active_source = None;
        self.db_explorer.set_focused_source(None);
        cx.notify();
    }

    fn open_new_studio_console(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(source_id) = self.db_studio_active_source.clone() {
            let _ = self.open_query_console(source_id, None, window, cx);
            return;
        }
        if let Some(cmd) = self.db_explorer.open_console_command() {
            self.dispatch_database_command(cmd, window, cx);
            return;
        }
        let first_source = self
            .db_explorer
            .visible_sources()
            .into_iter()
            .next()
            .map(|entry| entry.summary.config.id.clone());
        if let Some(source_id) = first_source {
            self.db_studio_active_source = Some(source_id.clone());
            let _ = self.open_query_console(source_id, None, window, cx);
        } else {
            self.open_add_data_source_modal(None, window, cx);
        }
    }

    /// Renders the dedicated full-focus **Database Studio** main island.
    ///
    /// - When no connection has been entered yet (`db_studio_active_source == None`): renders the
    ///   full-screen **Connections Launcher** (no redundant left sidebar; double-click to enter).
    /// - Once a connection is entered: renders the Studio tab bar (with `← Connections`), active
    ///   table Data Grid or SQL Console split, or the connection's Quick-Start view.
    pub(super) fn render_database_studio_island(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<KovaTheme>();
        let editor_bg = hsla_from_rgba(theme.surfaces().editor);

        if self.db_studio_active_source.is_none() {
            return div()
                .id("database-studio-island")
                .flex_1()
                .size_full()
                .min_w(px(320.0))
                .min_h(px(0.0))
                .overflow_hidden()
                .rounded(px(ISLAND_RADIUS_PX))
                .bg(editor_bg)
                .border_1()
                .border_color(p.border_island)
                .flex()
                .flex_col()
                .child(self.render_database_launcher_top_bar(p, cx))
                .child(self.render_database_studio_home(p, cx));
        }

        let active_tab = self.resolved_db_studio_active_tab();
        let tab_bar = self.render_database_studio_tab_bar(active_tab.as_ref(), p, cx);
        let body: AnyElement = match active_tab {
            Some(DbStudioTab::TableResult(query_id)) => {
                self.render_db_result_editor_body(self.active_pane, query_id, cx)
            }
            Some(DbStudioTab::Console(console_path)) => {
                self.render_database_studio_console(&console_path, p, cx)
            }
            None => self
                .render_active_connection_quickstart(p, cx)
                .into_any_element(),
        };

        div()
            .id("database-studio-island")
            .flex_1()
            .size_full()
            .min_w(px(320.0))
            .min_h(px(0.0))
            .overflow_hidden()
            .rounded(px(ISLAND_RADIUS_PX))
            .bg(editor_bg)
            .border_1()
            .border_color(p.border_island)
            .flex()
            .flex_col()
            .child(tab_bar)
            .child(body)
    }

    fn render_database_launcher_top_bar(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let _ = self;
        div()
            .h(px(38.0))
            .w_full()
            .flex_none()
            .px(px(14.0))
            .bg(p.island)
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(render_header_database_icon(p.tab_indicator))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("Database Studio"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("db-launcher-add-source")
                            .h(px(24.0))
                            .px(px(10.0))
                            .rounded(px(5.0))
                            .bg(p.hover)
                            .flex()
                            .items_center()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_primary)
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.active))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open_add_data_source_modal(None, window, cx);
                            }))
                            .child("+ Add Connection"),
                    )
                    .child(
                        div()
                            .id("db-launcher-back-to-code")
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(p.border_subtle)
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(11.0))
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.return_to_code_workspace(window, cx);
                            }))
                            .child("← Code")
                            .child(
                                div()
                                    .font_family("JetBrains Mono")
                                    .text_size(px(10.0))
                                    .text_color(p.text_muted)
                                    .child("⌘1"),
                            ),
                    ),
            )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders the Database Studio tab bar with table tabs, SQL console tabs, New SQL, and Back to Code controls"
    )]
    fn render_database_studio_tab_bar(
        &self,
        active_tab: Option<&DbStudioTab>,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Div {
        let theme = cx.global::<KovaTheme>();
        let cp = ControlPalette::from_theme(theme);
        let editor_bg = hsla_from_rgba(theme.surfaces().editor);

        let mut tabs_strip = div()
            .id("db-studio-tab-strip")
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .overflow_x_scroll()
            .flex()
            .items_center();

        // 1. Standalone table / result tabs
        for (idx, res_tab) in self.db_results.tabs.iter().enumerate() {
            if !self.is_standalone_studio_result(res_tab.query_id) {
                continue;
            }
            let qid = res_tab.query_id;
            let is_active = active_tab == Some(&DbStudioTab::TableResult(qid));
            let env_badge = render_env_badge(res_tab.environment, &cp);
            let close_icon = render_small_close_icon(p.text_muted);
            let table_icon = render_studio_table_icon(if is_active {
                p.tab_indicator
            } else {
                p.text_muted
            });
            let mut close_btn = div()
                .id(("db-studio-close-res", idx))
                .w(px(16.0))
                .h(px(16.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .hover(move |s| s.bg(p.hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.close_db_studio_tab(DbStudioTab::TableResult(qid), window, cx);
                }))
                .child(close_icon);
            if !is_active {
                close_btn = close_btn
                    .opacity(0.0)
                    .group_hover("db-studio-tab", |s| s.opacity(1.0));
            }
            let mut item = div()
                .id(("db-studio-res-tab", idx))
                .group("db-studio-tab")
                .h_full()
                .flex_none()
                .px(px(12.0))
                .flex()
                .items_center()
                .gap(px(7.0))
                .text_size(px(12.0))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.select_db_studio_tab(DbStudioTab::TableResult(qid), window, cx);
                }))
                .child(table_icon)
                .child(res_tab.title.clone())
                .children(env_badge)
                .child(close_btn);
            item = if is_active {
                item.bg(editor_bg)
                    .text_color(p.text_primary)
                    .font_weight(FontWeight::MEDIUM)
                    .border_b_2()
                    .border_color(p.tab_indicator)
            } else {
                item.text_color(p.text_muted)
                    .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
            };
            tabs_strip = tabs_strip.child(item);
        }

        // 2. Open SQL Query Console tabs
        for (idx, path) in self.studio_console_paths().into_iter().enumerate() {
            let Some(console) = self.query_consoles.get(&path) else {
                continue;
            };
            let is_active = active_tab == Some(&DbStudioTab::Console(path.clone()));
            let title = format!(
                "{} #{}",
                console.source_name.as_deref().unwrap_or("SQL"),
                console.console_id.0
            );
            let env_badge = console
                .source_id
                .as_deref()
                .and_then(|id| self.db_explorer.source_entry(&DataSourceId(id.to_owned())))
                .and_then(|entry| render_env_badge(entry.summary.config.environment, &cp));
            let select_path = path.clone();
            let close_path = path;
            let close_icon = render_small_close_icon(p.text_muted);
            let sql_icon =
                render_studio_console_icon(if is_active { p.run_icon } else { p.text_muted });
            let mut close_btn = div()
                .id(("db-studio-close-sql", idx))
                .w(px(16.0))
                .h(px(16.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .hover(move |s| s.bg(p.hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.close_db_studio_tab(DbStudioTab::Console(close_path.clone()), window, cx);
                }))
                .child(close_icon);
            if !is_active {
                close_btn = close_btn
                    .opacity(0.0)
                    .group_hover("db-studio-tab", |s| s.opacity(1.0));
            }
            let mut item = div()
                .id(("db-studio-sql-tab", idx))
                .group("db-studio-tab")
                .h_full()
                .flex_none()
                .px(px(12.0))
                .flex()
                .items_center()
                .gap(px(7.0))
                .text_size(px(12.0))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.select_db_studio_tab(
                        DbStudioTab::Console(select_path.clone()),
                        window,
                        cx,
                    );
                }))
                .child(sql_icon)
                .child(title)
                .children(env_badge)
                .child(close_btn);
            item = if is_active {
                item.bg(editor_bg)
                    .text_color(p.text_primary)
                    .font_weight(FontWeight::MEDIUM)
                    .border_b_2()
                    .border_color(p.tab_indicator)
            } else {
                item.text_color(p.text_muted)
                    .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
            };
            tabs_strip = tabs_strip.child(item);
        }

        // Optional segmented SQL | Split | Grid switcher when viewing a SQL Console with results
        let layout_switcher = match active_tab {
            Some(DbStudioTab::Console(path)) if self.latest_result_for_console(path).is_some() => {
                let mut pill = div()
                    .h(px(24.0))
                    .p(px(2.0))
                    .rounded(px(6.0))
                    .bg(p.input)
                    .border_1()
                    .border_color(p.border_subtle)
                    .flex()
                    .items_center()
                    .gap(px(1.0));
                for mode in DbStudioConsoleLayout::ALL {
                    let selected = self.db_studio_console_layout == mode;
                    let mut btn = div()
                        .id(SharedString::from(format!(
                            "db-studio-layout-{}",
                            mode.label()
                        )))
                        .h_full()
                        .px(px(7.0))
                        .rounded(px(4.0))
                        .flex()
                        .items_center()
                        .text_size(px(10.5))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                            this.db_studio_console_layout = mode;
                            cx.notify();
                        }))
                        .child(mode.label());
                    btn = if selected {
                        btn.bg(p.tab_active)
                            .text_color(p.text_primary)
                            .font_weight(FontWeight::SEMIBOLD)
                    } else {
                        btn.text_color(p.text_muted)
                            .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                    };
                    pill = pill.child(btn);
                }
                Some(pill)
            }
            _ => None,
        };

        // Optional quick DDL action when viewing an open table Data Grid
        let ddl_btn = match active_tab {
            Some(DbStudioTab::TableResult(qid)) => self.db_results.tab(*qid).and_then(|tab| {
                let target = tab.editable_target.as_ref()?;
                let source_id = tab.source_id.clone();
                let schema = target.schema.clone();
                let table_name = target.table.clone();
                Some(
                    div()
                        .id("db-studio-quick-ddl")
                        .h(px(24.0))
                        .px(px(8.0))
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(p.border_subtle)
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_secondary)
                        .cursor_pointer()
                        .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.dispatch_database_command(
                                DatabaseCommand::GenerateDdl {
                                    source_id: source_id.clone(),
                                    object_kind: DbObjectKind::Table,
                                    schema: schema.clone(),
                                    name: table_name.clone(),
                                },
                                window,
                                cx,
                            );
                        }))
                        .child("DDL"),
                )
            }),
            _ => None,
        };

        // Right-hand Studio controls
        let controls = div()
            .flex_none()
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .children(layout_switcher)
            .children(ddl_btn)
            .child(
                div()
                    .id("db-studio-new-sql")
                    .h(px(24.0))
                    .px(px(8.0))
                    .rounded(px(5.0))
                    .bg(p.hover)
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_primary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(p.active))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.open_new_studio_console(window, cx);
                    }))
                    .child(render_studio_console_icon(p.run_icon))
                    .child("New SQL"),
            )
            .child(
                div()
                    .id("db-studio-back-to-code")
                    .h(px(24.0))
                    .px(px(8.0))
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(p.border_subtle)
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(11.0))
                    .text_color(p.text_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.return_to_code_workspace(window, cx);
                    }))
                    .child("← Code")
                    .child(
                        div()
                            .font_family("JetBrains Mono")
                            .text_size(px(10.0))
                            .text_color(p.text_muted)
                            .child("⌘1"),
                    ),
            );

        let back_to_connections = div()
            .flex_none()
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .border_r_1()
            .border_color(p.border_subtle)
            .child(
                div()
                    .id("db-studio-back-connections")
                    .h(px(24.0))
                    .px(px(7.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(px(11.0))
                    .text_color(p.text_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.leave_db_studio_source(cx);
                    }))
                    .child("← Connections"),
            );

        div()
            .h(px(36.0))
            .w_full()
            .flex_none()
            .bg(p.island)
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .child(back_to_connections)
            .child(tabs_strip)
            .child(controls)
    }

    fn render_database_studio_console(
        &self,
        console_path: &Path,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let Some(console) = self.query_consoles.get(console_path) else {
            return self.render_database_studio_home(p, cx).into_any_element();
        };
        let pane_and_tab = self.panes.iter().find_map(|(&pane_id, pane)| {
            let tab = pane.tabs.find_by_path(console_path)?;
            let editor = pane.editors.get(&tab.id)?.clone();
            Some((pane_id, tab.id, editor))
        });
        let Some((pane_id, tab_id, editor)) = pane_and_tab else {
            return self.render_database_studio_home(p, cx).into_any_element();
        };

        let path_owned = console_path.to_path_buf();
        let read_only_override = self.console_read_only.contains(&path_owned);
        let header = render_console_header(
            pane_id,
            tab_id,
            console,
            &self.db_explorer,
            read_only_override,
            cx.global::<KovaTheme>(),
            move |action, shell, _window, cx| {
                shell.handle_console_header_action(&path_owned, action, cx);
            },
            cx,
        );

        let result_qid = self.latest_result_for_console(console_path);
        let mut container = div()
            .flex_1()
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .child(header);

        if let Some(qid) = result_qid {
            match self.db_studio_console_layout {
                DbStudioConsoleLayout::SqlOnly => {
                    container = container.child(
                        div()
                            .flex_1()
                            .w_full()
                            .min_h(px(0.0))
                            .overflow_hidden()
                            .child(editor),
                    );
                }
                DbStudioConsoleLayout::ResultsOnly => {
                    container = container.child(
                        div()
                            .flex_1()
                            .w_full()
                            .min_h(px(0.0))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(self.render_db_result_editor_body(pane_id, qid, cx)),
                    );
                }
                DbStudioConsoleLayout::Split => {
                    container = container
                        .child(
                            div()
                                .h(px(260.0))
                                .min_h(px(140.0))
                                .w_full()
                                .flex_none()
                                .overflow_hidden()
                                .child(editor),
                        )
                        .child(div().h(px(1.0)).w_full().flex_none().bg(p.border_strong()))
                        .child(
                            div()
                                .flex_1()
                                .w_full()
                                .min_h(px(160.0))
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .child(self.render_db_result_editor_body(pane_id, qid, cx)),
                        );
                }
            }
        } else {
            container = container.child(
                div()
                    .flex_1()
                    .w_full()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .child(editor),
            );
        }

        container.into_any_element()
    }

    #[allow(
        clippy::too_many_lines,
        reason = "renders the Database Studio Connections Hub welcome screen with saved connections and quick actions"
    )]
    fn render_database_studio_home(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let theme = cx.global::<KovaTheme>();
        let cp = ControlPalette::from_theme(theme);
        let sources = self.db_explorer.visible_sources();

        let mut source_cards = div().w(px(640.0)).flex().flex_col().gap(px(10.0));
        for (idx, entry) in sources.iter().enumerate() {
            let cfg = &entry.summary.config;
            let status = &entry.summary.status;
            let is_connecting = matches!(status, ConnectionStatus::Connecting);
            let dot_color = match status {
                ConnectionStatus::Connected { .. } => p.run_icon,
                ConnectionStatus::Connecting => p.warning,
                ConnectionStatus::Error(_) => p.error,
                ConnectionStatus::Disconnected => p.text_muted,
            };
            let status_text = match status {
                ConnectionStatus::Connected { .. } => "Connected",
                ConnectionStatus::Connecting => "Connecting…",
                ConnectionStatus::Error(_) => "Error",
                ConnectionStatus::Disconnected => "Saved",
            };
            let subtitle = cfg.file_path.as_ref().map_or_else(
                || {
                    let host = cfg.host.as_deref().unwrap_or("localhost");
                    let port = cfg.port.or_else(|| cfg.engine.default_port());
                    let db = cfg.database.as_deref().unwrap_or("");
                    match (port, db.is_empty()) {
                        (Some(port), true) => format!("{host}:{port}"),
                        (Some(port), false) => format!("{host}:{port}/{db}"),
                        (None, true) => host.to_owned(),
                        (None, false) => format!("{host}/{db}"),
                    }
                },
                |fp| fp.display().to_string(),
            );
            let source_id_open = cfg.id.clone();
            let source_id_edit = cfg.id.clone();
            let env_badge = render_env_badge(cfg.environment, &cp);

            let edit_btn = div()
                .id(("db-home-edit", idx))
                .h(px(28.0))
                .px(px(9.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .text_size(px(11.5))
                .text_color(p.text_muted)
                .cursor_pointer()
                .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.open_add_data_source_modal(Some(&source_id_edit), window, cx);
                }))
                .child("Edit");

            let open_btn = div()
                .id(("db-home-open", idx))
                .h(px(28.0))
                .px(px(12.0))
                .rounded(px(6.0))
                .bg(cp.primary.subtle_bg)
                .border_1()
                .border_color(cp.primary.border.opacity(0.45))
                .flex()
                .items_center()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cp.primary.subtle_fg)
                .cursor_pointer()
                .hover(move |s| s.bg(p.active).text_color(p.text_primary))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.enter_db_studio_source(source_id_open.clone(), window, cx);
                }))
                .child(if is_connecting {
                    "Opening…"
                } else {
                    "Open →"
                });

            let env_strip_color = match cfg.environment {
                EnvironmentTag::Prod => p.error,
                EnvironmentTag::Staging => p.warning,
                EnvironmentTag::Dev => p.tab_indicator,
                EnvironmentTag::None => p.border_strong(),
            };
            let card_enter_id = cfg.id.clone();
            let card = div()
                .id(("db-studio-source-card", idx))
                .w_full()
                .overflow_hidden()
                .rounded(px(10.0))
                .bg(p.island)
                .border_1()
                .border_color(p.border_island)
                .hover(move |s| s.bg(p.hover).border_color(p.border_strong()))
                .flex()
                .flex_row()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        if event.click_count >= 2 {
                            this.enter_db_studio_source(card_enter_id.clone(), window, cx);
                        }
                    }),
                )
                .child(div().w(px(3.5)).flex_none().bg(env_strip_color))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .px(px(15.0))
                        .py(px(13.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex()
                                .items_center()
                                .gap(px(12.0))
                                .child(render_engine_icon(cfg.engine, theme))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    div()
                                                        .text_size(px(13.5))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(p.text_primary)
                                                        .child(cfg.effective_name()),
                                                )
                                                .children(env_badge),
                                        )
                                        .child(
                                            div()
                                                .font_family("JetBrains Mono")
                                                .text_size(px(11.0))
                                                .text_color(p.text_muted)
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .child(subtitle),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .pr(px(4.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(div().size(px(6.0)).rounded_full().bg(dot_color))
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(p.text_muted)
                                                .child(status_text),
                                        ),
                                )
                                .child(edit_btn)
                                .child(open_btn),
                        ),
                );
            source_cards = source_cards.child(card);
        }

        let add_btn = div()
            .id("db-studio-home-add-source")
            .h(px(34.0))
            .px(px(16.0))
            .rounded(px(8.0))
            .bg(p.island)
            .border_1()
            .border_color(p.border_strong())
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.text_primary)
            .cursor_pointer()
            .hover(move |s| s.bg(p.hover))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.open_add_data_source_modal(None, window, cx);
            }))
            .child("+ Add Data Source");

        let shortcut_hint = |label: &'static str, key: &'static str| {
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(p.island)
                        .border_1()
                        .border_color(p.border_subtle)
                        .font_family("JetBrains Mono")
                        .text_size(px(10.0))
                        .text_color(p.text_secondary)
                        .child(key),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(p.text_muted)
                        .child(label),
                )
        };

        let mut hub = div()
            .flex_1()
            .size_full()
            .px(px(32.0))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(20.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .size(px(44.0))
                            .rounded(px(12.0))
                            .bg(p.island)
                            .border_1()
                            .border_color(p.border_island)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(render_header_database_icon(p.tab_indicator)),
                    )
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child("Database Studio"),
                    )
                    .child(div().text_size(px(12.5)).text_color(p.text_muted).child(
                        "Double-click a saved connection to enter it, or add a new data source.",
                    )),
            );

        if !sources.is_empty() {
            hub = hub.child(source_cards);
        }

        hub.child(add_btn).child(
            div()
                .pt(px(4.0))
                .flex()
                .items_center()
                .gap(px(16.0))
                .child(shortcut_hint("Back to Code", "⌘1"))
                .child(shortcut_hint("Run SQL", "⌘↵"))
                .child(shortcut_hint("Toggle Studio", "⌘6")),
        )
    }

    /// Empty-tab quick-start view shown after entering a connection before opening a table/SQL tab.
    #[allow(
        clippy::too_many_lines,
        reason = "renders the entered connection title, discovered table quick-open chips, and New SQL Console button"
    )]
    fn render_active_connection_quickstart(&self, p: Palette, cx: &Context<'_, Self>) -> Div {
        let Some(source_id) = self.db_studio_active_source.clone() else {
            return self.render_database_studio_home(p, cx);
        };
        let source_name = self.db_explorer.source_entry(&source_id).map_or_else(
            || source_id.0.clone(),
            |e| e.summary.config.effective_name(),
        );

        let mut tables_row = div()
            .max_w(px(620.0))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(px(8.0));
        let mut table_count = 0usize;
        for schema in self.db_explorer.schemas_for(&source_id) {
            if let LoadState::Loaded(objects) = &schema.objects_state {
                for tbl in objects.tables.iter().take(12) {
                    let sid = source_id.clone();
                    let schema_name = schema.name.clone();
                    let tbl_name = tbl.name.clone();
                    let label = format!("{schema_name}.{tbl_name}");
                    let idx = table_count;
                    table_count += 1;
                    tables_row = tables_row.child(
                        div()
                            .id(("db-studio-quick-table", idx))
                            .h(px(30.0))
                            .px(px(11.0))
                            .rounded(px(7.0))
                            .bg(p.island)
                            .border_1()
                            .border_color(p.border_island)
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .text_size(px(12.0))
                            .text_color(p.text_primary)
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.hover).border_color(p.border_strong()))
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.dispatch_database_command(
                                    DatabaseCommand::JumpToData {
                                        source_id: sid.clone(),
                                        schema: Some(schema_name.clone()),
                                        table: tbl_name.clone(),
                                        limit: 100,
                                    },
                                    window,
                                    cx,
                                );
                            }))
                            .child(render_studio_table_icon(p.tab_indicator))
                            .child(label),
                    );
                }
            }
        }

        let sql_source = source_id;
        let mut quick = div()
            .flex_1()
            .size_full()
            .px(px(32.0))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(16.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(15.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_primary)
                            .child(source_name),
                    )
                    .child(div().text_size(px(12.0)).text_color(p.text_muted).child(
                        "Pick a table below or from the left explorer, or open a SQL Console.",
                    )),
            );
        if table_count > 0 {
            quick = quick.child(tables_row);
        }
        quick.child(
            div()
                .id("db-studio-quick-new-sql")
                .h(px(32.0))
                .px(px(14.0))
                .rounded(px(7.0))
                .bg(p.active)
                .border_1()
                .border_color(p.border_strong())
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_primary)
                .cursor_pointer()
                .hover(move |s| s.bg(p.hover))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    let _ = this.open_query_console(sql_source.clone(), None, window, cx);
                }))
                .child(render_studio_console_icon(p.run_icon))
                .child("New SQL Console"),
        )
    }
}

fn render_studio_table_icon(color: gpui::Hsla) -> AnyElement {
    crate::dock::project_icons::vector_icon(12.0, 12.0, move |ox, oy, window| {
        crate::dock::project_icons::paint_outlined_rounded_rect(
            window,
            (ox, oy),
            (1.5, 2.0, 9.0, 8.0),
            1.5,
            1.15,
            color,
        );
        crate::dock::project_icons::stroke_segments(
            window,
            1.0,
            color,
            &[&[(1.8, 4.8), (10.2, 4.8)], &[(4.8, 4.8), (4.8, 9.8)]],
            ox,
            oy,
        );
    })
}

fn render_studio_console_icon(color: gpui::Hsla) -> AnyElement {
    crate::dock::project_icons::vector_icon(12.0, 12.0, move |ox, oy, window| {
        crate::dock::project_icons::stroke_segments(
            window,
            1.3,
            color,
            &[
                &[(2.2, 3.2), (5.4, 6.0), (2.2, 8.8)],
                &[(6.2, 8.8), (10.0, 8.8)],
            ],
            ox,
            oy,
        );
    })
}
