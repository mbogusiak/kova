//! GPUI Query Console controller, header bar, dropdown popovers, history modal,
//! and `DatabaseExplorerModel` → `SqlSchemaCatalog` / `EntryPoint` adapters (`KOVA-068`).

use std::path::PathBuf;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, ElementId, FontWeight, Hsla, InteractiveElement as _,
    IntoElement as _, Keystroke, MouseButton, MouseDownEvent, ParentElement as _, PathBuilder,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, UniformListScrollHandle,
    Window, canvas, div, point, px, rgb, uniform_list,
};
use kova_core::sql_console::{
    ConsoleDropdownKind, ExecutionState, QueryConsoleState, QueryHistoryEntry, QueryHistoryFilter,
    QueryHistoryScope, QueryHistoryStore, QueryOutcome, SqlColumnMeta, SqlDialect, SqlFunctionMeta,
    SqlSchemaCatalog, SqlTableKind, SqlTableMeta, TransactionMode, parse_sql_statements,
};
use kova_syntax::{EntryPoint, EntryPointKind, GutterIconRole};
use kova_theme::{PluginVariant, ThemePolarity};

use crate::controls::{Button, ControlPalette, SelectInput, TextInput};
use crate::database::{
    ConnectionStatus, DataSourceId, DataSourceSummary, DatabaseExplorerModel, DbEngine,
    EnvironmentTag, LoadState,
};
use crate::dock::{PaneId, TabId};
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Fixed height of the Query Console Row-2 header bar above `EditorView` (`28.0 px`, `UI Spec §4.4`).
pub const CONSOLE_HEADER_HEIGHT_PX: f32 = 28.0;
/// Width of the floating SQL Query History overlay (`620.0 px`).
pub const HISTORY_MODAL_WIDTH_PX: f32 = 620.0;
/// Height of the floating SQL Query History overlay (`440.0 px`).
pub const HISTORY_MODAL_HEIGHT_PX: f32 = 440.0;
/// Row height in the virtualized Query History `uniform_list`.
const HISTORY_ROW_HEIGHT_PX: f32 = 36.0;
/// Maximum preview characters in a gutter entry-point label.
const GUTTER_LABEL_MAX_CHARS: usize = 48;

/// Builds the virtual document URI for a Query Console tab (`kova-console://<source_id>/<seq>.sql`).
#[must_use]
pub fn console_virtual_path(source_id: &DataSourceId, console_seq: u64) -> PathBuf {
    PathBuf::from(format!("kova-console://{}/{console_seq}.sql", source_id.0))
}

/// Formats the tab title for a Query Console (`console [name]` or `console_2 [name]`).
#[must_use]
pub fn console_tab_title(source_name: &str, console_seq: u64) -> String {
    if console_seq <= 1 {
        format!("console [{source_name}]")
    } else {
        format!("console_{console_seq} [{source_name}]")
    }
}

/// Converts introspected metadata in [`DatabaseExplorerModel`] for `source_id` into a
/// [`SqlSchemaCatalog`] for headless SQL code completion.
#[must_use]
pub fn build_sql_catalog(
    explorer: &DatabaseExplorerModel,
    source_id: &DataSourceId,
    active_schema: Option<&str>,
) -> SqlSchemaCatalog {
    let source = explorer.source_entry(source_id).map(|e| &e.summary);
    let dialect = source.map_or(SqlDialect::PostgreSql, |s| s.config.engine.to_sql_dialect());
    let default_schema = active_schema
        .map(str::to_owned)
        .or_else(|| source.and_then(|s| s.config.engine.default_schema().map(str::to_owned)))
        .or_else(|| explorer.schema_names(source_id).into_iter().next());

    let mut schemas = Vec::new();
    let mut tables = Vec::new();
    let mut functions = Vec::new();

    for schema_meta in explorer.schemas_for(source_id) {
        schemas.push(schema_meta.name.clone());
        let LoadState::Loaded(objects) = &schema_meta.objects_state else {
            continue;
        };
        for tbl in &objects.tables {
            let columns = match &tbl.columns_state {
                LoadState::Loaded(cols) => cols
                    .iter()
                    .map(|c| SqlColumnMeta {
                        name: c.name.clone(),
                        data_type: c.data_type.clone(),
                        nullable: c.nullable,
                        is_primary_key: c.is_primary_key,
                        is_foreign_key: c.foreign_key.is_some(),
                    })
                    .collect(),
                _ => Vec::new(),
            };
            tables.push(SqlTableMeta {
                schema: tbl.schema.clone(),
                name: tbl.name.clone(),
                kind: SqlTableKind::Table,
                columns,
            });
        }
        for view in &objects.views {
            let columns = match &view.columns_state {
                LoadState::Loaded(cols) => cols
                    .iter()
                    .map(|c| SqlColumnMeta {
                        name: c.name.clone(),
                        data_type: c.data_type.clone(),
                        nullable: c.nullable,
                        is_primary_key: c.is_primary_key,
                        is_foreign_key: c.foreign_key.is_some(),
                    })
                    .collect(),
                _ => Vec::new(),
            };
            tables.push(SqlTableMeta {
                schema: view.schema.clone(),
                name: view.name.clone(),
                kind: SqlTableKind::View,
                columns,
            });
        }
        for func in &objects.functions {
            functions.push(SqlFunctionMeta {
                schema: func.schema.clone(),
                name: func.name.clone(),
                signature: func.args_signature.clone(),
                return_type: func.return_type.clone(),
            });
        }
    }

    if schemas.is_empty()
        && let Some(default) = default_schema.as_ref()
    {
        schemas.push(default.clone());
    }

    SqlSchemaCatalog {
        dialect,
        default_schema,
        schemas,
        tables,
        functions,
    }
}

/// Converts [`parse_sql_statements`] spans into gutter [`EntryPoint`]s (`EntryPointKind::SqlStatement`).
#[must_use]
pub fn sql_entry_points(source: &str) -> Vec<EntryPoint> {
    let spans = parse_sql_statements(source);
    let mut line_starts = Vec::with_capacity(64);
    line_starts.push(0usize);
    for (idx, b) in source.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(idx + 1);
        }
    }

    let line_at = |byte: usize| -> usize {
        line_starts
            .partition_point(|&start| start <= byte)
            .saturating_sub(1)
    };

    spans
        .into_iter()
        .enumerate()
        .map(|(idx, span)| {
            let preview = source
                .get(span.exec_range.clone())
                .map_or_else(String::new, collapse_sql_preview);
            let start_line = line_at(span.exec_range.start);
            let end_line = line_at(span.exec_range.end.saturating_sub(1));
            EntryPoint {
                id: format!("sql#{idx}"),
                kind: EntryPointKind::SqlStatement,
                icon_role: GutterIconRole::Run,
                label: if preview.is_empty() {
                    format!("SQL statement #{}", idx + 1)
                } else {
                    preview
                },
                line: span.gutter_line,
                start_line,
                end_line,
                byte_range: span.exec_range,
                package_name: None,
                class_name: None,
                method_name: None,
                request_index: None,
                http_method: None,
                http_url: None,
            }
        })
        .collect()
}

fn collapse_sql_preview(sql: &str) -> String {
    let mut out = String::new();
    for part in sql.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
        if out.chars().count() >= GUTTER_LABEL_MAX_CHARS {
            break;
        }
    }
    if out.chars().count() > GUTTER_LABEL_MAX_CHARS {
        let mut truncated: String = out
            .chars()
            .take(GUTTER_LABEL_MAX_CHARS.saturating_sub(1))
            .collect();
        truncated.push('…');
        truncated
    } else {
        out
    }
}

/// Actions dispatched by the Query Console header bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleHeaderAction {
    /// Toggle the Data Source selector dropdown.
    ToggleSourceDropdown,
    /// Toggle the Schema selector dropdown.
    ToggleSchemaDropdown,
    /// Select a Data Source from the open dropdown.
    SelectSource(DataSourceId),
    /// Select a Schema from the open dropdown.
    SelectSchema(String),
    /// Execute selection or statement at caret (`▶ Run`).
    Run,
    /// Run dialect-appropriate `EXPLAIN` on selection or statement at caret (`KOVA-109`).
    Explain,
    /// Cancel running query (`■ Stop`).
    Stop,
    /// Toggle `Tx: Auto` ↔ `Tx: Manual`.
    ToggleTxMode,
    /// Commit open manual transaction.
    Commit,
    /// Roll back open manual transaction.
    Rollback,
    /// Open or close the SQL Query History overlay.
    ToggleHistory,
    /// Toggle read-only query execution guard for this console (`UI Spec §4.4`).
    ToggleReadOnly,
}

/// Outcome of handling one keystroke inside [`QueryHistoryOverlay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryKeyOutcome {
    /// Close the overlay (`Escape`).
    Close,
    /// Paste entry `id` into the active console (`Enter`).
    PasteSelected(u64),
    /// Consumed for list navigation or search input editing.
    Consumed,
    /// Key was not handled by the overlay.
    Ignored,
}

/// Headless state for the SQL Query History modal (`620 × 440 px`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueryHistoryOverlay {
    open: bool,
    target_console: Option<(PaneId, TabId)>,
    source_filter_id: Option<String>,
    filter_text: String,
    current_source_only: bool,
    selected_index: usize,
}

impl QueryHistoryOverlay {
    /// Creates a closed [`QueryHistoryOverlay`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when the modal is visible.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Opens the history modal for `(pane_id, tab_id)` and optional `source_id`.
    pub fn open_for(
        &mut self,
        pane_id: PaneId,
        tab_id: TabId,
        source_id: Option<String>,
        store: &QueryHistoryStore,
    ) {
        self.open = true;
        self.target_console = Some((pane_id, tab_id));
        self.source_filter_id = source_id;
        self.selected_index = 0;
        self.clamp_selection(store);
    }

    /// Closes the history modal.
    pub fn close(&mut self) {
        self.open = false;
        self.target_console = None;
    }

    /// Returns the target `(PaneId, TabId)` for `Paste` / `Replace & Run`.
    #[must_use]
    pub const fn target_console(&self) -> Option<(PaneId, TabId)> {
        self.target_console
    }

    /// Returns the current search query text.
    #[must_use]
    pub fn filter_text(&self) -> &str {
        &self.filter_text
    }

    /// Returns `true` when filtered to the active source only.
    #[must_use]
    pub const fn current_source_only(&self) -> bool {
        self.current_source_only
    }

    /// Returns the 0-based selected row index in the filtered list.
    #[must_use]
    pub const fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// Sets the search text and clamps selection to the filtered count.
    pub fn set_filter_text(&mut self, text: String, store: &QueryHistoryStore) {
        self.filter_text = text;
        self.selected_index = 0;
        self.clamp_selection(store);
    }

    /// Toggles between `This Source` and `All Sources` filtering.
    pub fn toggle_scope(&mut self, store: &QueryHistoryStore) {
        self.current_source_only = !self.current_source_only;
        self.selected_index = 0;
        self.clamp_selection(store);
    }

    /// Moves selection to `idx` (clamped).
    pub fn select_index(&mut self, idx: usize, store: &QueryHistoryStore) {
        self.selected_index = idx;
        self.clamp_selection(store);
    }

    /// Builds the active [`QueryHistoryFilter`].
    #[must_use]
    pub fn filter(&self) -> QueryHistoryFilter {
        let scope = if self.current_source_only
            && let Some(id) = self.source_filter_id.as_ref()
        {
            QueryHistoryScope::CurrentSource(id.clone())
        } else {
            QueryHistoryScope::AllSources
        };
        QueryHistoryFilter {
            text: self.filter_text.clone(),
            scope,
        }
    }

    /// Returns filtered entries matching the current search text and scope.
    #[must_use]
    pub fn filtered_entries<'a>(&self, store: &'a QueryHistoryStore) -> Vec<&'a QueryHistoryEntry> {
        store.filtered(&self.filter())
    }

    /// Returns the currently highlighted entry, if any.
    #[must_use]
    pub fn selected_entry<'a>(
        &self,
        store: &'a QueryHistoryStore,
    ) -> Option<&'a QueryHistoryEntry> {
        let entries = self.filtered_entries(store);
        entries.get(self.selected_index).copied()
    }

    /// Clamps `selected_index` after deletions or filter changes.
    pub fn clamp_selection(&mut self, store: &QueryHistoryStore) {
        let count = self.filtered_entries(store).len();
        if count == 0 {
            self.selected_index = 0;
        } else if self.selected_index >= count {
            self.selected_index = count - 1;
        }
    }

    /// Processes a GPUI keystroke while the overlay is open.
    pub fn handle_key(
        &mut self,
        keystroke: &Keystroke,
        store: &QueryHistoryStore,
    ) -> HistoryKeyOutcome {
        if !self.open {
            return HistoryKeyOutcome::Ignored;
        }
        let m = &keystroke.modifiers;
        match keystroke.key.as_str() {
            "escape" if !m.platform && !m.control && !m.alt => {
                self.close();
                HistoryKeyOutcome::Close
            }
            "enter" if !m.platform && !m.control && !m.alt => {
                if let Some(entry) = self.selected_entry(store) {
                    HistoryKeyOutcome::PasteSelected(entry.id)
                } else {
                    HistoryKeyOutcome::Consumed
                }
            }
            "down" => {
                let len = self.filtered_entries(store).len();
                if len > 0 {
                    self.selected_index = (self.selected_index + 1).min(len - 1);
                }
                HistoryKeyOutcome::Consumed
            }
            "up" => {
                self.selected_index = self.selected_index.saturating_sub(1);
                HistoryKeyOutcome::Consumed
            }
            "backspace" => {
                self.filter_text.pop();
                self.selected_index = 0;
                self.clamp_selection(store);
                HistoryKeyOutcome::Consumed
            }
            _ => {
                if !m.platform
                    && !m.control
                    && !m.alt
                    && let Some(text) = keystroke.key_char.as_deref()
                    && !text.is_empty()
                    && text.chars().all(|c| !c.is_control())
                {
                    self.filter_text.push_str(text);
                    self.selected_index = 0;
                    self.clamp_selection(store);
                    return HistoryKeyOutcome::Consumed;
                }
                HistoryKeyOutcome::Consumed
            }
        }
    }
}

/// Callback invoked when the user clicks a header action.
pub type HeaderActionHandler = Box<dyn Fn(ConsoleHeaderAction, &mut Window, &mut AppCtx<'_>)>;

type AppCtx<'a> = Context<'a, crate::WorkspaceShell>;

/// Renders the `34 px` Query Console header bar above an `EditorView`.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "renders the complete console header from current state, explorer, and click handlers"
)]
pub fn render_console_header(
    pane_id: PaneId,
    tab_id: TabId,
    console: &QueryConsoleState,
    explorer: &DatabaseExplorerModel,
    read_only_override: bool,
    theme: &KovaTheme,
    on_action: impl Fn(ConsoleHeaderAction, &mut crate::WorkspaceShell, &mut Window, &mut AppCtx<'_>)
    + Clone
    + 'static,
    cx: &AppCtx<'_>,
) -> Div {
    let p = ControlPalette::from_theme(theme);
    let surfaces = theme.surfaces();
    let borders = theme.borders();
    let text = theme.text();
    let gutter = theme.gutter();
    let editor_tok = theme.editor();

    let source_summary = console
        .source_id
        .as_deref()
        .map(|id| DataSourceId(id.to_owned()))
        .and_then(|id| explorer.source_entry(&id))
        .map(|entry| &entry.summary);

    let source_label = source_summary.map_or_else(
        || {
            console
                .source_name
                .clone()
                .unwrap_or_else(|| "Select Data Source…".to_owned())
        },
        |src| src.config.effective_name(),
    );

    let status_dot_color = match source_summary.map(|s| &s.status) {
        Some(ConnectionStatus::Connected { .. }) => hsla_from_rgba(gutter.run_icon),
        Some(ConnectionStatus::Connecting) => p.warning.border,
        Some(ConnectionStatus::Error(_)) => hsla_from_rgba(editor_tok.diagnostic_error),
        Some(ConnectionStatus::Disconnected) | None => p.text_muted,
    };

    let engine_tag = source_summary.map(|src| src.config.engine);
    let env_badge = source_summary.and_then(|src| render_env_badge(src.config.environment, &p));

    let source_open = console.active_dropdown == Some(ConsoleDropdownKind::DataSource);
    let schema_open = console.active_dropdown == Some(ConsoleDropdownKind::Schema);

    let on_toggle_src = on_action.clone();
    let source_selector = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(div().size(px(7.0)).rounded(px(999.0)).bg(status_dot_color))
        .children(engine_tag.map(|eng| render_engine_chip(eng, theme)))
        .child(
            SelectInput {
                label: source_label,
                focused: false,
                open: source_open,
            }
            .render_with_width(
                SharedString::from(format!("console-src-{}-{}", pane_id.0, tab_id.0)),
                172.0,
                &p,
            )
            .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                on_toggle_src(ConsoleHeaderAction::ToggleSourceDropdown, shell, window, cx);
            })),
        )
        .children(env_badge);

    let schema_label = console
        .schema
        .clone()
        .unwrap_or_else(|| "Schema…".to_owned());
    let on_toggle_schema = on_action.clone();
    let schema_selector = SelectInput {
        label: schema_label,
        focused: false,
        open: schema_open,
    }
    .render_with_width(
        SharedString::from(format!("console-schema-{}-{}", pane_id.0, tab_id.0)),
        120.0,
        &p,
    )
    .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
        on_toggle_schema(ConsoleHeaderAction::ToggleSchemaDropdown, shell, window, cx);
    }));

    let can_run = console.can_run();
    let is_running = console.is_running();

    let run_label = if cfg!(target_os = "macos") {
        "Run (⌘↵)"
    } else {
        "Run (Ctrl+↵)"
    };
    let on_run = on_action.clone();
    let run_btn = render_icon_action_button(
        SharedString::from(format!("console-run-{}-{}", pane_id.0, tab_id.0)),
        run_label,
        can_run,
        hsla_from_rgba(gutter.run_icon),
        &p,
        true,
    )
    .h(px(21.0))
    .when(can_run, |el| {
        el.on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
            on_run(ConsoleHeaderAction::Run, shell, window, cx);
        }))
    });

    let on_explain = on_action.clone();
    let explain_btn = Button::new("EXPLAIN", PluginVariant::Muted)
        .render(
            SharedString::from(format!("console-explain-{}-{}", pane_id.0, tab_id.0)),
            &p,
        )
        .h(px(21.0))
        .px(px(7.0))
        .text_size(px(10.5))
        .when(can_run, |el| {
            el.on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                on_explain(ConsoleHeaderAction::Explain, shell, window, cx);
            }))
        });

    let is_read_only =
        read_only_override || source_summary.is_some_and(|src| src.config.effective_read_only());
    let on_toggle_ro = on_action.clone();
    let read_only_btn = div()
        .id(SharedString::from(format!(
            "console-readonly-{}-{}",
            pane_id.0, tab_id.0
        )))
        .h(px(21.0))
        .px(px(7.0))
        .rounded(px(4.0))
        .flex()
        .flex_none()
        .items_center()
        .gap(px(4.0))
        .border_1()
        .border_color(if is_read_only {
            p.warning.border
        } else {
            hsla_from_rgba(borders.subtle)
        })
        .bg(if is_read_only {
            p.warning.subtle_bg
        } else {
            hsla_from_rgba(surfaces.input)
        })
        .text_size(px(10.5))
        .font_weight(if is_read_only {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if is_read_only {
            p.warning.subtle_fg
        } else {
            p.text_muted
        })
        .cursor_pointer()
        .hover(move |s| s.bg(p.hover).text_color(p.text))
        .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
            on_toggle_ro(ConsoleHeaderAction::ToggleReadOnly, shell, window, cx);
        }))
        .child(div().size(px(5.5)).rounded(px(3.0)).bg(if is_read_only {
            p.warning.border
        } else {
            p.text_muted
        }))
        .child("Read-Only");

    let on_stop = on_action.clone();
    let stop_btn = is_running.then(|| {
        render_icon_action_button(
            SharedString::from(format!("console-stop-{}-{}", pane_id.0, tab_id.0)),
            "Stop",
            true,
            hsla_from_rgba(editor_tok.diagnostic_error),
            &p,
            false,
        )
        .h(px(21.0))
        .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
            on_stop(ConsoleHeaderAction::Stop, shell, window, cx);
        }))
    });

    let on_tx_toggle = on_action.clone();
    let tx_variant = if console.tx_mode == TransactionMode::Manual {
        PluginVariant::Accent
    } else {
        PluginVariant::Muted
    };
    let tx_btn = Button::new(console.tx_mode.label(), tx_variant)
        .render(
            SharedString::from(format!("console-tx-{}-{}", pane_id.0, tab_id.0)),
            &p,
        )
        .h(px(24.0))
        .px(px(8.0))
        .text_size(px(11.0))
        .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
            on_tx_toggle(ConsoleHeaderAction::ToggleTxMode, shell, window, cx);
        }));

    let tx_controls = (console.tx_mode == TransactionMode::Manual).then(|| {
        let has_tx = console.in_transaction;
        let commit_label = if has_tx && console.pending_tx_statements > 0 {
            format!("✓ Commit ({})", console.pending_tx_statements)
        } else {
            "✓ Commit".to_owned()
        };
        let on_commit = on_action.clone();
        let on_rollback = on_action.clone();
        div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(
                Button::new(
                    commit_label,
                    if has_tx {
                        PluginVariant::Accent
                    } else {
                        PluginVariant::Muted
                    },
                )
                .render(
                    SharedString::from(format!("console-commit-{}-{}", pane_id.0, tab_id.0)),
                    &p,
                )
                .h(px(24.0))
                .px(px(8.0))
                .text_size(px(11.0))
                .when(has_tx, |el| {
                    el.on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                        on_commit(ConsoleHeaderAction::Commit, shell, window, cx);
                    }))
                }),
            )
            .child(
                Button::new(
                    "↩ Rollback",
                    if has_tx {
                        PluginVariant::Warning
                    } else {
                        PluginVariant::Muted
                    },
                )
                .render(
                    SharedString::from(format!("console-rollback-{}-{}", pane_id.0, tab_id.0)),
                    &p,
                )
                .h(px(24.0))
                .px(px(8.0))
                .text_size(px(11.0))
                .when(has_tx, |el| {
                    el.on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                        on_rollback(ConsoleHeaderAction::Rollback, shell, window, cx);
                    }))
                }),
            )
    });

    let status_text = console.status_label(None);
    let status_color = match &console.execution_state {
        ExecutionState::LastSucceeded { .. } => hsla_from_rgba(gutter.run_icon),
        ExecutionState::LastFailed { .. } => hsla_from_rgba(editor_tok.diagnostic_error),
        ExecutionState::LastCancelled => p.warning.subtle_fg,
        ExecutionState::Running { .. } => p.primary.subtle_fg,
        ExecutionState::Idle => hsla_from_rgba(text.muted),
    };

    let on_history = on_action;
    let history_btn = Button::ghost("History", PluginVariant::Muted)
        .render(
            SharedString::from(format!("console-history-{}-{}", pane_id.0, tab_id.0)),
            &p,
        )
        .h(px(24.0))
        .px(px(8.0))
        .text_size(px(11.0))
        .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
            on_history(ConsoleHeaderAction::ToggleHistory, shell, window, cx);
        }));

    div()
        .w_full()
        .h(px(CONSOLE_HEADER_HEIGHT_PX))
        .flex_none()
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(10.0))
        .bg(hsla_from_rgba(surfaces.editor))
        .border_b_1()
        .border_color(hsla_from_rgba(borders.island))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w(px(0.0))
                .overflow_hidden()
                .child(source_selector)
                .child(schema_selector)
                .when(!status_text.is_empty(), |el| {
                    el.child(
                        div()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(10.5))
                            .text_color(status_color)
                            .child(status_text),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(5.0))
                .child(run_btn)
                .children(stop_btn)
                .child(explain_btn)
                .child(read_only_btn)
                .child(tx_btn)
                .children(tx_controls)
                .child(history_btn),
        )
}

fn render_icon_action_button(
    id: SharedString,
    label: &'static str,
    enabled: bool,
    active_color: Hsla,
    p: &ControlPalette,
    is_play: bool,
) -> Stateful<Div> {
    let fg = if enabled { active_color } else { p.text_muted };
    let glyph: AnyElement = if is_play {
        paint_play_triangle(fg)
    } else {
        paint_stop_square(fg)
    };
    div()
        .id(id)
        .h(px(24.0))
        .flex_none()
        .flex()
        .items_center()
        .gap(px(5.0))
        .px(px(8.0))
        .rounded(px(4.0))
        .bg(p.input)
        .border_1()
        .border_color(p.border)
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if enabled { p.text } else { p.text_muted })
        .when(enabled, |el| el.cursor_pointer().hover(|s| s.bg(p.hover)))
        .child(glyph)
        .child(label)
}

fn paint_play_triangle(color: Hsla) -> AnyElement {
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _cx| {
            let x0 = f32::from(bounds.origin.x) + 1.5;
            let y0 = f32::from(bounds.origin.y) + 1.0;
            let mut pb = PathBuilder::fill();
            pb.move_to(point(px(x0), px(y0)));
            pb.line_to(point(px(x0 + 7.5), px(y0 + 4.0)));
            pb.line_to(point(px(x0), px(y0 + 8.0)));
            pb.close();
            if let Ok(path) = pb.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(10.0))
    .into_any_element()
}

fn paint_stop_square(color: Hsla) -> AnyElement {
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _cx| {
            let x0 = f32::from(bounds.origin.x) + 1.5;
            let y0 = f32::from(bounds.origin.y) + 1.5;
            let mut pb = PathBuilder::fill();
            pb.move_to(point(px(x0), px(y0)));
            pb.line_to(point(px(x0 + 7.0), px(y0)));
            pb.line_to(point(px(x0 + 7.0), px(y0 + 7.0)));
            pb.line_to(point(px(x0), px(y0 + 7.0)));
            pb.close();
            if let Ok(path) = pb.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(10.0))
    .into_any_element()
}

fn render_engine_chip(engine: DbEngine, theme: &KovaTheme) -> Div {
    let is_dark = theme.active.metadata.polarity == ThemePolarity::Dark;
    let color = match (engine, is_dark) {
        (DbEngine::PostgreSql, true) => rgb(0x0060_A5FA),
        (DbEngine::PostgreSql, false) => rgb(0x001D_4ED8),
        (DbEngine::MySql, true) => rgb(0x0056_D4DD),
        (DbEngine::MySql, false) => rgb(0x000E_7490),
        (DbEngine::MariaDb, true) => rgb(0x00F6_C177),
        (DbEngine::MariaDb, false) => rgb(0x00B4_5309),
        (DbEngine::Sqlite, true) => rgb(0x0098_E08D),
        (DbEngine::Sqlite, false) => rgb(0x0015_803D),
        (DbEngine::MongoDb, true) => rgb(0x004A_DE80),
        (DbEngine::MongoDb, false) => rgb(0x0016_6534),
        (DbEngine::Redis, true) => rgb(0x00F8_7171),
        (DbEngine::Redis, false) => rgb(0x00B9_1C1C),
    };
    div()
        .px(px(4.0))
        .py(px(1.0))
        .rounded(px(3.0))
        .bg(hsla_from_rgba(theme.surfaces().hover))
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color)
        .child(engine.short_label())
}

/// Renders the compact `DEV` / `STG` / `PROD` environment pill when configured.
#[must_use]
pub fn render_env_badge(env: EnvironmentTag, p: &ControlPalette) -> Option<Div> {
    let (label, tone) = match env {
        EnvironmentTag::None => return None,
        EnvironmentTag::Dev => ("DEV", &p.accent),
        EnvironmentTag::Staging => ("STG", &p.warning),
        EnvironmentTag::Prod => ("PROD", &p.danger),
    };
    Some(
        div()
            .px(px(5.0))
            .py(px(1.0))
            .rounded(px(3.0))
            .bg(tone.subtle_bg)
            .border_1()
            .border_color(tone.border)
            .text_size(px(9.5))
            .font_weight(FontWeight::BOLD)
            .text_color(tone.subtle_fg)
            .child(label),
    )
}

/// Renders the floating dropdown menu for Data Source or Schema selection inside a Query Console.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "renders either source or schema options anchored near the console header"
)]
pub fn render_console_dropdown_overlay(
    console: &QueryConsoleState,
    explorer: &DatabaseExplorerModel,
    theme: &KovaTheme,
    on_select_source: impl Fn(DataSourceId, &mut crate::WorkspaceShell, &mut Window, &mut AppCtx<'_>)
    + Clone
    + 'static,
    on_select_schema: impl Fn(String, &mut crate::WorkspaceShell, &mut Window, &mut AppCtx<'_>)
    + Clone
    + 'static,
    on_dismiss: impl Fn(&mut crate::WorkspaceShell, &mut Window, &mut AppCtx<'_>) + Clone + 'static,
    cx: &AppCtx<'_>,
) -> Option<Stateful<Div>> {
    let kind = console.active_dropdown?;
    let p = ControlPalette::from_theme(theme);
    let surfaces = theme.surfaces();
    let borders = theme.borders();

    let mut card = div()
        .id("console-dropdown-card")
        .w(px(260.0))
        .max_h(px(240.0))
        .overflow_y_scroll()
        .p(px(4.0))
        .rounded(px(6.0))
        .bg(hsla_from_rgba(surfaces.elevated))
        .border_1()
        .border_color(hsla_from_rgba(borders.strong))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        });

    match kind {
        ConsoleDropdownKind::DataSource => {
            let sources = explorer.sources();
            if sources.is_empty() {
                card = card.child(
                    div()
                        .px(px(8.0))
                        .py(px(6.0))
                        .text_size(px(12.0))
                        .text_color(p.text_muted)
                        .child("No configured data sources"),
                );
            } else {
                for (idx, entry) in sources.iter().enumerate() {
                    let src = &entry.summary;
                    let selected = console.source_id.as_deref() == Some(src.config.id.0.as_str());
                    let id_clone = src.config.id.clone();
                    let cb = on_select_source.clone();
                    let label = format!(
                        "{} ({})",
                        src.config.effective_name(),
                        src.config.engine.short_label()
                    );
                    card = card.child(
                        SelectInput::option_row(
                            SharedString::from(format!("console-opt-src-{idx}")),
                            label,
                            selected,
                            &p,
                        )
                        .on_click(cx.listener(
                            move |shell, _: &ClickEvent, window, cx| {
                                cb(id_clone.clone(), shell, window, cx);
                            },
                        )),
                    );
                }
            }
        }
        ConsoleDropdownKind::Schema => {
            let schemas = console
                .source_id
                .as_deref()
                .map(|id| explorer.schema_names(&DataSourceId(id.to_owned())))
                .unwrap_or_default();
            if schemas.is_empty() {
                card = card.child(
                    div()
                        .px(px(8.0))
                        .py(px(6.0))
                        .text_size(px(12.0))
                        .text_color(p.text_muted)
                        .child("No schemas loaded"),
                );
            } else {
                for (idx, schema_name) in schemas.iter().enumerate() {
                    let selected = console.schema.as_deref() == Some(schema_name.as_str());
                    let s_clone = schema_name.clone();
                    let cb = on_select_schema.clone();
                    card = card.child(
                        SelectInput::option_row(
                            SharedString::from(format!("console-opt-schema-{idx}")),
                            schema_name.clone(),
                            selected,
                            &p,
                        )
                        .on_click(cx.listener(
                            move |shell, _: &ClickEvent, window, cx| {
                                cb(s_clone.clone(), shell, window, cx);
                            },
                        )),
                    );
                }
            }
        }
    }

    let left_offset = match kind {
        ConsoleDropdownKind::DataSource => 18.0,
        ConsoleDropdownKind::Schema => 200.0,
    };

    Some(
        div()
            .id("console-dropdown-scrim")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |shell, _: &MouseDownEvent, window, cx| {
                    on_dismiss(shell, window, cx);
                }),
            )
            .child(div().pt(px(68.0)).pl(px(left_offset)).child(card)),
    )
}

/// Actions emitted by controls inside the SQL Query History modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryModalAction {
    /// Close the history modal.
    Close,
    /// Toggle between `This Source` and `All Sources`.
    ToggleScope,
    /// Remove all unpinned entries.
    ClearUnpinned,
    /// Select row `index`.
    SelectIndex(usize),
    /// Paste selected entry into the console editor.
    Paste(u64),
    /// Replace editor statement / append and immediately execute.
    ReplaceAndRun(u64),
    /// Copy entry SQL to clipboard.
    Copy(u64),
    /// Pin or unpin entry.
    TogglePin(u64),
    /// Delete entry.
    Delete(u64),
}

/// Renders the `620 × 440 px` floating SQL Query History modal (`⌘⌥E` / `Ctrl+Alt+E`).
#[allow(
    clippy::too_many_lines,
    reason = "renders the full modal chrome, virtualized uniform_list, SQL preview, and footer actions"
)]
pub fn render_query_history_modal(
    overlay: &QueryHistoryOverlay,
    store: &QueryHistoryStore,
    scroll: &UniformListScrollHandle,
    theme: &KovaTheme,
    on_action: impl Fn(HistoryModalAction, &mut crate::WorkspaceShell, &mut Window, &mut AppCtx<'_>)
    + Clone
    + 'static,
    cx: &AppCtx<'_>,
) -> Option<Stateful<Div>> {
    if !overlay.is_open() {
        return None;
    }
    let p = ControlPalette::from_theme(theme);
    let surfaces = theme.surfaces();
    let borders = theme.borders();
    let gutter = theme.gutter();
    let editor_tok = theme.editor();

    let entries: Vec<QueryHistoryEntry> = overlay
        .filtered_entries(store)
        .into_iter()
        .cloned()
        .collect();
    let selected = entries.get(overlay.selected_index()).cloned();
    let entry_count = entries.len();
    let selected_idx = overlay.selected_index();
    let green = hsla_from_rgba(gutter.run_icon);
    let red = hsla_from_rgba(editor_tok.diagnostic_error);
    let row_active_bg = hsla_from_rgba(surfaces.active);
    let row_hover_bg = hsla_from_rgba(surfaces.hover);

    let on_row_click = on_action.clone();
    let list_view = uniform_list(
        ElementId::Name(SharedString::from("sql-query-history-list")),
        entry_count,
        cx.processor(move |_shell, range: std::ops::Range<usize>, _window, cx| {
            let mut items = Vec::with_capacity(range.len());
            for idx in range {
                let Some(entry) = entries.get(idx) else {
                    continue;
                };
                let is_sel = idx == selected_idx;
                let (glyph, glyph_color, status_suffix) = match &entry.outcome {
                    QueryOutcome::Succeeded { row_count } => (
                        "✓",
                        green,
                        row_count.map_or_else(
                            || format!("{} ms", entry.duration_ms),
                            |r| format!("{r} rows · {} ms", entry.duration_ms),
                        ),
                    ),
                    QueryOutcome::Failed { .. } => ("✕", red, format!("{} ms", entry.duration_ms)),
                    QueryOutcome::Cancelled => (
                        "■",
                        p.warning.subtle_fg,
                        format!("{} ms", entry.duration_ms),
                    ),
                };
                let preview = collapse_sql_preview(&entry.sql);
                let src_tag = match entry.schema.as_deref() {
                    Some(sch) => format!("{}.{sch}", entry.source_name),
                    None => entry.source_name.clone(),
                };
                let cb = on_row_click.clone();
                let entry_id = entry.id;
                let pin_mark = if entry.pinned { "★ " } else { "" };
                let row = div()
                    .id(SharedString::from(format!("history-row-{idx}")))
                    .w_full()
                    .h(px(HISTORY_ROW_HEIGHT_PX))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .rounded(px(4.0))
                    .when(is_sel, |r| r.bg(row_active_bg))
                    .hover(move |s| s.bg(row_hover_bg))
                    .cursor_pointer()
                    .on_click(cx.listener(move |shell, ev: &ClickEvent, window, cx| {
                        if ev.click_count() >= 2 {
                            cb(HistoryModalAction::Paste(entry_id), shell, window, cx);
                        } else {
                            cb(HistoryModalAction::SelectIndex(idx), shell, window, cx);
                        }
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(glyph_color)
                                    .child(glyph),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_size(px(12.0))
                                    .text_color(p.text)
                                    .child(format!("{pin_mark}{preview}")),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(px(10.5))
                            .text_color(p.text_muted)
                            .child(src_tag)
                            .child(status_suffix),
                    );
                items.push(row);
            }
            items
        }),
    )
    .track_scroll(scroll.clone())
    .size_full();

    let scope_label = if overlay.current_source_only() {
        "This Source"
    } else {
        "All Sources"
    };

    let on_close = on_action.clone();
    let on_scope = on_action.clone();
    let on_clear = on_action.clone();
    let on_scrim_close = on_action.clone();

    let preview_sql = selected.as_ref().map_or_else(
        || "Select a query to preview its SQL.".to_owned(),
        |entry| entry.sql.clone(),
    );
    let preview_error = selected.as_ref().and_then(|entry| match &entry.outcome {
        QueryOutcome::Failed { message } => Some(format!("✕ {message}")),
        _ => None,
    });

    let footer_actions = selected.as_ref().map(|entry| {
        let id = entry.id;
        let pin_label = if entry.pinned { "Unpin" } else { "Pin" };
        let on_paste = on_action.clone();
        let on_replace_run = on_action.clone();
        let on_copy = on_action.clone();
        let on_pin = on_action.clone();
        let on_del = on_action.clone();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Button::new("Copy", PluginVariant::Muted)
                            .render("history-copy", &p)
                            .h(px(26.0))
                            .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                                on_copy(HistoryModalAction::Copy(id), shell, window, cx);
                            })),
                    )
                    .child(
                        Button::new(pin_label, PluginVariant::Muted)
                            .render("history-pin", &p)
                            .h(px(26.0))
                            .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                                on_pin(HistoryModalAction::TogglePin(id), shell, window, cx);
                            })),
                    )
                    .child(
                        Button::new("Delete", PluginVariant::Muted)
                            .render("history-delete", &p)
                            .h(px(26.0))
                            .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                                on_del(HistoryModalAction::Delete(id), shell, window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Button::new("Paste into Console", PluginVariant::Accent)
                            .render("history-paste", &p)
                            .h(px(26.0))
                            .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                                on_paste(HistoryModalAction::Paste(id), shell, window, cx);
                            })),
                    )
                    .child(
                        Button::new("Replace & Run", PluginVariant::Primary)
                            .render("history-replace-run", &p)
                            .h(px(26.0))
                            .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                                on_replace_run(
                                    HistoryModalAction::ReplaceAndRun(id),
                                    shell,
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
    });

    let modal_card = div()
        .id("sql-history-modal-card")
        .w(px(HISTORY_MODAL_WIDTH_PX))
        .h(px(HISTORY_MODAL_HEIGHT_PX))
        .flex()
        .flex_col()
        .rounded(px(8.0))
        .bg(hsla_from_rgba(surfaces.elevated))
        .border_1()
        .border_color(hsla_from_rgba(borders.strong))
        .shadow_xl()
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            div()
                .h(px(36.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .border_b_1()
                .border_color(hsla_from_rgba(borders.subtle))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child("SQL Query History"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            Button::new(scope_label, PluginVariant::Accent)
                                .render("history-scope-toggle", &p)
                                .h(px(24.0))
                                .text_size(px(11.0))
                                .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                                    on_scope(HistoryModalAction::ToggleScope, shell, window, cx);
                                })),
                        )
                        .child(
                            Button::ghost("Clear Unpinned", PluginVariant::Muted)
                                .render("history-clear-unpinned", &p)
                                .h(px(24.0))
                                .text_size(px(11.0))
                                .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                                    on_clear(HistoryModalAction::ClearUnpinned, shell, window, cx);
                                })),
                        )
                        .child(
                            Button::ghost("×", PluginVariant::Muted)
                                .render("history-close", &p)
                                .h(px(24.0))
                                .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                                    on_close(HistoryModalAction::Close, shell, window, cx);
                                })),
                        ),
                ),
        )
        .child(
            div()
                .p(px(10.0))
                .border_b_1()
                .border_color(hsla_from_rgba(borders.subtle))
                .child({
                    let mut input =
                        TextInput::new(overlay.filter_text()).placeholder("Filter SQL history…");
                    input.focused = true;
                    input.render("history-search-input", 598.0, &p)
                }),
        )
        .child(div().flex_1().min_h(px(0.0)).p(px(6.0)).child(list_view))
        .child(
            div()
                .id("sql-history-preview-scroll")
                .h(px(88.0))
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(10.0))
                .bg(hsla_from_rgba(surfaces.input))
                .border_t_1()
                .border_color(hsla_from_rgba(borders.subtle))
                .overflow_y_scroll()
                .text_size(px(11.5))
                .text_color(p.text)
                .children(
                    preview_error.map(|err| div().text_size(px(11.0)).text_color(red).child(err)),
                )
                .child(preview_sql),
        )
        .child(
            div()
                .h(px(42.0))
                .flex_none()
                .flex()
                .items_center()
                .px(px(12.0))
                .border_t_1()
                .border_color(hsla_from_rgba(borders.subtle))
                .children(footer_actions),
        );

    Some(
        div()
            .id("sql-history-scrim")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla_from_rgba(surfaces.overlay))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |shell, _: &MouseDownEvent, window, cx| {
                    on_scrim_close(HistoryModalAction::Close, shell, window, cx);
                }),
            )
            .child(modal_card),
    )
}

/// Returns a readable data source summary for tests and diagnostics.
#[must_use]
pub fn format_source_label(summary: &DataSourceSummary) -> String {
    format!(
        "{} ({})",
        summary.config.effective_name(),
        summary.config.engine.display_name()
    )
}

#[cfg(test)]
mod tests {
    use kova_core::sql_console::{QueryConsoleId, QueryOutcome};

    use super::*;
    use crate::database::{
        ColumnMeta, DataSourceConfig, ForeignKeyRef, FunctionMeta, PasswordStorage, SchemaMeta,
        SchemaObjects, SecretRef, SshTunnelConfig, SslConfig, TableMeta, ViewMeta,
    };

    #[allow(
        clippy::too_many_lines,
        reason = "test fixture populates multi-source explorer catalog"
    )]
    fn sample_explorer() -> DatabaseExplorerModel {
        let mut model = DatabaseExplorerModel::new();
        let pg_id = DataSourceId("pg-orders".to_owned());
        let sqlite_id = DataSourceId("sqlite-local".to_owned());
        model.set_sources(vec![
            DataSourceSummary {
                config: DataSourceConfig {
                    id: pg_id.clone(),
                    name: "prod-orders-pg".to_owned(),
                    engine: DbEngine::PostgreSql,
                    scope: crate::database::ConnectionScope::Global,
                    host: Some("127.0.0.1".to_owned()),
                    port: Some(5432),
                    database: Some("orders".to_owned()),
                    file_path: None,
                    username: Some("postgres".to_owned()),
                    environment: EnvironmentTag::Prod,
                    read_only: false,
                    ssl: SslConfig::default(),
                    ssh: SshTunnelConfig::default(),
                    password_storage: PasswordStorage::Prompt,
                    secret_ref: SecretRef::Prompt,
                },
                status: ConnectionStatus::Connected {
                    server_version: Some("16.4".to_owned()),
                },
            },
            DataSourceSummary {
                config: DataSourceConfig {
                    id: sqlite_id.clone(),
                    name: "local-sqlite".to_owned(),
                    engine: DbEngine::Sqlite,
                    scope: crate::database::ConnectionScope::Global,
                    host: None,
                    port: None,
                    database: None,
                    file_path: Some(PathBuf::from("local.sqlite")),
                    username: None,
                    environment: EnvironmentTag::Dev,
                    read_only: false,
                    ssl: SslConfig::default(),
                    ssh: SshTunnelConfig::default(),
                    password_storage: PasswordStorage::Prompt,
                    secret_ref: SecretRef::Prompt,
                },
                status: ConnectionStatus::Disconnected,
            },
        ]);
        model.apply_event(crate::database::DatabaseEvent::SchemasLoaded {
            source_id: pg_id.clone(),
            schemas: vec![SchemaMeta {
                name: "public".to_owned(),
                objects_state: LoadState::Loaded(SchemaObjects {
                    tables: vec![TableMeta {
                        schema: "public".to_owned(),
                        name: "orders".to_owned(),
                        estimated_rows: Some(100),
                        columns_state: LoadState::Loaded(vec![
                            ColumnMeta {
                                name: "id".to_owned(),
                                data_type: "uuid".to_owned(),
                                nullable: false,
                                is_primary_key: true,
                                foreign_key: None,
                                default_expr: None,
                                ordinal_position: 1,
                            },
                            ColumnMeta {
                                name: "customer_id".to_owned(),
                                data_type: "uuid".to_owned(),
                                nullable: false,
                                is_primary_key: false,
                                foreign_key: Some(ForeignKeyRef {
                                    constraint_name: None,
                                    target_schema: "public".to_owned(),
                                    target_table: "customers".to_owned(),
                                    target_column: "id".to_owned(),
                                    on_delete: None,
                                    on_update: None,
                                }),
                                default_expr: None,
                                ordinal_position: 2,
                            },
                        ]),
                    }],
                    views: vec![ViewMeta {
                        schema: "public".to_owned(),
                        name: "v_orders".to_owned(),
                        columns_state: LoadState::Loaded(vec![]),
                    }],
                    indexes: Vec::new(),
                    sequences: Vec::new(),
                    functions: vec![FunctionMeta {
                        schema: "public".to_owned(),
                        name: "calc_tax".to_owned(),
                        args_signature: "uuid".to_owned(),
                        return_type: "numeric".to_owned(),
                        is_procedure: false,
                    }],
                }),
            }],
        });
        model
    }

    #[test]
    fn converts_explorer_model_to_sql_schema_catalog() {
        let explorer = sample_explorer();
        let catalog = build_sql_catalog(
            &explorer,
            &DataSourceId("pg-orders".to_owned()),
            Some("public"),
        );
        assert_eq!(catalog.dialect, SqlDialect::PostgreSql);
        assert_eq!(catalog.default_schema.as_deref(), Some("public"));
        assert_eq!(catalog.schemas, vec!["public"]);
        assert_eq!(catalog.tables.len(), 2);
        assert_eq!(catalog.tables[0].kind, SqlTableKind::Table);
        assert!(catalog.tables[0].columns[0].is_primary_key);
        assert!(catalog.tables[0].columns[1].is_foreign_key);
        assert_eq!(catalog.tables[1].kind, SqlTableKind::View);
        assert_eq!(catalog.functions.len(), 1);
    }

    #[test]
    fn header_state_machine_switches_sources_and_tracks_tx_and_execution() {
        let explorer = sample_explorer();
        let mut console = QueryConsoleState::new(
            QueryConsoleId(1),
            Some("pg-orders".to_owned()),
            Some("prod-orders-pg".to_owned()),
            Some("public".to_owned()),
            SqlDialect::PostgreSql,
        );
        assert!(console.can_run());

        // Switching Data Source resets schema to new source's default schema and clears tx.
        console.tx_mode = TransactionMode::Manual;
        console.in_transaction = true;
        let sqlite = explorer
            .source_entry(&DataSourceId("sqlite-local".to_owned()))
            .expect("sqlite source");
        console.set_source(
            sqlite.summary.config.id.0.clone(),
            sqlite.summary.config.effective_name(),
            sqlite.summary.config.engine.to_sql_dialect(),
            explorer
                .schema_names(&sqlite.summary.config.id)
                .into_iter()
                .next(),
        );
        assert_eq!(console.schema.as_deref(), Some("main"));
        assert!(!console.in_transaction);
        assert_eq!(console.dialect, SqlDialect::Sqlite);

        // Running disables Run and activates Stop; stale execution_id is ignored.
        console.apply_started(42);
        assert!(!console.can_run());
        assert!(console.is_running());
        assert!(!console.apply_finished(41, 10, Some(1)));
        assert!(console.is_running());
        assert!(console.apply_finished(42, 15, Some(7)));
        assert!(console.can_run());
    }

    #[test]
    fn history_overlay_filters_and_navigates_with_keyboard() {
        let mut store = QueryHistoryStore::new();
        let id1 = store.record(
            "pg-orders",
            "prod-orders-pg",
            Some("public".to_owned()),
            "SELECT * FROM orders;",
            100,
            10,
            QueryOutcome::Succeeded { row_count: Some(5) },
        );
        let id2 = store.record(
            "sqlite-local",
            "local-sqlite",
            Some("main".to_owned()),
            "SELECT * FROM users;",
            200,
            4,
            QueryOutcome::Succeeded { row_count: Some(2) },
        );

        let mut overlay = QueryHistoryOverlay::new();
        overlay.open_for(PaneId(1), TabId(1), Some("pg-orders".to_owned()), &store);
        assert!(overlay.is_open());
        assert_eq!(overlay.selected_entry(&store).map(|e| e.id), Some(id2));

        let down = Keystroke::parse("down").expect("down");
        assert_eq!(
            overlay.handle_key(&down, &store),
            HistoryKeyOutcome::Consumed
        );
        assert_eq!(overlay.selected_entry(&store).map(|e| e.id), Some(id1));

        overlay.toggle_scope(&store);
        assert!(overlay.current_source_only());
        assert_eq!(overlay.filtered_entries(&store).len(), 1);

        let enter = Keystroke::parse("enter").expect("enter");
        assert_eq!(
            overlay.handle_key(&enter, &store),
            HistoryKeyOutcome::PasteSelected(id1)
        );

        let esc = Keystroke::parse("escape").expect("escape");
        assert_eq!(overlay.handle_key(&esc, &store), HistoryKeyOutcome::Close);
        assert!(!overlay.is_open());
    }

    #[test]
    fn sql_entry_points_map_statements_and_gutter_lines() {
        let sql = "-- first\nSELECT 1;\n\nSELECT * FROM orders;";
        let eps = sql_entry_points(sql);
        assert_eq!(eps.len(), 2);
        assert_eq!(eps[0].kind, EntryPointKind::SqlStatement);
        assert_eq!(eps[0].icon_role, GutterIconRole::Run);
        assert_eq!(eps[0].line, 1);
        assert_eq!(eps[1].line, 3);
        assert_eq!(eps[1].label, "SELECT * FROM orders");
    }
}
