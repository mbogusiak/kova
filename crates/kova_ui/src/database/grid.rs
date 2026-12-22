//! Virtualized 120 FPS SQL Data Grid, Value Inspector, DML generator, and SQL
//! error diagnostic panel (`KOVA-069`).
//!
//! All domain logic — indexed filtering/sorting, rectangular cell selection,
//! pending edit/insert/delete buffering, parameterized DML batch generation,
//! zero-dependency JSON pretty-printing/hex dump, and error snippet slicing —
//! lives in pure Rust structs tested without a GPUI window.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Div, FontWeight, InteractiveElement as _, IntoElement as _,
    MouseButton, MouseDownEvent, ParentElement as _, Point, ScrollWheelEvent, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use kova_core::WorktreeId;
use kova_theme::PluginVariant;

use crate::controls::{Badge, Button, ControlPalette, TextInput, TextInputState};
use crate::database::export::{ExportFormat, ExportScope, is_valid_json};
use crate::database::{
    DataSourceId, DatabaseCommand, DatabaseEvent, DbEngine, DbValue, DmlKind, Editability,
    EditableTableRef, EnvironmentTag, GridColumnMeta, ParameterizedStatement, QueryConsoleId,
    ResultSetPage, SortDirection, SortSpec, SqlErrorInfo, SqlParam, format_count_with_commas,
    format_duration_ms, line_col_from_char_pos,
};
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Fixed sticky column header height in logical pixels (`spec.md` §FR-2).
pub const GRID_HEADER_HEIGHT_PX: f32 = 28.0;
/// Fixed row height required by [`gpui::uniform_list`] for 120 FPS virtualization.
pub const GRID_ROW_HEIGHT_PX: f32 = 24.0;
/// Fixed width of the pinned `#` row-number column in logical pixels.
pub const GRID_ROW_NUMBER_WIDTH_PX: f32 = 48.0;
/// Minimum resizable column width in logical pixels.
pub const GRID_COL_MIN_WIDTH_PX: f32 = 56.0;
/// Maximum resizable column width in logical pixels.
pub const GRID_COL_MAX_WIDTH_PX: f32 = 640.0;
/// Default column width when no content-based hint exists.
pub const GRID_COL_DEFAULT_WIDTH_PX: f32 = 156.0;
/// Width of the right edge column resize handle in logical pixels.
pub const GRID_COL_RESIZE_HANDLE_PX: f32 = 5.0;
/// Height of the multi-result tab strip in logical pixels.
pub const RESULT_TAB_STRIP_HEIGHT_PX: f32 = 28.0;
/// Default width of the Value Inspector side drawer.
pub const INSPECTOR_DEFAULT_WIDTH_PX: f32 = 360.0;
/// Minimum width of the Value Inspector side drawer.
pub const INSPECTOR_MIN_WIDTH_PX: f32 = 260.0;
/// Maximum width of the Value Inspector side drawer.
pub const INSPECTOR_MAX_WIDTH_PX: f32 = 520.0;
/// Selectable page size presets.
pub const PAGE_SIZE_OPTIONS: [usize; 4] = [50, 100, 500, 1000];
/// Maximum columns in a multi-column sort stack.
const MAX_SORT_SPECS: usize = 4;

/// Reference to a logical row displayed in the grid (`Existing` page row or `Inserted` draft).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GridRowRef {
    /// Row index into [`ResultSetPage::rows`].
    Existing(usize),
    /// Row index into [`PendingChanges::inserts`].
    Inserted(usize),
}

/// Newly added uncommitted row buffered in [`PendingChanges`].
#[derive(Debug, Clone, PartialEq)]
pub struct InsertedRow {
    /// Local sequential identifier for display (`+1`, `+2`, …).
    pub id: u64,
    /// Per-column cell override (`None` means `<DEFAULT>`).
    pub cells: Vec<Option<DbValue>>,
}

/// Uncommitted in-place `UPDATE` / `INSERT` / `DELETE` edits for one result grid.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PendingChanges {
    /// Modified cells keyed by `(base_row_index, col_index)`.
    pub edits: BTreeMap<(usize, usize), DbValue>,
    /// Newly inserted rows appended after existing rows.
    pub inserts: Vec<InsertedRow>,
    /// Base row indices marked for deletion.
    pub deletes: BTreeSet<usize>,
    next_insert_id: u64,
}

impl PendingChanges {
    /// Returns `true` when there are no uncommitted edits, inserts, or deletes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty() && self.inserts.is_empty() && self.deletes.is_empty()
    }

    /// Total number of uncommitted mutations (`edits + inserts + deletes`).
    #[must_use]
    pub fn change_count(&self) -> usize {
        self.edits.len() + self.inserts.len() + self.deletes.len()
    }

    /// Returns `true` when `(row_ref, col_idx)` has an uncommitted edit or belongs to an inserted row.
    #[must_use]
    pub fn is_cell_dirty(&self, row_ref: GridRowRef, col_idx: usize) -> bool {
        match row_ref {
            GridRowRef::Existing(base_row) => self.edits.contains_key(&(base_row, col_idx)),
            GridRowRef::Inserted(ins_idx) => self
                .inserts
                .get(ins_idx)
                .and_then(|r| r.cells.get(col_idx))
                .is_some_and(Option::is_some),
        }
    }

    /// Returns `true` when `row_ref` is marked for deletion.
    #[must_use]
    pub fn is_row_deleted(&self, row_ref: GridRowRef) -> bool {
        match row_ref {
            GridRowRef::Existing(base_row) => self.deletes.contains(&base_row),
            GridRowRef::Inserted(_) => false,
        }
    }
}

/// Active rectangular selection and focused cell in visual grid coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CellSelection {
    /// Selection anchor `(visual_row, col_index)`.
    pub anchor: Option<(usize, usize)>,
    /// Selection focus `(visual_row, col_index)`.
    pub focus: Option<(usize, usize)>,
}

impl CellSelection {
    /// Selects `(row, col)`, extending from the existing anchor when `extend == true`.
    pub fn select_cell(&mut self, row: usize, col: usize, extend: bool) {
        if extend && self.anchor.is_some() {
            self.focus = Some((row, col));
        } else {
            self.anchor = Some((row, col));
            self.focus = Some((row, col));
        }
    }

    /// Moves the active cell cursor by `(dr, dc)` clamped to `0..max_rows × 0..max_cols`.
    pub fn move_cursor(
        &mut self,
        dr: isize,
        dc: isize,
        max_rows: usize,
        max_cols: usize,
        extend: bool,
    ) {
        if max_rows == 0 || max_cols == 0 {
            self.anchor = None;
            self.focus = None;
            return;
        }
        let (cur_r, cur_c) = self.focus.unwrap_or((0, 0));
        let next_r = cur_r.saturating_add_signed(dr).min(max_rows - 1);
        let next_c = cur_c.saturating_add_signed(dc).min(max_cols - 1);
        self.select_cell(next_r, next_c, extend);
    }

    /// Selects the entire visible grid (`(0, 0)..=(max_rows - 1, max_cols - 1)`).
    pub const fn select_all(&mut self, max_rows: usize, max_cols: usize) {
        if max_rows == 0 || max_cols == 0 {
            self.anchor = None;
            self.focus = None;
        } else {
            self.anchor = Some((0, 0));
            self.focus = Some((max_rows - 1, max_cols - 1));
        }
    }

    /// Returns the inclusive normalized rectangle `((min_r, min_c), (max_r, max_c))`.
    #[must_use]
    pub fn selected_rect(&self) -> Option<((usize, usize), (usize, usize))> {
        let (ar, ac) = self.anchor?;
        let (fr, fc) = self.focus?;
        Some(((ar.min(fr), ac.min(fc)), (ar.max(fr), ac.max(fc))))
    }

    /// Returns `true` when `(vis_row, col)` falls inside the active selection rectangle.
    #[must_use]
    pub fn is_selected(&self, vis_row: usize, col: usize) -> bool {
        self.selected_rect().is_some_and(|((r0, c0), (r1, c1))| {
            vis_row >= r0 && vis_row <= r1 && col >= c0 && col <= c1
        })
    }

    /// Returns `true` when `(vis_row, col)` is the focused cell.
    #[must_use]
    pub fn is_focused(&self, vis_row: usize, col: usize) -> bool {
        self.focus == Some((vis_row, col))
    }

    /// Returns all selected visual row indices in ascending order.
    #[must_use]
    pub fn selected_visual_rows(&self) -> Vec<usize> {
        self.selected_rect()
            .map_or_else(Vec::new, |((r0, _), (r1, _))| (r0..=r1).collect())
    }
}

/// Filter bar evaluation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FilterMode {
    /// Instant in-memory `O(N)` substring / `col:value` filtering on the active page.
    #[default]
    Local,
    /// Server-side `WHERE` predicate dispatched via [`DatabaseCommand::FetchPage`].
    ServerWhere,
}

/// Parsed local filter query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalFilterQuery<'a> {
    /// Empty query — shows all rows.
    All,
    /// Column-targeted `column:substring` query.
    ColumnSubstring {
        /// Column name prefix/exact match (case-insensitive).
        column: &'a str,
        /// Substring needle (case-insensitive).
        needle: &'a str,
    },
    /// Substring match across any column in the row.
    AnyColumnSubstring(&'a str),
}

/// State of the grid filter input and mode toggle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterState {
    /// Filter bar input state.
    pub input: TextInputState,
    /// Whether the filter operates locally or emits server `WHERE`.
    pub mode: FilterMode,
    /// Currently applied server-side `WHERE` clause (if any).
    pub active_server_where: Option<String>,
    /// Whether the filter input currently owns keyboard input.
    pub focused: bool,
}

impl FilterState {
    /// Parses the current filter input as a [`LocalFilterQuery`].
    #[must_use]
    pub fn parse_local(&self) -> LocalFilterQuery<'_> {
        let trimmed = self.input.text().trim();
        if trimmed.is_empty() {
            return LocalFilterQuery::All;
        }
        if let Some((col, val)) = trimmed.split_once(':')
            && !col.is_empty()
            && !col.contains(char::is_whitespace)
        {
            return LocalFilterQuery::ColumnSubstring {
                column: col,
                needle: val.trim(),
            };
        }
        LocalFilterQuery::AnyColumnSubstring(trimmed)
    }
}

/// Active inline cell editor state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineCellEditor {
    /// Target logical row.
    pub row_ref: GridRowRef,
    /// Target column index.
    pub col_idx: usize,
    /// Single-line editor state.
    pub input: TextInputState,
}

/// Display mode of the side Value Inspector drawer (`FR-7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InspectorMode {
    /// Pretty-printed JSON with syntax highlighting.
    PrettyJson,
    /// Plain monospaced text (editable when table is editable).
    #[default]
    RawText,
    /// 16-byte-per-row hexadecimal + ASCII dump (for `BLOB` / `BYTEA`).
    HexDump,
}

/// State of the right-hand Value Inspector drawer inside `Database Results`.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent UI drawer state flags (open, wrap, editable, null, editor focus)"
)]
pub struct ValueInspectorState {
    /// Whether the drawer is open.
    pub is_open: bool,
    /// Drawer width in logical pixels (`260.0..=520.0`).
    pub width_px: f32,
    /// Target cell `(row_ref, col_idx)`.
    pub target: Option<(GridRowRef, usize)>,
    /// Inspected column name.
    pub column_name: String,
    /// Inspected database column type.
    pub data_type: String,
    /// 1-based visual row number shown in the inspector header.
    pub display_row_num: usize,
    /// Active view mode.
    pub mode: InspectorMode,
    /// Whether word wrap is enabled.
    pub word_wrap: bool,
    /// Whether the underlying cell is editable.
    pub editable: bool,
    /// Whether the inspected cell was `NULL`.
    pub is_null: bool,
    /// Raw bytes for `DbValue::Bytes` hex dump rendering.
    pub raw_bytes: Option<Vec<u8>>,
    /// Editable multi-line text buffer.
    pub text_lines: Vec<String>,
    /// Caret line (0-based) inside `text_lines`.
    pub cursor_line: usize,
    /// Caret character column (0-based) inside `text_lines[cursor_line]`.
    pub cursor_col: usize,
    /// Validation error (for example invalid JSON before `Apply to Cell`).
    pub validation_error: Option<String>,
    /// Whether the inspector editor currently holds keyboard focus.
    pub editor_focused: bool,
}

impl Default for ValueInspectorState {
    fn default() -> Self {
        Self {
            is_open: false,
            width_px: INSPECTOR_DEFAULT_WIDTH_PX,
            target: None,
            column_name: String::new(),
            data_type: String::new(),
            display_row_num: 1,
            mode: InspectorMode::RawText,
            word_wrap: true,
            editable: false,
            is_null: false,
            raw_bytes: None,
            text_lines: vec![String::new()],
            cursor_line: 0,
            cursor_col: 0,
            validation_error: None,
            editor_focused: false,
        }
    }
}

impl ValueInspectorState {
    /// Opens the inspector for `(row_ref, col_idx)` and auto-selects `PrettyJson`,
    /// `HexDump`, or `RawText` based on the value.
    pub fn open_for_cell(
        &mut self,
        row_ref: GridRowRef,
        col_idx: usize,
        display_row_num: usize,
        col: &GridColumnMeta,
        value: &DbValue,
        editable: bool,
    ) {
        self.is_open = true;
        self.target = Some((row_ref, col_idx));
        self.column_name.clone_from(&col.name);
        self.data_type.clone_from(&col.data_type);
        self.display_row_num = display_row_num;
        self.editable = editable;
        self.is_null = value.is_null();
        self.validation_error = None;
        self.editor_focused = false;

        match value {
            DbValue::Bytes(bytes) => {
                self.mode = InspectorMode::HexDump;
                self.raw_bytes = Some(bytes.clone());
                self.set_text(&format_hex_dump(bytes));
            }
            DbValue::Json(raw) => {
                self.raw_bytes = None;
                if let Some(pretty) = pretty_print_json(raw) {
                    self.mode = InspectorMode::PrettyJson;
                    self.set_text(&pretty);
                } else {
                    self.mode = InspectorMode::RawText;
                    self.set_text(raw);
                }
            }
            DbValue::Text(raw)
                if is_valid_json(raw) && raw.trim_start().starts_with(['{', '[']) =>
            {
                self.raw_bytes = None;
                self.mode = InspectorMode::PrettyJson;
                self.set_text(&pretty_print_json(raw).unwrap_or_else(|| raw.clone()));
            }
            DbValue::Null => {
                self.raw_bytes = None;
                self.mode = InspectorMode::RawText;
                self.set_text("");
            }
            other => {
                self.raw_bytes = None;
                self.mode = InspectorMode::RawText;
                self.set_text(&other.to_raw_text());
            }
        }
    }

    /// Closes the inspector drawer.
    pub const fn close(&mut self) {
        self.is_open = false;
        self.editor_focused = false;
    }

    /// Sets inspector text lines and places the caret at line 0, col 0.
    pub fn set_text(&mut self, text: &str) {
        self.text_lines = if text.is_empty() {
            vec![String::new()]
        } else {
            text.split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l).to_owned())
                .collect()
        };
        self.cursor_line = 0;
        self.cursor_col = 0;
    }

    /// Returns the full buffer text joined by `\n`.
    #[must_use]
    pub fn full_text(&self) -> String {
        self.text_lines.join("\n")
    }

    /// Switches display mode (`PrettyJson`, `RawText`, `HexDump`).
    pub fn set_mode(&mut self, mode: InspectorMode) {
        self.mode = mode;
        self.validation_error = None;
        if mode == InspectorMode::PrettyJson {
            let current = self.full_text();
            if let Some(pretty) = pretty_print_json(&current) {
                self.set_text(&pretty);
            }
        } else if mode == InspectorMode::HexDump
            && let Some(bytes) = &self.raw_bytes
        {
            self.set_text(&format_hex_dump(bytes));
        }
    }

    /// Returns formatted text suitable for `Copy Formatted`.
    #[must_use]
    pub fn formatted_copy_text(&self) -> String {
        match self.mode {
            InspectorMode::HexDump => self
                .raw_bytes
                .as_deref()
                .map_or_else(|| self.full_text(), format_hex_dump),
            InspectorMode::PrettyJson => {
                let text = self.full_text();
                pretty_print_json(&text).unwrap_or(text)
            }
            InspectorMode::RawText => self.full_text(),
        }
    }

    /// Returns minified JSON text if the buffer is valid JSON.
    #[must_use]
    pub fn minified_copy_text(&self) -> Option<String> {
        minify_json(&self.full_text())
    }

    /// Character and byte count summary for the inspector header (e.g. `2,418 chars · 2.4 KB`).
    #[must_use]
    pub fn size_summary(&self) -> String {
        if self.is_null {
            return "NULL".to_owned();
        }
        if let Some(bytes) = &self.raw_bytes {
            return format!(
                "{} bytes · {}",
                format_count_with_commas(bytes.len() as u64),
                crate::database::format_byte_size(bytes.len())
            );
        }
        let text = self.full_text();
        let chars = text.chars().count() as u64;
        format!(
            "{} chars · {}",
            format_count_with_commas(chars),
            crate::database::format_byte_size(text.len())
        )
    }

    /// Validates and parses the edited buffer for `Apply to Cell`.
    ///
    /// # Errors
    ///
    /// Returns an error string if the target column is `json`/`jsonb` and the edited text
    /// is not valid JSON.
    pub fn validate_for_apply(&mut self, data_type: &str) -> Result<DbValue, String> {
        let raw = self.full_text();
        let lower_type = data_type.trim().to_ascii_lowercase();
        if lower_type == "json" || lower_type == "jsonb" {
            if !is_valid_json(&raw) {
                let msg =
                    "Invalid JSON syntax — fix before applying to JSON/JSONB column".to_owned();
                self.validation_error = Some(msg.clone());
                return Err(msg);
            }
            self.validation_error = None;
            return Ok(DbValue::Json(raw));
        }
        self.validation_error = None;
        Ok(parse_edited_cell_text(&raw, data_type))
    }

    /// Handles a keystroke while the inspector text editor is focused.
    pub fn handle_key(&mut self, key: &str, text: Option<&str>) -> bool {
        if !self.editable || self.mode == InspectorMode::HexDump {
            return false;
        }
        self.validation_error = None;
        if self.text_lines.is_empty() {
            self.text_lines.push(String::new());
        }
        let line_idx = self.cursor_line.min(self.text_lines.len() - 1);
        match key {
            "enter" => {
                let byte = byte_idx_at_char(&self.text_lines[line_idx], self.cursor_col);
                let tail = self.text_lines[line_idx].split_off(byte);
                self.text_lines.insert(line_idx + 1, tail);
                self.cursor_line = line_idx + 1;
                self.cursor_col = 0;
                true
            }
            "backspace" => {
                if self.cursor_col > 0 {
                    let start = byte_idx_at_char(&self.text_lines[line_idx], self.cursor_col - 1);
                    let end = byte_idx_at_char(&self.text_lines[line_idx], self.cursor_col);
                    self.text_lines[line_idx].replace_range(start..end, "");
                    self.cursor_col -= 1;
                } else if line_idx > 0 {
                    let removed = self.text_lines.remove(line_idx);
                    let prev_len = self.text_lines[line_idx - 1].chars().count();
                    self.text_lines[line_idx - 1].push_str(&removed);
                    self.cursor_line = line_idx - 1;
                    self.cursor_col = prev_len;
                }
                true
            }
            "left" => {
                if self.cursor_col > 0 {
                    self.cursor_col -= 1;
                } else if line_idx > 0 {
                    self.cursor_line = line_idx - 1;
                    self.cursor_col = self.text_lines[self.cursor_line].chars().count();
                }
                true
            }
            "right" => {
                let len = self.text_lines[line_idx].chars().count();
                if self.cursor_col < len {
                    self.cursor_col += 1;
                } else if line_idx + 1 < self.text_lines.len() {
                    self.cursor_line = line_idx + 1;
                    self.cursor_col = 0;
                }
                true
            }
            "up" => {
                if line_idx > 0 {
                    self.cursor_line = line_idx - 1;
                    let len = self.text_lines[self.cursor_line].chars().count();
                    self.cursor_col = self.cursor_col.min(len);
                }
                true
            }
            "down" => {
                if line_idx + 1 < self.text_lines.len() {
                    self.cursor_line = line_idx + 1;
                    let len = self.text_lines[self.cursor_line].chars().count();
                    self.cursor_col = self.cursor_col.min(len);
                }
                true
            }
            "home" => {
                self.cursor_col = 0;
                true
            }
            "end" => {
                self.cursor_col = self.text_lines[line_idx].chars().count();
                true
            }
            _ => {
                if let Some(t) = text {
                    let clean: String = t.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        let byte = byte_idx_at_char(&self.text_lines[line_idx], self.cursor_col);
                        self.text_lines[line_idx].insert_str(byte, &clean);
                        self.cursor_col += clean.chars().count();
                        return true;
                    }
                }
                false
            }
        }
    }
}

fn byte_idx_at_char(s: &str, col: usize) -> usize {
    s.char_indices().nth(col).map_or(s.len(), |(idx, _)| idx)
}

/// Reason why DML generation or editing is blocked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditBlockedReason {
    /// Result set is read-only.
    ReadOnly(String),
    /// No pending changes exist to submit.
    NoPendingChanges,
    /// Primary key column could not be found in result projection.
    MissingPrimaryKeyColumn(String),
}

impl std::fmt::Display for EditBlockedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadOnly(reason) => f.write_str(reason),
            Self::NoPendingChanges => f.write_str("No pending changes to submit."),
            Self::MissingPrimaryKeyColumn(col) => {
                write!(f, "Primary key column `{col}` is missing from projection.")
            }
        }
    }
}

/// Pure headless state for one SQL result data grid (`FR-2`..`FR-9`).
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent grid UI toggle flags (server sort, page focus, preview, prod confirm)"
)]
pub struct DataGridState {
    /// Materialized page returned by the database driver.
    pub page: ResultSetPage,
    /// Active SQL dialect.
    pub engine: DbEngine,
    /// Environment safety tag (`PROD` guards commits).
    pub environment: EnvironmentTag,
    /// Column widths in logical pixels (`56.0..=640.0`).
    pub column_widths: Vec<f32>,
    /// Horizontal scroll offset in logical pixels (shared between header and `uniform_list` rows).
    pub horizontal_scroll_px: f32,
    /// Last known viewport width for horizontal scroll clamping.
    pub viewport_width_px: f32,
    /// Multi-column sort stack (`MAX_SORT_SPECS = 4`).
    pub sort_specs: Vec<SortSpec>,
    /// Whether sorting triggers server-side `ORDER BY` via `FetchPage` when multi-page.
    pub server_sort_enabled: bool,
    /// Filter bar state (`Quick Filter` or `Server WHERE`).
    pub filter: FilterState,
    /// Precomputed visual row indices (`Existing` filtered/sorted + `Inserted` appended).
    pub visible_rows: Vec<GridRowRef>,
    /// Cell selection & focus coordinates.
    pub selection: CellSelection,
    /// Buffered uncommitted `UPDATE` / `INSERT` / `DELETE` mutations.
    pub pending: PendingChanges,
    /// Active inline cell editor.
    pub inline_editor: Option<InlineCellEditor>,
    /// Right-hand Value Inspector drawer state.
    pub inspector: ValueInspectorState,
    /// Editable page number input state.
    pub page_input: TextInputState,
    /// Whether `page_input` holds keyboard focus.
    pub page_input_focused: bool,
    /// Guard banner shown when pagination/sort is blocked due to uncommitted changes.
    pub guard_warning: Option<String>,
    /// Transient info/success notice on the grid toolbar.
    pub status_notice: Option<String>,
    /// DML commit failure preserved alongside `pending` so edits are never lost.
    pub dml_error: Option<SqlErrorInfo>,
    /// Whether the `Preview SQL` panel is visible.
    pub preview_sql_open: bool,
    /// Whether the `PROD` execution confirmation bar is visible.
    pub prod_confirm_open: bool,
}

impl DataGridState {
    /// Builds a [`DataGridState`] from a [`ResultSetPage`] and precomputes `visible_rows`.
    #[must_use]
    pub fn from_page(page: ResultSetPage, engine: DbEngine, environment: EnvironmentTag) -> Self {
        let column_widths = compute_initial_column_widths(&page.columns, &page.rows);
        let is_multipage = page.has_more
            || page.page > 1
            || page
                .total_rows
                .is_some_and(|total| total > page.page_size as u64);
        let page_str = page.page.max(1).to_string();
        let mut state = Self {
            page,
            engine,
            environment,
            column_widths,
            horizontal_scroll_px: 0.0,
            viewport_width_px: 800.0,
            sort_specs: Vec::new(),
            server_sort_enabled: is_multipage,
            filter: FilterState::default(),
            visible_rows: Vec::new(),
            selection: CellSelection::default(),
            pending: PendingChanges::default(),
            inline_editor: None,
            inspector: ValueInspectorState::default(),
            page_input: TextInputState::new(page_str),
            page_input_focused: false,
            guard_warning: None,
            status_notice: None,
            dml_error: None,
            preview_sql_open: false,
            prod_confirm_open: false,
        };
        state.rebuild_view_indices();
        if !state.visible_rows.is_empty() && !state.page.columns.is_empty() {
            state.selection.select_cell(0, 0, false);
        }
        state
    }

    /// Updates the underlying page (e.g. after `FetchPage` pagination or server sort),
    /// preserving column widths when columns match and restoring sort/filter state.
    pub fn apply_new_page(&mut self, page: ResultSetPage) {
        let same_cols = self.page.columns.len() == page.columns.len()
            && self
                .page
                .columns
                .iter()
                .zip(&page.columns)
                .all(|(a, b)| a.name == b.name);
        let preserved_widths = same_cols.then(|| self.column_widths.clone());
        let preserved_sort = if same_cols {
            self.sort_specs.clone()
        } else {
            Vec::new()
        };
        let preserved_filter = self.filter.clone();
        let preserved_server_sort = self.server_sort_enabled;

        *self = Self::from_page(page, self.engine, self.environment);
        if let Some(widths) = preserved_widths {
            self.column_widths = widths;
        }
        self.sort_specs = preserved_sort;
        self.filter = preserved_filter;
        self.server_sort_enabled = preserved_server_sort;
        self.rebuild_view_indices();
    }

    /// Total horizontal width of all data columns (excluding the pinned `#` column).
    #[must_use]
    pub fn columns_total_width(&self) -> f32 {
        self.column_widths.iter().sum()
    }

    /// Maximum horizontal scroll offset in logical pixels.
    #[must_use]
    pub fn max_horizontal_scroll(&self) -> f32 {
        let data_viewport = (self.viewport_width_px - GRID_ROW_NUMBER_WIDTH_PX).max(120.0);
        (self.columns_total_width() - data_viewport).max(0.0)
    }

    /// Clamps and updates [`Self::horizontal_scroll_px`].
    pub fn scroll_horizontal_by(&mut self, delta_px: f32) {
        let max = self.max_horizontal_scroll();
        self.horizontal_scroll_px = (self.horizontal_scroll_px + delta_px).clamp(0.0, max);
    }

    /// Returns `true` when the result set fits on a single page (local sorting applies).
    #[must_use]
    pub fn is_single_page(&self) -> bool {
        !self.page.has_more
            && self.page.page <= 1
            && self
                .page
                .total_rows
                .is_none_or(|total| total <= self.page.page_size as u64)
    }

    /// Returns `true` when sorting should dispatch `DatabaseCommand::FetchPage` to the server.
    #[must_use]
    pub fn should_use_server_sort(&self) -> bool {
        self.server_sort_enabled && !self.is_single_page()
    }

    /// Returns `true` when the grid allows in-place editing.
    #[must_use]
    pub const fn is_editable(&self) -> bool {
        matches!(self.page.editability, Editability::Editable { .. })
    }

    /// Returns the read-only reason when editing is blocked.
    #[must_use]
    pub fn read_only_reason(&self) -> Option<&str> {
        match &self.page.editability {
            Editability::Editable { .. } => None,
            Editability::ReadOnly { reason } => Some(reason.as_str()),
        }
    }

    /// Returns the effective [`DbValue`] at `(row_ref, col_idx)`, reflecting pending edits.
    #[must_use]
    pub fn cell_value(&self, row_ref: GridRowRef, col_idx: usize) -> DbValue {
        match row_ref {
            GridRowRef::Existing(base_row) => {
                if let Some(edited) = self.pending.edits.get(&(base_row, col_idx)) {
                    return edited.clone();
                }
                self.page
                    .rows
                    .get(base_row)
                    .and_then(|r| r.get(col_idx))
                    .cloned()
                    .unwrap_or(DbValue::Null)
            }
            GridRowRef::Inserted(ins_idx) => self
                .pending
                .inserts
                .get(ins_idx)
                .and_then(|r| r.cells.get(col_idx))
                .and_then(Clone::clone)
                .unwrap_or(DbValue::Null),
        }
    }

    /// Returns `true` when `(row_ref, col_idx)` is an untouched `<DEFAULT>` cell in an inserted row.
    #[must_use]
    pub fn is_inserted_default(&self, row_ref: GridRowRef, col_idx: usize) -> bool {
        match row_ref {
            GridRowRef::Existing(_) => false,
            GridRowRef::Inserted(ins_idx) => self
                .pending
                .inserts
                .get(ins_idx)
                .and_then(|r| r.cells.get(col_idx))
                .is_some_and(Option::is_none),
        }
    }

    /// Recomputes `visible_rows` once on filter/sort/mutation change (`O(N log N)` worst case).
    ///
    /// Never called inside `uniform_list` paint closures so scrolling stays at 120 FPS.
    pub fn rebuild_view_indices(&mut self) {
        let mut indices = self.filter_existing_row_indices();

        if !self.sort_specs.is_empty() && !self.should_use_server_sort() {
            let specs = &self.sort_specs;
            let page_rows = &self.page.rows;
            let edits = &self.pending.edits;
            indices.sort_by(|&a, &b| compare_rows_by_specs(a, b, specs, page_rows, edits));
        }

        self.visible_rows.clear();
        self.visible_rows
            .reserve(indices.len() + self.pending.inserts.len());
        for idx in indices {
            self.visible_rows.push(GridRowRef::Existing(idx));
        }
        for ins_idx in 0..self.pending.inserts.len() {
            self.visible_rows.push(GridRowRef::Inserted(ins_idx));
        }

        // Clamp selection if view shrank.
        if self.visible_rows.is_empty() || self.page.columns.is_empty() {
            self.selection = CellSelection::default();
        } else if let Some((r, c)) = self.selection.focus {
            let clamped_r = r.min(self.visible_rows.len() - 1);
            let clamped_c = c.min(self.page.columns.len() - 1);
            self.selection.focus = Some((clamped_r, clamped_c));
            if let Some((ar, ac)) = self.selection.anchor {
                self.selection.anchor = Some((
                    ar.min(self.visible_rows.len() - 1),
                    ac.min(self.page.columns.len() - 1),
                ));
            }
        }
    }

    fn filter_existing_row_indices(&self) -> Vec<usize> {
        match self.filter.mode {
            FilterMode::ServerWhere => (0..self.page.rows.len()).collect(),
            FilterMode::Local => match self.filter.parse_local() {
                LocalFilterQuery::All => (0..self.page.rows.len()).collect(),
                LocalFilterQuery::ColumnSubstring { column, needle } => {
                    let target_cols: Vec<usize> = self
                        .page
                        .columns
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.name.eq_ignore_ascii_case(column))
                        .map(|(i, _)| i)
                        .collect();
                    let cols_to_check = if target_cols.is_empty() {
                        self.page
                            .columns
                            .iter()
                            .enumerate()
                            .filter(|(_, c)| contains_ascii_ignore_case(&c.name, column))
                            .map(|(i, _)| i)
                            .collect()
                    } else {
                        target_cols
                    };
                    (0..self.page.rows.len())
                        .filter(|&row_idx| {
                            if needle.is_empty() {
                                return true;
                            }
                            cols_to_check.iter().any(|&col_idx| {
                                let val = self.cell_value(GridRowRef::Existing(row_idx), col_idx);
                                contains_ascii_ignore_case(&val.display_compact(), needle)
                            })
                        })
                        .collect()
                }
                LocalFilterQuery::AnyColumnSubstring(needle) => (0..self.page.rows.len())
                    .filter(|&row_idx| {
                        (0..self.page.columns.len()).any(|col_idx| {
                            let val = self.cell_value(GridRowRef::Existing(row_idx), col_idx);
                            contains_ascii_ignore_case(&val.display_compact(), needle)
                        })
                    })
                    .collect(),
            },
        }
    }

    /// Updates local filter text and rebuilds `visible_rows` immediately.
    pub fn set_local_filter(&mut self, query: &str) {
        self.filter.input = TextInputState::new(query);
        self.rebuild_view_indices();
    }

    /// Cycles sort state on `col_idx` (`None -> Asc -> Desc -> None`).
    ///
    /// With `multi == true` (`Shift+Click`), adds or updates `col_idx` inside `sort_specs`
    /// (up to 4 columns). Returns `Ok(Some(cmd))` if server-side sorting needs `FetchPage`,
    /// `Ok(None)` if sorted locally, or `Err(guard_msg)` if blocked by pending changes.
    ///
    /// # Errors
    ///
    /// Returns a human-readable warning when server-side sort is blocked by uncommitted edits.
    pub fn toggle_sort(
        &mut self,
        query_id: u64,
        source_id: &DataSourceId,
        col_idx: usize,
        multi: bool,
    ) -> Result<Option<DatabaseCommand>, String> {
        let Some(col) = self.page.columns.get(col_idx) else {
            return Ok(None);
        };
        if self.should_use_server_sort() && !self.pending.is_empty() {
            let msg = format!(
                "You have {} uncommitted change(s). Submit or Revert before sorting on server.",
                self.pending.change_count()
            );
            self.guard_warning = Some(msg.clone());
            return Err(msg);
        }

        self.guard_warning = None;
        let col_name = col.name.clone();
        if multi {
            if let Some(pos) = self
                .sort_specs
                .iter()
                .position(|s| s.column_index == col_idx)
            {
                match self.sort_specs[pos].direction {
                    SortDirection::Asc => self.sort_specs[pos].direction = SortDirection::Desc,
                    SortDirection::Desc => {
                        self.sort_specs.remove(pos);
                    }
                }
            } else if self.sort_specs.len() < MAX_SORT_SPECS {
                self.sort_specs.push(SortSpec {
                    column_index: col_idx,
                    column_name: col_name,
                    direction: SortDirection::Asc,
                });
            }
        } else {
            let next_dir = match self
                .sort_specs
                .iter()
                .find(|s| s.column_index == col_idx)
                .map(|s| s.direction)
            {
                None => Some(SortDirection::Asc),
                Some(SortDirection::Asc) => Some(SortDirection::Desc),
                Some(SortDirection::Desc) => None,
            };
            self.sort_specs.clear();
            if let Some(direction) = next_dir {
                self.sort_specs.push(SortSpec {
                    column_index: col_idx,
                    column_name: col_name,
                    direction,
                });
            }
        }

        if self.should_use_server_sort() {
            return Ok(Some(DatabaseCommand::FetchPage {
                query_id,
                source_id: source_id.clone(),
                base_sql: self.page.source_sql.clone(),
                page: 1,
                page_size: self.page.page_size,
                sort: self.sort_specs.clone(),
                server_filter: self.filter.active_server_where.clone(),
            }));
        }

        self.rebuild_view_indices();
        Ok(None)
    }

    /// Sets column width clamped to `[GRID_COL_MIN_WIDTH_PX, GRID_COL_MAX_WIDTH_PX]`.
    pub fn set_column_width(&mut self, col_idx: usize, width_px: f32) {
        if let Some(slot) = self.column_widths.get_mut(col_idx)
            && width_px.is_finite()
        {
            *slot = width_px.clamp(GRID_COL_MIN_WIDTH_PX, GRID_COL_MAX_WIDTH_PX);
        }
    }

    /// Auto-fits `col_idx` width to fit the header and visible row values.
    #[allow(
        clippy::cast_precision_loss,
        reason = "character lengths are clamped to small column widths"
    )]
    pub fn auto_fit_column(&mut self, col_idx: usize) {
        let Some(col) = self.page.columns.get(col_idx) else {
            return;
        };
        let header_chars = col
            .name
            .chars()
            .count()
            .max(col.data_type.chars().count() + 4);
        let mut max_chars = header_chars;
        for &row_ref in self.visible_rows.iter().take(200) {
            let text = self.cell_value(row_ref, col_idx).display_compact();
            max_chars = max_chars.max(text.chars().count().min(64));
        }
        let width =
            (max_chars as f32 * 7.6 + 26.0).clamp(GRID_COL_MIN_WIDTH_PX, GRID_COL_MAX_WIDTH_PX);
        self.set_column_width(col_idx, width);
    }

    /// Validates and prepares a pagination request, blocking if uncommitted changes exist.
    ///
    /// # Errors
    ///
    /// Returns a warning message when uncommitted edits block page navigation.
    pub fn request_page_change(
        &mut self,
        query_id: u64,
        source_id: &DataSourceId,
        target_page: usize,
        target_page_size: usize,
    ) -> Result<DatabaseCommand, String> {
        if !self.pending.is_empty() {
            let msg = format!(
                "You have {} uncommitted change(s). Submit or Revert before changing page.",
                self.pending.change_count()
            );
            self.guard_warning = Some(msg.clone());
            return Err(msg);
        }
        self.guard_warning = None;
        let clamped_page = target_page.max(1);
        Ok(DatabaseCommand::FetchPage {
            query_id,
            source_id: source_id.clone(),
            base_sql: self.page.source_sql.clone(),
            page: clamped_page,
            page_size: target_page_size.max(1),
            sort: self.sort_specs.clone(),
            server_filter: self.filter.active_server_where.clone(),
        })
    }

    /// Submits a server-side `WHERE` filter expression, blocking if uncommitted changes exist.
    ///
    /// # Errors
    ///
    /// Returns a warning message when uncommitted edits block server filtering.
    pub fn submit_server_where(
        &mut self,
        query_id: u64,
        source_id: &DataSourceId,
        where_expr: Option<String>,
    ) -> Result<DatabaseCommand, String> {
        if !self.pending.is_empty() {
            let msg = format!(
                "You have {} uncommitted change(s). Submit or Revert before applying server WHERE.",
                self.pending.change_count()
            );
            self.guard_warning = Some(msg.clone());
            return Err(msg);
        }
        self.guard_warning = None;
        let normalized = where_expr.and_then(|s| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });
        self.filter.active_server_where.clone_from(&normalized);
        Ok(DatabaseCommand::FetchPage {
            query_id,
            source_id: source_id.clone(),
            base_sql: self.page.source_sql.clone(),
            page: 1,
            page_size: self.page.page_size,
            sort: self.sort_specs.clone(),
            server_filter: normalized,
        })
    }

    /// Opens the inline cell editor at `(vis_row, col_idx)` when the table is editable.
    ///
    /// # Errors
    ///
    /// Returns an explanation when the result set is read-only or the cell is `BLOB`.
    pub fn start_inline_edit(&mut self, vis_row: usize, col_idx: usize) -> Result<(), String> {
        if let Some(reason) = self.read_only_reason() {
            let msg = format!("Read-only: {reason}");
            self.status_notice = Some(msg.clone());
            return Err(msg);
        }
        let Some(&row_ref) = self.visible_rows.get(vis_row) else {
            return Err("Invalid row selection.".to_owned());
        };
        if self.pending.is_row_deleted(row_ref) {
            return Err("Cannot edit a row marked for deletion.".to_owned());
        }
        let val = self.cell_value(row_ref, col_idx);
        if matches!(val, DbValue::Bytes(_)) {
            return Err("Binary BLOB cells cannot be edited inline — use Inspector.".to_owned());
        }
        let initial = if self.is_inserted_default(row_ref, col_idx) || val.is_null() {
            String::new()
        } else {
            val.to_raw_text()
        };
        self.inline_editor = Some(InlineCellEditor {
            row_ref,
            col_idx,
            input: TextInputState::new(initial),
        });
        self.selection.select_cell(vis_row, col_idx, false);
        Ok(())
    }

    /// Commits the active inline cell edit into [`Self::pending`].
    ///
    /// # Errors
    ///
    /// Returns a validation error if JSON syntax is invalid for a `json`/`jsonb` column.
    pub fn commit_inline_edit(&mut self) -> Result<bool, String> {
        let Some(editor) = self.inline_editor.take() else {
            return Ok(false);
        };
        let col_type = self
            .page
            .columns
            .get(editor.col_idx)
            .map_or("", |c| c.data_type.as_str());
        let new_val = parse_edited_cell_text(editor.input.text(), col_type);
        if matches!(new_val, DbValue::Json(ref raw) if !is_valid_json(raw)) {
            let err = "Invalid JSON syntax in cell edit.".to_owned();
            self.status_notice = Some(err.clone());
            self.inline_editor = Some(editor);
            return Err(err);
        }
        self.apply_cell_edit(editor.row_ref, editor.col_idx, new_val)?;
        Ok(true)
    }

    /// Discards the active inline cell edit without mutating [`Self::pending`].
    pub fn cancel_inline_edit(&mut self) {
        self.inline_editor = None;
    }

    /// Writes `new_val` into `pending` for `(row_ref, col_idx)` (or clears dirty entry if back to original).
    ///
    /// # Errors
    ///
    /// Returns an error if the table is read-only or column metadata is missing.
    pub fn apply_cell_edit(
        &mut self,
        row_ref: GridRowRef,
        col_idx: usize,
        new_val: DbValue,
    ) -> Result<(), String> {
        if let Some(reason) = self.read_only_reason() {
            let msg = format!("Read-only: {reason}");
            self.status_notice = Some(msg.clone());
            return Err(msg);
        }
        if col_idx >= self.page.columns.len() {
            return Err("Column index out of bounds.".to_owned());
        }
        if new_val.is_null() && !self.page.columns[col_idx].nullable {
            let msg = format!("Column `{}` is NOT NULL.", self.page.columns[col_idx].name);
            self.status_notice = Some(msg.clone());
            return Err(msg);
        }
        self.dml_error = None;
        self.guard_warning = None;
        match row_ref {
            GridRowRef::Existing(base_row) => {
                let original = self
                    .page
                    .rows
                    .get(base_row)
                    .and_then(|r| r.get(col_idx))
                    .unwrap_or(&DbValue::Null);
                if &new_val == original {
                    self.pending.edits.remove(&(base_row, col_idx));
                } else {
                    self.pending.edits.insert((base_row, col_idx), new_val);
                }
            }
            GridRowRef::Inserted(ins_idx) => {
                if let Some(ins) = self.pending.inserts.get_mut(ins_idx)
                    && let Some(slot) = ins.cells.get_mut(col_idx)
                {
                    *slot = Some(new_val);
                }
            }
        }
        Ok(())
    }

    /// Sets the cell at `(vis_row, col_idx)` to `NULL` if nullable and editable.
    ///
    /// # Errors
    ///
    /// Returns an error if the table is read-only or the column is `NOT NULL`.
    pub fn set_cell_null(&mut self, vis_row: usize, col_idx: usize) -> Result<(), String> {
        let Some(&row_ref) = self.visible_rows.get(vis_row) else {
            return Err("No row selected.".to_owned());
        };
        self.apply_cell_edit(row_ref, col_idx, DbValue::Null)
    }

    /// Reverts a single cell's uncommitted edit back to its original value (or `<DEFAULT>`).
    pub fn revert_cell(&mut self, vis_row: usize, col_idx: usize) {
        let Some(&row_ref) = self.visible_rows.get(vis_row) else {
            return;
        };
        match row_ref {
            GridRowRef::Existing(base_row) => {
                self.pending.edits.remove(&(base_row, col_idx));
            }
            GridRowRef::Inserted(ins_idx) => {
                if let Some(ins) = self.pending.inserts.get_mut(ins_idx)
                    && let Some(slot) = ins.cells.get_mut(col_idx)
                {
                    *slot = None;
                }
            }
        }
    }

    /// Appends a new blank `INSERT` draft row at the bottom of the grid.
    ///
    /// # Errors
    ///
    /// Returns an error when the result set is read-only.
    pub fn add_inserted_row(&mut self) -> Result<usize, String> {
        if let Some(reason) = self.read_only_reason() {
            let msg = format!("Read-only: {reason}");
            self.status_notice = Some(msg.clone());
            return Err(msg);
        }
        self.pending.next_insert_id += 1;
        let id = self.pending.next_insert_id;
        let col_count = self.page.columns.len();
        self.pending.inserts.push(InsertedRow {
            id,
            cells: vec![None; col_count],
        });
        self.rebuild_view_indices();
        let vis_row = self.visible_rows.len().saturating_sub(1);
        if col_count > 0 {
            self.selection.select_cell(vis_row, 0, false);
        }
        Ok(vis_row)
    }

    /// Marks selected existing rows for `DELETE`, or removes selected uncommitted inserted rows.
    ///
    /// # Errors
    ///
    /// Returns an error when the result set is read-only.
    pub fn delete_selected_rows(&mut self) -> Result<(), String> {
        if let Some(reason) = self.read_only_reason() {
            let msg = format!("Read-only: {reason}");
            self.status_notice = Some(msg.clone());
            return Err(msg);
        }
        let selected_vis = self.selection.selected_visual_rows();
        if selected_vis.is_empty() {
            return Ok(());
        }
        let mut inserts_to_remove = Vec::new();
        for vis_row in selected_vis {
            let Some(&row_ref) = self.visible_rows.get(vis_row) else {
                continue;
            };
            match row_ref {
                GridRowRef::Existing(base_row) => {
                    if self.pending.deletes.contains(&base_row) {
                        self.pending.deletes.remove(&base_row);
                    } else {
                        self.pending.deletes.insert(base_row);
                    }
                }
                GridRowRef::Inserted(ins_idx) => inserts_to_remove.push(ins_idx),
            }
        }
        inserts_to_remove.sort_unstable();
        inserts_to_remove.dedup();
        for ins_idx in inserts_to_remove.into_iter().rev() {
            if ins_idx < self.pending.inserts.len() {
                self.pending.inserts.remove(ins_idx);
            }
        }
        self.rebuild_view_indices();
        Ok(())
    }

    /// Discards all pending edits, inserts, and deletes.
    pub fn revert_all(&mut self) {
        self.pending = PendingChanges::default();
        self.inline_editor = None;
        self.guard_warning = None;
        self.dml_error = None;
        self.preview_sql_open = false;
        self.prod_confirm_open = false;
        self.rebuild_view_indices();
        self.status_notice = Some("Reverted all uncommitted changes.".to_owned());
    }

    /// Generates parameterized DML statements (`UPDATE` / `INSERT` / `DELETE`) from [`Self::pending`].
    ///
    /// # Errors
    ///
    /// Returns [`EditBlockedReason`] when the table is read-only, no changes exist, or a PK column is missing.
    pub fn build_dml_batch(&self) -> Result<Vec<ParameterizedStatement>, EditBlockedReason> {
        build_dml_batch(
            &self.page.editability,
            self.engine,
            &self.page.columns,
            &self.page.rows,
            &self.pending,
        )
    }

    /// Applies committed [`Self::pending`] changes into [`Self::page`] upon `DmlBatchFinished(Ok)`.
    pub fn commit_pending_changes(&mut self, summary: &str) {
        for (&(row_idx, col_idx), new_val) in &self.pending.edits {
            if let Some(row) = self.page.rows.get_mut(row_idx)
                && let Some(cell) = row.get_mut(col_idx)
            {
                *cell = new_val.clone();
            }
        }
        for ins in &self.pending.inserts {
            let row: Vec<DbValue> = ins
                .cells
                .iter()
                .map(|c| c.clone().unwrap_or(DbValue::Null))
                .collect();
            self.page.rows.push(row);
            if let Some(total) = self.page.total_rows.as_mut() {
                *total = total.saturating_add(1);
            }
        }
        let deletes: Vec<usize> = self.pending.deletes.iter().copied().collect();
        for row_idx in deletes.into_iter().rev() {
            if row_idx < self.page.rows.len() {
                self.page.rows.remove(row_idx);
                if let Some(total) = self.page.total_rows.as_mut() {
                    *total = total.saturating_sub(1);
                }
            }
        }
        self.pending = PendingChanges::default();
        self.inline_editor = None;
        self.guard_warning = None;
        self.dml_error = None;
        self.preview_sql_open = false;
        self.prod_confirm_open = false;
        self.status_notice = Some(summary.to_owned());
        self.rebuild_view_indices();
    }

    /// Builds the clipboard copy payload for the active selection (single cell raw text, or TSV).
    #[must_use]
    pub fn copy_selection_text(&self) -> Option<String> {
        let ((r0, c0), (r1, c1)) = self.selection.selected_rect()?;
        if r0 == r1 && c0 == c1 {
            let row_ref = *self.visible_rows.get(r0)?;
            return Some(self.cell_value(row_ref, c0).to_raw_text());
        }
        let mut out = String::new();
        for vis_row in r0..=r1 {
            if vis_row > r0 {
                out.push('\n');
            }
            let Some(&row_ref) = self.visible_rows.get(vis_row) else {
                continue;
            };
            for col_idx in c0..=c1 {
                if col_idx > c0 {
                    out.push('\t');
                }
                let val = self.cell_value(row_ref, col_idx);
                if !val.is_null() {
                    let text = val.to_raw_text();
                    for ch in text.chars() {
                        match ch {
                            '\t' => out.push_str("\\t"),
                            '\n' => out.push_str("\\n"),
                            '\r' => out.push_str("\\r"),
                            _ => out.push(ch),
                        }
                    }
                }
            }
        }
        Some(out)
    }

    /// Collects columns and materialized rows for the requested [`ExportScope`].
    #[must_use]
    pub fn export_scope_rows(
        &self,
        scope: ExportScope,
    ) -> (Vec<GridColumnMeta>, Vec<Vec<DbValue>>) {
        let cols = self.page.columns.clone();
        let row_refs: Vec<GridRowRef> = match scope {
            ExportScope::CurrentPage => (0..self.page.rows.len())
                .map(GridRowRef::Existing)
                .chain((0..self.pending.inserts.len()).map(GridRowRef::Inserted))
                .collect(),
            ExportScope::FilteredRows => self.visible_rows.clone(),
            ExportScope::SelectedRows => {
                let selected = self.selection.selected_visual_rows();
                if selected.is_empty() {
                    Vec::new()
                } else {
                    selected
                        .into_iter()
                        .filter_map(|vr| self.visible_rows.get(vr).copied())
                        .collect()
                }
            }
        };
        let rows = row_refs
            .into_iter()
            .map(|row_ref| {
                (0..cols.len())
                    .map(|c| self.cell_value(row_ref, c))
                    .collect()
            })
            .collect();
        (cols, rows)
    }

    /// Opens the Value Inspector for the currently focused cell.
    pub fn inspect_focused_cell(&mut self) {
        let Some((vis_row, col_idx)) = self.selection.focus else {
            return;
        };
        self.inspect_cell(vis_row, col_idx);
    }

    /// Opens the Value Inspector for `(vis_row, col_idx)`.
    pub fn inspect_cell(&mut self, vis_row: usize, col_idx: usize) {
        let Some(&row_ref) = self.visible_rows.get(vis_row) else {
            return;
        };
        let Some(col) = self.page.columns.get(col_idx) else {
            return;
        };
        let val = self.cell_value(row_ref, col_idx);
        let display_num = match row_ref {
            GridRowRef::Existing(r) => r + 1,
            GridRowRef::Inserted(i) => self.page.rows.len() + i + 1,
        };
        let editable = self.is_editable() && !self.pending.is_row_deleted(row_ref);
        self.inspector
            .open_for_cell(row_ref, col_idx, display_num, col, &val, editable);
    }

    /// Applies the Value Inspector's edited text back into [`Self::pending`].
    ///
    /// # Errors
    ///
    /// Returns a validation error if the edited text is invalid (for example invalid JSON).
    pub fn apply_inspector_to_cell(&mut self) -> Result<(), String> {
        let Some((row_ref, col_idx)) = self.inspector.target else {
            return Err("No inspected cell selected.".to_owned());
        };
        let data_type = self
            .page
            .columns
            .get(col_idx)
            .map_or("", |c| c.data_type.as_str())
            .to_owned();
        let new_val = self.inspector.validate_for_apply(&data_type)?;
        self.apply_cell_edit(row_ref, col_idx, new_val)?;
        self.inspector.is_null = false;
        self.status_notice = Some("Applied inspector edit to pending changes.".to_owned());
        Ok(())
    }

    /// Formats the row count indicator (`Showing 1–100 of 48,210 rows`).
    #[must_use]
    pub fn row_count_summary(&self) -> String {
        let count = self.page.rows.len();
        let start = if count == 0 {
            0
        } else {
            (self.page.page.saturating_sub(1)) * self.page.page_size + 1
        };
        let end = if count == 0 { 0 } else { start + count - 1 };
        let base = match (self.page.total_rows, self.page.total_is_estimate) {
            (Some(total), true) => format!(
                "Showing {start}–{end} of ~{} rows",
                format_count_with_commas(total)
            ),
            (Some(total), false) => format!(
                "Showing {start}–{end} of {} rows",
                format_count_with_commas(total)
            ),
            (None, _) if self.page.has_more => {
                format!(
                    "Showing {start}–{end} ({}+ rows)",
                    format_count_with_commas(end as u64)
                )
            }
            (None, _) => format!("Showing {start}–{end} rows"),
        };
        if self.visible_rows.len() == self.page.rows.len() + self.pending.inserts.len() {
            base
        } else {
            format!(
                "{base} · Matched {} / {} rows",
                self.visible_rows.len(),
                self.page.rows.len() + self.pending.inserts.len()
            )
        }
    }

    /// Total page count when `total_rows` is known.
    #[must_use]
    pub fn total_pages(&self) -> Option<usize> {
        let total = self.page.total_rows?;
        let ps = self.page.page_size.max(1) as u64;
        let pages = total.div_ceil(ps).max(1);
        usize::try_from(pages).ok()
    }
}

fn compare_rows_by_specs(
    a: usize,
    b: usize,
    specs: &[SortSpec],
    page_rows: &[Vec<DbValue>],
    edits: &BTreeMap<(usize, usize), DbValue>,
) -> Ordering {
    for spec in specs {
        let va = edits
            .get(&(a, spec.column_index))
            .or_else(|| page_rows.get(a).and_then(|r| r.get(spec.column_index)))
            .unwrap_or(&DbValue::Null);
        let vb = edits
            .get(&(b, spec.column_index))
            .or_else(|| page_rows.get(b).and_then(|r| r.get(spec.column_index)))
            .unwrap_or(&DbValue::Null);

        // Enforce `NULLS LAST` consistently across Asc and Desc.
        let ord = match (va.is_null(), vb.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                let c = va.cmp_sort(vb);
                match spec.direction {
                    SortDirection::Asc => c,
                    SortDirection::Desc => c.reverse(),
                }
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.cmp(&b)
}

/// Builds parameterized DML statements (`UPDATE`, `INSERT`, `DELETE`) with zero SQL interpolation.
///
/// # Errors
///
/// Returns [`EditBlockedReason`] when editing is disabled, no changes exist, or a PK column is missing.
pub fn build_dml_batch(
    editability: &Editability,
    engine: DbEngine,
    columns: &[GridColumnMeta],
    rows: &[Vec<DbValue>],
    pending: &PendingChanges,
) -> Result<Vec<ParameterizedStatement>, EditBlockedReason> {
    let target = match editability {
        Editability::Editable { target_table } => target_table,
        Editability::ReadOnly { reason } => {
            return Err(EditBlockedReason::ReadOnly(reason.clone()));
        }
    };
    if pending.is_empty() {
        return Err(EditBlockedReason::NoPendingChanges);
    }

    let mut pk_indices = Vec::with_capacity(target.pk_columns.len());
    for pk_name in &target.pk_columns {
        let idx = columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(pk_name))
            .ok_or_else(|| EditBlockedReason::MissingPrimaryKeyColumn(pk_name.clone()))?;
        pk_indices.push((idx, columns[idx].name.as_str()));
    }
    let qualified_table = engine.quote_qualified(target.schema.as_deref(), &target.table);
    let mut statements = Vec::new();
    append_update_statements(
        engine,
        &qualified_table,
        columns,
        rows,
        pending,
        &pk_indices,
        &mut statements,
    );
    append_insert_statements(engine, &qualified_table, columns, pending, &mut statements);
    append_delete_statements(
        engine,
        &qualified_table,
        rows,
        pending,
        &pk_indices,
        &mut statements,
    );
    Ok(statements)
}

fn append_update_statements(
    engine: DbEngine,
    qualified_table: &str,
    columns: &[GridColumnMeta],
    rows: &[Vec<DbValue>],
    pending: &PendingChanges,
    pk_indices: &[(usize, &str)],
    statements: &mut Vec<ParameterizedStatement>,
) {
    let mut edits_by_row: BTreeMap<usize, Vec<(usize, &DbValue)>> = BTreeMap::new();
    for (&(row_idx, col_idx), new_val) in &pending.edits {
        if !pending.deletes.contains(&row_idx) {
            edits_by_row
                .entry(row_idx)
                .or_default()
                .push((col_idx, new_val));
        }
    }

    for (row_idx, col_edits) in edits_by_row {
        let Some(orig_row) = rows.get(row_idx) else {
            continue;
        };
        let mut params = Vec::new();
        let mut set_clauses = Vec::with_capacity(col_edits.len());
        for (col_idx, new_val) in col_edits {
            let Some(col) = columns.get(col_idx) else {
                continue;
            };
            let quoted_col = engine.quote_ident(&col.name);
            if new_val.is_null() {
                set_clauses.push(format!("{quoted_col} = NULL"));
            } else {
                params.push(SqlParam::from(new_val));
                let ph = engine.placeholder(params.len());
                set_clauses.push(format!("{quoted_col} = {ph}"));
            }
        }
        if set_clauses.is_empty() {
            continue;
        }
        let where_sql = build_pk_where_clause(engine, pk_indices, orig_row, &mut params);
        let sql = format!(
            "UPDATE {qualified_table} SET {} WHERE {where_sql};",
            set_clauses.join(", ")
        );
        statements.push(ParameterizedStatement {
            kind: DmlKind::Update,
            sql,
            params,
        });
    }
}

fn append_insert_statements(
    engine: DbEngine,
    qualified_table: &str,
    columns: &[GridColumnMeta],
    pending: &PendingChanges,
    statements: &mut Vec<ParameterizedStatement>,
) {
    for ins in &pending.inserts {
        let mut cols_sql = Vec::new();
        let mut vals_sql = Vec::new();
        let mut params = Vec::new();
        for (col_idx, cell_opt) in ins.cells.iter().enumerate() {
            let Some(val) = cell_opt else {
                continue;
            };
            let Some(col) = columns.get(col_idx) else {
                continue;
            };
            cols_sql.push(engine.quote_ident(&col.name));
            if val.is_null() {
                vals_sql.push("NULL".to_owned());
            } else {
                params.push(SqlParam::from(val));
                vals_sql.push(engine.placeholder(params.len()));
            }
        }
        let sql = if cols_sql.is_empty() {
            match engine {
                DbEngine::PostgreSql | DbEngine::Sqlite | DbEngine::MongoDb | DbEngine::Redis => {
                    format!("INSERT INTO {qualified_table} DEFAULT VALUES;")
                }
                DbEngine::MySql | DbEngine::MariaDb => {
                    format!("INSERT INTO {qualified_table} () VALUES ();")
                }
            }
        } else {
            format!(
                "INSERT INTO {qualified_table} ({}) VALUES ({});",
                cols_sql.join(", "),
                vals_sql.join(", ")
            )
        };
        statements.push(ParameterizedStatement {
            kind: DmlKind::Insert,
            sql,
            params,
        });
    }
}

fn append_delete_statements(
    engine: DbEngine,
    qualified_table: &str,
    rows: &[Vec<DbValue>],
    pending: &PendingChanges,
    pk_indices: &[(usize, &str)],
    statements: &mut Vec<ParameterizedStatement>,
) {
    for &row_idx in &pending.deletes {
        let Some(orig_row) = rows.get(row_idx) else {
            continue;
        };
        let mut params = Vec::new();
        let where_sql = build_pk_where_clause(engine, pk_indices, orig_row, &mut params);
        let sql = format!("DELETE FROM {qualified_table} WHERE {where_sql};");
        statements.push(ParameterizedStatement {
            kind: DmlKind::Delete,
            sql,
            params,
        });
    }
}

fn build_pk_where_clause(
    engine: DbEngine,
    pk_indices: &[(usize, &str)],
    orig_row: &[DbValue],
    params: &mut Vec<SqlParam>,
) -> String {
    let mut parts = Vec::with_capacity(pk_indices.len());
    for &(col_idx, col_name) in pk_indices {
        let quoted = engine.quote_ident(col_name);
        let val = orig_row.get(col_idx).unwrap_or(&DbValue::Null);
        if val.is_null() {
            parts.push(format!("{quoted} IS NULL"));
        } else {
            params.push(SqlParam::from(val));
            let ph = engine.placeholder(params.len());
            parts.push(format!("{quoted} = {ph}"));
        }
    }
    parts.join(" AND ")
}

/// Formats parameterized DML statements and their bound parameters for `Preview SQL`.
#[must_use]
pub fn format_preview_sql(statements: &[ParameterizedStatement], engine: DbEngine) -> String {
    if statements.is_empty() {
        return "-- No DML statements generated.".to_owned();
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "-- {} statement(s) ({}):",
        statements.len(),
        engine.display_name()
    );
    for (idx, stmt) in statements.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let _ = writeln!(out, "{}", stmt.sql);
        if !stmt.params.is_empty() {
            let formatted_params: Vec<String> = stmt
                .params
                .iter()
                .enumerate()
                .map(|(p_idx, p)| {
                    format!("{} = {}", engine.placeholder(p_idx + 1), p.format_preview())
                })
                .collect();
            let _ = writeln!(out, "-- params: [{}]", formatted_params.join(", "));
        }
    }
    out
}

/// One source line inside [`SqlErrorSnippet`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlSnippetLine {
    /// 1-based line number in the query.
    pub line_number: usize,
    /// Line text without trailing `\n`/`\r`.
    pub text: String,
    /// Whether this line contains the reported SQL error.
    pub is_error_line: bool,
    /// Zero-based character offset for the `^^^^` column marker on `is_error_line`.
    pub caret_col_offset: Option<usize>,
}

/// Extracted context lines around a failing SQL statement (`FR-10`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlErrorSnippet {
    /// Resolved 1-based error line.
    pub resolved_line: Option<usize>,
    /// Resolved 1-based error column.
    pub resolved_column: Option<usize>,
    /// Context snippet lines (`±context_lines` around the error line).
    pub lines: Vec<SqlSnippetLine>,
}

/// Wrapper state for SQL error presentation in a result tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlErrorState {
    /// Structured error info returned by the database driver.
    pub info: SqlErrorInfo,
    /// Pre-sliced SQL context snippet around the failing line.
    pub snippet: SqlErrorSnippet,
}

impl SqlErrorState {
    /// Builds [`SqlErrorState`] and extracts the `±3` line snippet around the error.
    #[must_use]
    pub fn new(info: SqlErrorInfo) -> Self {
        let snippet = extract_error_snippet(
            &info.source_sql,
            info.line,
            info.column,
            info.position_char,
            3,
        );
        Self { info, snippet }
    }
}

/// Extracts `±context_lines` around the failing SQL line and computes the `^^^^` caret offset.
#[must_use]
pub fn extract_error_snippet(
    sql: &str,
    line: Option<usize>,
    column: Option<usize>,
    position_char: Option<usize>,
    context_lines: usize,
) -> SqlErrorSnippet {
    if sql.trim().is_empty() {
        return SqlErrorSnippet {
            resolved_line: line,
            resolved_column: column,
            lines: Vec::new(),
        };
    }

    let (resolved_line, resolved_column) = match (line, column, position_char) {
        (Some(l), Some(c), _) => (Some(l.max(1)), Some(c.max(1))),
        (l, c, Some(pos)) => {
            let (dl, dc) = line_col_from_char_pos(sql, pos);
            (Some(l.unwrap_or(dl).max(1)), Some(c.unwrap_or(dc).max(1)))
        }
        (Some(l), None, None) => (Some(l.max(1)), None),
        (None, c, None) => (None, c),
    };

    let all_lines: Vec<&str> = sql.lines().collect();
    if all_lines.is_empty() {
        return SqlErrorSnippet {
            resolved_line,
            resolved_column,
            lines: Vec::new(),
        };
    }

    let (start_idx, end_idx) = if let Some(err_line) = resolved_line {
        let zero_idx = err_line.saturating_sub(1).min(all_lines.len() - 1);
        let start = zero_idx.saturating_sub(context_lines);
        let end = (zero_idx + context_lines).min(all_lines.len() - 1);
        (start, end)
    } else {
        (0, (all_lines.len() - 1).min(context_lines * 2))
    };

    let mut snippet_lines = Vec::with_capacity(end_idx - start_idx + 1);
    for (idx, &text) in all_lines
        .iter()
        .enumerate()
        .take(end_idx + 1)
        .skip(start_idx)
    {
        let line_no = idx + 1;
        let is_err = resolved_line == Some(line_no);
        let caret_col_offset = if is_err {
            resolved_column.map(|col| col.saturating_sub(1).min(text.chars().count()))
        } else {
            None
        };
        snippet_lines.push(SqlSnippetLine {
            line_number: line_no,
            text: text.to_owned(),
            is_error_line: is_err,
            caret_col_offset,
        });
    }

    SqlErrorSnippet {
        resolved_line,
        resolved_column,
        lines: snippet_lines,
    }
}

/// Execution outcome held inside a [`ResultTabState`].
#[derive(Debug, Clone, PartialEq)]
pub enum QueryOutcome {
    /// Query is running asynchronously on the host.
    Loading {
        /// Epoch / start timestamp in milliseconds.
        started_at_ms: u64,
        /// Whether [`DatabaseCommand::CancelQuery`] can be dispatched.
        cancellable: bool,
    },
    /// Query returned a tabular result set.
    Rows(Box<DataGridState>),
    /// Non-row DML/DDL statement succeeded.
    StatementOk {
        /// Number of affected rows.
        affected_rows: u64,
        /// Execution duration in milliseconds.
        execution_ms: u64,
        /// Driver/server status message.
        message: String,
    },
    /// Query was cancelled before completion.
    Cancelled {
        /// Elapsed milliseconds before cancellation completed.
        execution_ms: u64,
    },
    /// Query failed with structured SQL diagnostics.
    Error(SqlErrorState),
}

/// Single result tab inside the `Database Results` bottom panel (`FR-1`).
#[derive(Debug, Clone, PartialEq)]
pub struct ResultTabState {
    /// Unique query execution correlation ID.
    pub query_id: u64,
    /// Optional originating Query Console tab (`KOVA-068`).
    pub console_id: Option<QueryConsoleId>,
    /// Owning worktree identifier for per-worktree isolation (`KOVA-109`).
    pub worktree_id: Option<WorktreeId>,
    /// Tab title (e.g. `public.orders` or `Query #1`).
    pub title: String,
    /// Pinned tabs are never overwritten by subsequent queries.
    pub pinned: bool,
    /// Owning data source ID.
    pub source_id: DataSourceId,
    /// Human-readable data source name for badge display.
    pub source_name: String,
    /// Database engine dialect.
    pub engine: DbEngine,
    /// Environment safety tag.
    pub environment: EnvironmentTag,
    /// Query SQL text.
    pub sql: String,
    /// Optional editable table metadata.
    pub editable_target: Option<EditableTableRef>,
    /// `true` when this tab holds an `EXPLAIN` query plan (`KOVA-109`).
    pub is_explain: bool,
    /// Current query outcome.
    pub outcome: QueryOutcome,
}

/// Multi-tab headless controller for the `Database Results` panel.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DatabaseResultsModel {
    /// Ordered result tabs.
    pub tabs: Vec<ResultTabState>,
    /// Active tab's `query_id`.
    pub active_tab_id: Option<u64>,
    next_batch_id: u64,
    next_synthetic_query_id: u64,
}

impl DatabaseResultsModel {
    /// Creates an empty [`DatabaseResultsModel`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            tabs: Vec::new(),
            active_tab_id: None,
            next_batch_id: 1,
            next_synthetic_query_id: 10_000,
        }
    }

    /// Allocates a monotonically increasing DML batch identifier.
    pub fn next_batch_id(&mut self) -> u64 {
        let id = self.next_batch_id;
        self.next_batch_id += 1;
        id
    }

    /// Allocates a synthetic local query ID (used for optimistic loading before host echo).
    pub fn alloc_local_query_id(&mut self) -> u64 {
        let id = self.next_synthetic_query_id;
        self.next_synthetic_query_id += 1;
        id
    }

    /// Marks an optimistic loading tab when `JumpToData` is dispatched before host reply,
    /// returning `(query_id, title)` so the shell can host the table in a center editor tab.
    pub fn begin_jump_to_data_loading(
        &mut self,
        source_id: DataSourceId,
        schema: Option<&str>,
        table: &str,
    ) -> (u64, String) {
        let query_id = self.alloc_local_query_id();
        let title = match schema.filter(|s| !s.is_empty()) {
            Some(s) => format!("{s}.{table}"),
            None => table.to_owned(),
        };
        let source_name = source_id.0.clone();
        self.upsert_started_tab(ResultTabState {
            query_id,
            console_id: None,
            worktree_id: None,
            title: title.clone(),
            pinned: true,
            source_id,
            source_name,
            engine: DbEngine::PostgreSql,
            environment: EnvironmentTag::None,
            sql: format!("SELECT * FROM {table}"),
            editable_target: None,
            is_explain: false,
            outcome: QueryOutcome::Loading {
                started_at_ms: 0,
                cancellable: false,
            },
        });
        (query_id, title)
    }

    /// Returns `true` when this results model already tracks `query_id`.
    #[must_use]
    pub fn has_tab(&self, query_id: u64) -> bool {
        self.tabs.iter().any(|t| t.query_id == query_id)
    }

    /// Applies an asynchronous [`DatabaseEvent`] from the host.
    pub fn apply_event(&mut self, event: DatabaseEvent) {
        match event {
            DatabaseEvent::QueryStarted {
                query_id,
                console_id,
                worktree_id,
                tab_title,
                source_id,
                source_name,
                engine,
                environment,
                sql,
                editable_target,
                is_explain,
            } => {
                let effective_explain = is_explain || kova_tools::db::is_explain_sql(&sql);
                self.upsert_started_tab(ResultTabState {
                    query_id,
                    console_id,
                    worktree_id,
                    title: tab_title,
                    pinned: false,
                    source_id,
                    source_name,
                    engine,
                    environment,
                    sql,
                    editable_target,
                    is_explain: effective_explain,
                    outcome: QueryOutcome::Loading {
                        started_at_ms: 0,
                        cancellable: true,
                    },
                });
            }
            DatabaseEvent::QuerySucceeded { query_id, page } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.query_id == query_id) {
                    if let QueryOutcome::Rows(grid) = &mut tab.outcome {
                        grid.apply_new_page(page);
                    } else {
                        let grid = DataGridState::from_page(page, tab.engine, tab.environment);
                        tab.outcome = QueryOutcome::Rows(Box::new(grid));
                    }
                    self.active_tab_id = Some(query_id);
                }
            }
            DatabaseEvent::StatementExecuted {
                query_id,
                affected_rows,
                execution_ms,
                message,
            } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.query_id == query_id) {
                    tab.outcome = QueryOutcome::StatementOk {
                        affected_rows,
                        execution_ms,
                        message,
                    };
                    self.active_tab_id = Some(query_id);
                }
            }
            DatabaseEvent::QueryFailed {
                query_id,
                console_id,
                error,
            } => self.apply_query_failed(query_id, console_id, error),
            DatabaseEvent::QueryCancelled {
                query_id,
                execution_ms,
            } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.query_id == query_id) {
                    tab.outcome = QueryOutcome::Cancelled { execution_ms };
                }
            }
            DatabaseEvent::DmlBatchFinished {
                batch_id: _,
                query_id,
                outcome,
            } => self.apply_dml_batch_finished(query_id, outcome),
            DatabaseEvent::DataSourcesLoaded(_)
            | DatabaseEvent::ConnectionStatusChanged { .. }
            | DatabaseEvent::SchemasLoaded { .. }
            | DatabaseEvent::SchemaObjectsLoaded { .. }
            | DatabaseEvent::TableColumnsLoaded { .. }
            | DatabaseEvent::TestConnectionResult { .. }
            | DatabaseEvent::OpenQueryConsoleRequested { .. }
            | DatabaseEvent::TransactionStateChanged { .. }
            | DatabaseEvent::DdlGenerated { .. }
            | DatabaseEvent::DdlAgentReady { .. }
            | DatabaseEvent::DdlSentToAgentResult { .. } => {}
        }
    }

    fn apply_query_failed(
        &mut self,
        query_id: u64,
        console_id: Option<QueryConsoleId>,
        error: SqlErrorInfo,
    ) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.query_id == query_id) {
            if tab.console_id.is_none() {
                tab.console_id = console_id;
            }
            tab.outcome = QueryOutcome::Error(SqlErrorState::new(error));
            self.active_tab_id = Some(query_id);
        } else {
            let is_explain = kova_tools::db::is_explain_sql(&error.source_sql);
            self.upsert_started_tab(ResultTabState {
                query_id,
                console_id,
                worktree_id: None,
                title: format!("Query #{query_id}"),
                pinned: false,
                source_id: DataSourceId(String::new()),
                source_name: String::new(),
                engine: DbEngine::PostgreSql,
                environment: EnvironmentTag::None,
                sql: error.source_sql.clone(),
                editable_target: None,
                is_explain,
                outcome: QueryOutcome::Error(SqlErrorState::new(error)),
            });
        }
    }

    fn apply_dml_batch_finished(
        &mut self,
        query_id: u64,
        outcome: Result<crate::database::DmlCommitSuccess, SqlErrorInfo>,
    ) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.query_id == query_id)
            && let QueryOutcome::Rows(grid) = &mut tab.outcome
        {
            match outcome {
                Ok(success) => {
                    let summary = format!(
                        "✓ {} ({})",
                        success.message,
                        format_duration_ms(success.execution_ms)
                    );
                    grid.commit_pending_changes(&summary);
                }
                Err(err) => {
                    // Keep PendingChanges intact so user never loses edits on constraint error!
                    grid.dml_error = Some(err);
                    grid.prod_confirm_open = false;
                }
            }
        }
    }

    fn upsert_started_tab(&mut self, tab: ResultTabState) {
        let new_id = tab.query_id;
        if let Some(existing) = self.tabs.iter_mut().find(|t| t.query_id == new_id) {
            let pinned = existing.pinned;
            *existing = tab;
            existing.pinned = pinned;
            self.active_tab_id = Some(new_id);
            return;
        }
        // Match an existing standalone table tab (`JumpToData`) for the same `(source_id, title)`
        // so host `QueryStarted` replaces the synthetic loading slot without clobbering other tables.
        if tab.console_id.is_none()
            && let Some(existing) = self.tabs.iter_mut().find(|t| {
                t.console_id.is_none() && t.source_id == tab.source_id && t.title == tab.title
            })
        {
            let pinned = existing.pinned;
            *existing = tab;
            existing.pinned = pinned;
            self.active_tab_id = Some(new_id);
            return;
        }
        // Reuse the active tab if unpinned (otherwise the first unpinned non-synthetic tab).
        if let Some(active_id) = self.active_tab_id
            && let Some(pos) = self
                .tabs
                .iter()
                .position(|t| t.query_id == active_id && !t.pinned)
        {
            self.tabs[pos] = tab;
            self.active_tab_id = Some(new_id);
            return;
        }
        if let Some(pos) = self.tabs.iter().position(|t| !t.pinned) {
            self.tabs[pos] = tab;
            self.active_tab_id = Some(new_id);
            return;
        }
        self.tabs.push(tab);
        self.active_tab_id = Some(new_id);
    }

    /// Looks up a result tab by `query_id`.
    #[must_use]
    pub fn tab(&self, query_id: u64) -> Option<&ResultTabState> {
        self.tabs.iter().find(|t| t.query_id == query_id)
    }

    /// Returns the [`DataGridState`] for `query_id` if that tab holds row data.
    #[must_use]
    pub fn grid_for(&self, query_id: u64) -> Option<&DataGridState> {
        match &self.tab(query_id)?.outcome {
            QueryOutcome::Rows(grid) => Some(grid),
            _ => None,
        }
    }

    /// Returns the currently selected result tab.
    #[must_use]
    pub fn active_tab(&self) -> Option<&ResultTabState> {
        let active_id = self.active_tab_id?;
        self.tabs.iter().find(|t| t.query_id == active_id)
    }

    /// Returns a mutable reference to the currently selected result tab.
    pub fn active_tab_mut(&mut self) -> Option<&mut ResultTabState> {
        let active_id = self.active_tab_id?;
        self.tabs.iter_mut().find(|t| t.query_id == active_id)
    }

    /// Returns the active [`DataGridState`] if the active tab holds row data.
    #[must_use]
    pub fn active_grid(&self) -> Option<&DataGridState> {
        match &self.active_tab()?.outcome {
            QueryOutcome::Rows(grid) => Some(grid),
            _ => None,
        }
    }

    /// Returns a mutable reference to the active [`DataGridState`].
    pub fn active_grid_mut(&mut self) -> Option<&mut DataGridState> {
        match &mut self.active_tab_mut()?.outcome {
            QueryOutcome::Rows(grid) => Some(grid),
            _ => None,
        }
    }

    /// Selects the tab matching `query_id`.
    pub fn select_tab(&mut self, query_id: u64) {
        if self.tabs.iter().any(|t| t.query_id == query_id) {
            self.active_tab_id = Some(query_id);
        }
    }

    /// Toggles pin state on `query_id`.
    pub fn toggle_pin(&mut self, query_id: u64) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.query_id == query_id) {
            tab.pinned = !tab.pinned;
        }
    }

    /// Renames tab `query_id`.
    pub fn rename_tab(&mut self, query_id: u64, title: impl Into<String>) {
        let title = title.into();
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.query_id == query_id) {
            trimmed.clone_into(&mut tab.title);
        }
    }

    /// Closes tab `query_id` and selects an adjacent tab if it was active.
    pub fn close_tab(&mut self, query_id: u64) {
        let Some(pos) = self.tabs.iter().position(|t| t.query_id == query_id) else {
            return;
        };
        self.tabs.remove(pos);
        if self.active_tab_id == Some(query_id) {
            self.active_tab_id = self
                .tabs
                .get(pos)
                .or_else(|| pos.checked_sub(1).and_then(|i| self.tabs.get(i)))
                .map(|t| t.query_id);
        }
    }

    /// Closes all tabs except `keep_query_id`.
    pub fn close_other_tabs(&mut self, keep_query_id: u64) {
        self.tabs.retain(|t| t.query_id == keep_query_id);
        self.active_tab_id = self.tabs.first().map(|t| t.query_id);
    }

    /// Returns `(active_source_name, has_error)` for the compact badge on the `Database Results` bottom tab.
    #[must_use]
    pub fn bottom_tab_badge(&self) -> (Option<&str>, bool) {
        let Some(tab) = self.active_tab() else {
            return (None, false);
        };
        let has_error = matches!(tab.outcome, QueryOutcome::Error(_))
            || matches!(&tab.outcome, QueryOutcome::Rows(g) if g.dml_error.is_some());
        let source = (!tab.source_name.is_empty()).then_some(tab.source_name.as_str());
        (source, has_error)
    }
}

/// Parses an edited cell text string into a typed [`DbValue`] appropriate for `data_type`.
#[must_use]
pub fn parse_edited_cell_text(raw: &str, data_type: &str) -> DbValue {
    let lower = data_type.trim().to_ascii_lowercase();
    if lower == "bool" || lower == "boolean" {
        if raw.eq_ignore_ascii_case("true") || raw == "1" || raw.eq_ignore_ascii_case("t") {
            return DbValue::Bool(true);
        }
        if raw.eq_ignore_ascii_case("false") || raw == "0" || raw.eq_ignore_ascii_case("f") {
            return DbValue::Bool(false);
        }
    } else if (lower.starts_with("int")
        || lower.starts_with("smallint")
        || lower.starts_with("bigint")
        || lower == "integer"
        || lower.starts_with("serial"))
        && let Ok(parsed) = raw.trim().parse::<i64>()
    {
        return DbValue::Int(parsed);
    } else if (lower.starts_with("float") || lower.starts_with("double") || lower == "real")
        && let Ok(parsed) = raw.trim().parse::<f64>()
    {
        return DbValue::Float(parsed);
    } else if lower.starts_with("numeric") || lower.starts_with("decimal") {
        return DbValue::Decimal(raw.trim().to_owned());
    } else if lower == "json" || lower == "jsonb" {
        return DbValue::Json(raw.to_owned());
    } else if lower == "uuid" {
        return DbValue::Uuid(raw.trim().to_owned());
    } else if lower.contains("timestamp") || lower == "date" || lower.starts_with("time") {
        return DbValue::Timestamp(raw.to_owned());
    }
    DbValue::Text(raw.to_owned())
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let h_lower = haystack.to_ascii_lowercase();
    let n_lower = needle.to_ascii_lowercase();
    h_lower.contains(&n_lower)
}

#[allow(
    clippy::cast_precision_loss,
    reason = "initial column sample widths stay well under 100 chars"
)]
fn compute_initial_column_widths(columns: &[GridColumnMeta], rows: &[Vec<DbValue>]) -> Vec<f32> {
    columns
        .iter()
        .enumerate()
        .map(|(col_idx, col)| {
            let mut max_chars = col
                .name
                .chars()
                .count()
                .max(col.data_type.chars().count() + 4);
            for row in rows.iter().take(50) {
                if let Some(cell) = row.get(col_idx) {
                    max_chars = max_chars.max(cell.display_compact().chars().count().min(40));
                }
            }
            ((max_chars as f32) * 7.6 + 24.0)
                .max(GRID_COL_DEFAULT_WIDTH_PX.min(110.0))
                .clamp(GRID_COL_MIN_WIDTH_PX, GRID_COL_MAX_WIDTH_PX)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Zero-dependency JSON Pretty-Printer, Minifier, Highlighter & Hex Dump
// ---------------------------------------------------------------------------

/// Semantic token kind produced by [`tokenize_json_for_highlight`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JsonTokenKind {
    /// Object key string (`"id"` before `:`).
    Key,
    /// String literal value.
    String,
    /// Numeric literal.
    Number,
    /// `true`, `false`, or `null`.
    Boolean,
    /// `{`, `}`, `[`, `]`, `:`, `,`.
    Punctuation,
    /// Whitespace or uncategorized characters.
    Plain,
}

/// Tokenizes JSON text for syntax coloring in the Value Inspector.
#[must_use]
pub fn tokenize_json_for_highlight(input: &str) -> Vec<(JsonTokenKind, String)> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            tokens.push((JsonTokenKind::Plain, input[start..i].to_owned()));
        } else if matches!(b, b'{' | b'}' | b'[' | b']' | b':' | b',') {
            tokens.push((JsonTokenKind::Punctuation, (b as char).to_string()));
            i += 1;
        } else if b == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            let end = i.min(bytes.len());
            let mut lookahead = end;
            while lookahead < bytes.len() && bytes[lookahead].is_ascii_whitespace() {
                lookahead += 1;
            }
            let kind = if bytes.get(lookahead) == Some(&b':') {
                JsonTokenKind::Key
            } else {
                JsonTokenKind::String
            };
            tokens.push((kind, input[start..end].to_owned()));
        } else if b == b'-' || b.is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_digit()
                    || matches!(bytes[i], b'.' | b'e' | b'E' | b'+' | b'-'))
            {
                i += 1;
            }
            tokens.push((JsonTokenKind::Number, input[start..i].to_owned()));
        } else if input[i..].starts_with("true") {
            tokens.push((JsonTokenKind::Boolean, "true".to_owned()));
            i += 4;
        } else if input[i..].starts_with("false") {
            tokens.push((JsonTokenKind::Boolean, "false".to_owned()));
            i += 5;
        } else if input[i..].starts_with("null") {
            tokens.push((JsonTokenKind::Boolean, "null".to_owned()));
            i += 4;
        } else {
            let ch = input[i..].chars().next().unwrap_or('?');
            tokens.push((JsonTokenKind::Plain, ch.to_string()));
            i += ch.len_utf8();
        }
    }
    tokens
}

/// Formats valid JSON with 2-space indentation without external crates.
///
/// Returns `None` if `raw` is not syntactically valid JSON.
#[must_use]
pub fn pretty_print_json(raw: &str) -> Option<String> {
    if !is_valid_json(raw) {
        return None;
    }
    let mut out = String::with_capacity(raw.len() + raw.len() / 2);
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut indent = 0usize;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < bytes.len() {
                let slice_end = advance_utf8_char(raw, i);
                out.push_str(&raw[i..slice_end]);
                i = slice_end;
                if i < bytes.len() {
                    let esc_end = advance_utf8_char(raw, i);
                    out.push_str(&raw[i..esc_end]);
                    i = esc_end;
                }
                continue;
            }
            if b == b'"' {
                in_string = false;
                out.push('"');
                i += 1;
                continue;
            }
            let end = advance_utf8_char(raw, i);
            out.push_str(&raw[i..end]);
            i = end;
            continue;
        }

        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                in_string = true;
                out.push('"');
                i += 1;
            }
            b'{' | b'[' => {
                let open = b as char;
                let close = if b == b'{' { b'}' } else { b']' };
                out.push(open);
                let mut look = i + 1;
                while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                    look += 1;
                }
                if bytes.get(look) == Some(&close) {
                    out.push(close as char);
                    i = look + 1;
                } else {
                    indent += 1;
                    out.push('\n');
                    push_indent(&mut out, indent);
                    i += 1;
                }
            }
            b'}' | b']' => {
                indent = indent.saturating_sub(1);
                out.push('\n');
                push_indent(&mut out, indent);
                out.push(b as char);
                i += 1;
            }
            b',' => {
                out.push(',');
                out.push('\n');
                push_indent(&mut out, indent);
                i += 1;
            }
            b':' => {
                out.push_str(": ");
                i += 1;
            }
            _ => {
                let end = advance_utf8_char(raw, i);
                out.push_str(&raw[i..end]);
                i = end;
            }
        }
    }
    Some(out)
}

/// Removes insignificant whitespace from valid JSON.
///
/// Returns `None` if `raw` is not syntactically valid JSON.
#[must_use]
pub fn minify_json(raw: &str) -> Option<String> {
    if !is_valid_json(raw) {
        return None;
    }
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < bytes.len() {
                let first_end = advance_utf8_char(raw, i);
                out.push_str(&raw[i..first_end]);
                i = first_end;
                if i < bytes.len() {
                    let esc_end = advance_utf8_char(raw, i);
                    out.push_str(&raw[i..esc_end]);
                    i = esc_end;
                }
                continue;
            }
            if b == b'"' {
                in_string = false;
                out.push('"');
                i += 1;
                continue;
            }
            let end = advance_utf8_char(raw, i);
            out.push_str(&raw[i..end]);
            i = end;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
        }
        let end = advance_utf8_char(raw, i);
        out.push_str(&raw[i..end]);
        i = end;
    }
    Some(out)
}

fn advance_utf8_char(s: &str, byte_idx: usize) -> usize {
    s.get(byte_idx..)
        .and_then(|tail| tail.chars().next())
        .map_or(s.len(), |ch| byte_idx + ch.len_utf8())
}

fn push_indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

/// Formats binary bytes as a classic 16-byte-per-row hexadecimal + ASCII dump.
#[must_use]
pub fn format_hex_dump(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "<empty 0 bytes>".to_owned();
    }
    let mut out = String::with_capacity(bytes.len() * 4);
    for (chunk_idx, chunk) in bytes.chunks(16).enumerate() {
        if chunk_idx > 0 {
            out.push('\n');
        }
        let offset = chunk_idx * 16;
        let _ = write!(out, "{offset:08x}  ");
        for i in 0..16 {
            if i == 8 {
                out.push(' ');
            }
            if let Some(&b) = chunk.get(i) {
                let _ = write!(out, "{b:02x} ");
            } else {
                out.push_str("   ");
            }
        }
        out.push_str(" |");
        for &b in chunk {
            let ch = if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push('|');
    }
    out
}

// ---------------------------------------------------------------------------
// GPUI 120 FPS Renderer
// ---------------------------------------------------------------------------

/// UI interaction event emitted by the `Database Results` GPUI tree to `WorkspaceShell`.
#[derive(Debug, Clone, PartialEq)]
pub enum DataGridAction {
    /// Switch to result tab `query_id`.
    SelectTab(u64),
    /// Pin or unpin result tab `query_id`.
    TogglePinTab(u64),
    /// Close result tab `query_id`.
    CloseTab(u64),
    /// Cancel in-flight query `query_id`.
    CancelQuery(u64),
    /// Navigate to a specific page (`1`-based).
    GoToPage(usize),
    /// Change page size preset.
    ChangePageSize(usize),
    /// Focus the grid filter bar input.
    FocusFilterInput,
    /// Toggle between `Quick Filter` and `Server WHERE`.
    ToggleFilterMode,
    /// Clear filter text (and server WHERE if active).
    ClearFilter,
    /// Focus the editable page number input.
    FocusPageInput,
    /// Cycle sort on column `col_idx` (`multi == Shift+Click`).
    ToggleSort {
        /// Column index.
        col_idx: usize,
        /// Whether Shift was held.
        multi: bool,
    },
    /// Auto-fit column `col_idx` on double-click of resize handle.
    AutoFitColumn(usize),
    /// Begin dragging column resize handle `col_idx` at `mouse_x`.
    StartColumnResize {
        /// Column index.
        col_idx: usize,
        /// Window X coordinate.
        mouse_x: f32,
    },
    /// Click on cell `(vis_row, col_idx)`.
    SelectCell {
        /// Visual row index.
        vis_row: usize,
        /// Column index.
        col_idx: usize,
        /// Whether Shift was held.
        extend: bool,
    },
    /// Double-click on cell `(vis_row, col_idx)` to enter inline edit.
    StartInlineEdit {
        /// Visual row index.
        vis_row: usize,
        /// Column index.
        col_idx: usize,
    },
    /// Right-click cell `(vis_row, col_idx)` at `position` to open context menu.
    OpenCellContextMenu {
        /// Visual row index.
        vis_row: usize,
        /// Column index.
        col_idx: usize,
        /// Window mouse coordinates.
        position: Point<gpui::Pixels>,
    },
    /// Scroll grid horizontally by `delta_px`.
    ScrollHorizontal(f32),
    /// Add a blank `INSERT` draft row.
    AddRow,
    /// Toggle `DELETE` on selected rows (or discard inserted rows).
    DeleteSelectedRows,
    /// Revert all pending changes.
    RevertAll,
    /// Toggle `Preview SQL` drawer/bar.
    TogglePreviewSql,
    /// Submit pending DML changes (triggers `PROD` confirm popover when `EnvironmentTag::Prod`).
    RequestSubmitChanges,
    /// Confirm and execute pending DML changes on a `PROD` data source.
    ConfirmProdSubmit,
    /// Dismiss `PROD` confirmation bar.
    CancelProdSubmit,
    /// Toggle Value Inspector drawer for the focused cell.
    ToggleInspector,
    /// Close Value Inspector drawer.
    CloseInspector,
    /// Switch inspector display mode.
    SetInspectorMode(InspectorMode),
    /// Toggle word wrap in Value Inspector.
    ToggleInspectorWrap,
    /// Focus the Value Inspector multi-line editor.
    FocusInspectorEditor,
    /// Apply edited text from Value Inspector to the target cell.
    ApplyInspectorToCell,
    /// Set inspected cell to `NULL`.
    SetInspectorNull,
    /// Copy formatted value from Value Inspector.
    CopyInspectorFormatted,
    /// Copy minified JSON value from Value Inspector.
    CopyInspectorMinified,
    /// Toggle the `Export ▾` dropdown menu.
    ToggleExportMenu,
    /// Execute an export (`format`, `scope`, `to_file`).
    RunExport {
        /// Target format.
        format: ExportFormat,
        /// Target row scope.
        scope: ExportScope,
        /// `true` to prompt for save path, `false` to copy to clipboard.
        to_file: bool,
    },
    /// Jump to `Ln, Col` in the SQL editor from a failed query banner.
    JumpToSqlError {
        /// 1-based line.
        line: usize,
        /// 1-based column.
        col: usize,
    },
    /// Copy the SQL error message, SQLSTATE, and SQL query to clipboard.
    CopySqlError,
    /// Dismiss the DML error banner while keeping pending changes.
    DismissDmlError,
    /// Package the active DB Results or `EXPLAIN` output and send to the active worktree's agent (`KOVA-109`).
    SendResultToAgent,
}

/// Shared callback invoked by GPUI elements inside `Database Results`.
pub type DataGridActionHandler = Rc<dyn Fn(DataGridAction, &mut Window, &mut gpui::App)>;

/// Callback type for virtualized row list creation inside `WorkspaceShell`.
pub type RenderVisibleRowsFn<'a> = &'a dyn Fn(usize) -> AnyElement;

/// Renders the complete `Database Results` bottom panel body (tab strip, toolbar,
/// virtualized `uniform_list` grid or loading/error/statement banner, and optional inspector).
#[must_use]
pub fn render_database_results_panel(
    model: &DatabaseResultsModel,
    export_menu_open: bool,
    theme: &KovaTheme,
    on_action: &DataGridActionHandler,
    render_rows_fn: RenderVisibleRowsFn<'_>,
) -> AnyElement {
    let palette = ControlPalette::from_theme(theme);
    let surface_island = hsla_from_rgba(theme.surfaces().island);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);

    if model.tabs.is_empty() {
        return div()
            .flex_1()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p(px(16.0))
            .text_size(px(12.0))
            .text_color(palette.text_muted)
            .child("No SQL query results yet. Run a query (⌘⏎) or use Jump to Data in the Database explorer.")
            .into_any_element();
    }

    let tab_strip = render_result_tab_strip(model, theme, &palette, on_action);

    let Some(active_tab) = model.active_tab() else {
        return div()
            .flex_1()
            .size_full()
            .flex()
            .flex_col()
            .child(tab_strip)
            .into_any_element();
    };

    let content = render_database_result_tab_content(
        active_tab,
        export_menu_open,
        theme,
        on_action,
        render_rows_fn,
    );

    div()
        .flex_1()
        .size_full()
        .min_h(px(0.0))
        .min_w(px(0.0))
        .flex()
        .flex_col()
        .bg(surface_island)
        .child(tab_strip)
        .child(div().h(px(1.0)).w_full().flex_none().bg(border_subtle))
        .child(content)
        .into_any_element()
}

/// Renders a single [`ResultTabState`] body (toolbar + virtualized grid / status / error)
/// without an inner result tab strip, suitable for hosting directly inside a center editor tab.
#[must_use]
pub fn render_database_result_tab_content(
    tab: &ResultTabState,
    export_menu_open: bool,
    theme: &KovaTheme,
    on_action: &DataGridActionHandler,
    render_rows_fn: RenderVisibleRowsFn<'_>,
) -> AnyElement {
    let palette = ControlPalette::from_theme(theme);
    let surface_editor = hsla_from_rgba(theme.surfaces().editor);
    let content: AnyElement = match &tab.outcome {
        QueryOutcome::Loading {
            started_at_ms: _,
            cancellable,
        } => render_loading_view(tab.query_id, &tab.title, *cancellable, &palette, on_action),
        QueryOutcome::StatementOk {
            affected_rows,
            execution_ms,
            message,
        } => render_statement_ok_view(
            *affected_rows,
            *execution_ms,
            message,
            theme,
            &palette,
            on_action,
        ),
        QueryOutcome::Cancelled { execution_ms } => render_cancelled_view(*execution_ms, &palette),
        QueryOutcome::Error(err_state) => {
            render_sql_error_view(err_state, theme, &palette, on_action)
        }
        QueryOutcome::Rows(grid) => render_grid_workspace(
            tab.query_id,
            tab.is_explain,
            grid,
            export_menu_open,
            theme,
            &palette,
            on_action,
            render_rows_fn,
        ),
    };
    div()
        .flex_1()
        .size_full()
        .min_h(px(0.0))
        .min_w(px(0.0))
        .flex()
        .flex_col()
        .bg(surface_editor)
        .child(content)
        .into_any_element()
}

#[allow(
    clippy::too_many_lines,
    reason = "renders the result tab strip with EXPLAIN/environment badges and pin/close actions"
)]
fn render_result_tab_strip(
    model: &DatabaseResultsModel,
    theme: &KovaTheme,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> Stateful<Div> {
    let tab_active = hsla_from_rgba(theme.surfaces().tab_active);
    let statusbar = hsla_from_rgba(theme.surfaces().statusbar);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);
    let tab_indicator = hsla_from_rgba(theme.borders().tab_indicator);

    let mut strip = div()
        .id("db-result-tab-strip")
        .h(px(RESULT_TAB_STRIP_HEIGHT_PX))
        .w_full()
        .flex_none()
        .px(px(6.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .bg(statusbar)
        .overflow_x_scroll();

    for tab in &model.tabs {
        let qid = tab.query_id;
        let is_active = model.active_tab_id == Some(qid);
        let is_err = matches!(tab.outcome, QueryOutcome::Error(_));
        let dot_color = if is_err {
            p.error
        } else if matches!(tab.outcome, QueryOutcome::Loading { .. }) {
            p.warning.foreground
        } else {
            hsla_from_rgba(theme.gutter().run_icon)
        };

        let on_sel = Rc::clone(on_action);
        let on_pin = Rc::clone(on_action);
        let on_close = Rc::clone(on_action);

        let mut el = div()
            .id(("db-res-tab", qid))
            .h(px(RESULT_TAB_STRIP_HEIGHT_PX - 4.0))
            .flex_none()
            .px(px(8.0))
            .rounded(px(5.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(px(11.5))
            .cursor_pointer()
            .on_click(move |_, window, cx| {
                on_sel(DataGridAction::SelectTab(qid), window, cx);
            });

        el = if is_active {
            el.bg(tab_active)
                .text_color(p.text)
                .font_weight(FontWeight::SEMIBOLD)
                .border_1()
                .border_color(tab_indicator.opacity(0.6))
        } else {
            el.text_color(p.text_muted)
                .border_1()
                .border_color(border_subtle.opacity(0.4))
                .hover(|s| s.bg(p.hover))
        };

        el = el
            .child(div().size(px(6.0)).rounded(px(3.0)).bg(dot_color))
            .child(tab.title.clone());

        if tab.is_explain {
            el = el.child(Badge::new("EXPLAIN", PluginVariant::Accent).render(p));
        }

        if let Some(env_label) = tab.environment.badge_label() {
            let variant = match tab.environment {
                EnvironmentTag::Prod => PluginVariant::Error,
                EnvironmentTag::Staging => PluginVariant::Warning,
                EnvironmentTag::Dev => PluginVariant::Accent,
                EnvironmentTag::None => PluginVariant::Muted,
            };
            el = el.child(Badge::new(env_label, variant).render(p));
        }

        el = el
            .child(
                div()
                    .id(("db-res-pin", qid))
                    .px(px(3.0))
                    .rounded(px(3.0))
                    .text_size(px(10.5))
                    .text_color(if tab.pinned { p.focus } else { p.text_muted })
                    .hover(|s| s.bg(p.hover))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        on_pin(DataGridAction::TogglePinTab(qid), window, cx);
                    })
                    .child(if tab.pinned { "📌" } else { "○" }),
            )
            .child(
                div()
                    .id(("db-res-close", qid))
                    .w(px(16.0))
                    .h(px(16.0))
                    .rounded(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(p.hover))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        on_close(DataGridAction::CloseTab(qid), window, cx);
                    })
                    .child(render_grid_close_icon(p.text_muted)),
            );
        strip = strip.child(el);
    }

    strip
}

fn render_grid_close_icon(color: gpui::Hsla) -> AnyElement {
    crate::dock::project_icons::vector_icon(10.0, 10.0, move |ox, oy, window| {
        crate::dock::project_icons::stroke_segments(
            window,
            1.3,
            color,
            &[&[(2.2, 2.2), (7.8, 7.8)], &[(7.8, 2.2), (2.2, 7.8)]],
            ox,
            oy,
        );
    })
}

fn render_loading_view(
    query_id: u64,
    title: &str,
    cancellable: bool,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> AnyElement {
    let on_cancel = Rc::clone(on_action);
    let mut box_el = div()
        .flex_1()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(12.5))
                .text_color(p.text_secondary)
                .child(format!("Executing {title}…")),
        );
    if cancellable {
        box_el = box_el.child(
            Button::new("Cancel", PluginVariant::Error)
                .render("db-cancel-query", p)
                .on_click(move |_, window, cx| {
                    on_cancel(DataGridAction::CancelQuery(query_id), window, cx);
                }),
        );
    }
    box_el.into_any_element()
}

fn render_statement_ok_view(
    affected_rows: u64,
    execution_ms: u64,
    message: &str,
    theme: &KovaTheme,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> AnyElement {
    let ok_color = hsla_from_rgba(theme.gutter().run_icon);
    let on_send_agent = Rc::clone(on_action);
    let summary = if message.is_empty() {
        format!(
            "✓ {} row(s) affected in {}",
            format_count_with_commas(affected_rows),
            format_duration_ms(execution_ms)
        )
    } else {
        format!(
            "✓ {message} ({} row(s) affected in {})",
            format_count_with_commas(affected_rows),
            format_duration_ms(execution_ms)
        )
    };
    div()
        .flex_1()
        .size_full()
        .p(px(16.0))
        .flex()
        .items_start()
        .gap(px(10.0))
        .child(
            div()
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(6.0))
                .bg(p.accent.subtle_bg)
                .border_1()
                .border_color(p.accent.border)
                .flex()
                .items_center()
                .gap(px(8.0))
                .text_size(px(12.5))
                .text_color(ok_color)
                .child(summary),
        )
        .child(
            Button::new("Send to Agent", PluginVariant::Accent)
                .render("db-stmt-send-agent", p)
                .on_click(move |_, window, cx| {
                    on_send_agent(DataGridAction::SendResultToAgent, window, cx);
                }),
        )
        .into_any_element()
}

fn render_cancelled_view(execution_ms: u64, p: &ControlPalette) -> AnyElement {
    div()
        .flex_1()
        .size_full()
        .p(px(16.0))
        .child(
            div()
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(6.0))
                .bg(p.warning.subtle_bg)
                .border_1()
                .border_color(p.warning.border)
                .text_size(px(12.0))
                .text_color(p.warning.subtle_fg)
                .child(format!(
                    "■ Query cancelled after {}",
                    format_duration_ms(execution_ms)
                )),
        )
        .into_any_element()
}

#[allow(
    clippy::too_many_lines,
    reason = "SQL error banner plus context snippet lines with ^^^^ column caret"
)]
fn render_sql_error_view(
    err_state: &SqlErrorState,
    theme: &KovaTheme,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> AnyElement {
    let error_bg = hsla_from_rgba(theme.tokens().plugins.error.subtle_bg);
    let err_border = hsla_from_rgba(theme.tokens().plugins.error.border);
    let error_text = hsla_from_rgba(theme.tokens().plugins.error.subtle_fg);
    let diag_err = hsla_from_rgba(theme.editor().diagnostic_error);
    let code_bg = hsla_from_rgba(theme.surfaces().input);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);

    let on_copy = Rc::clone(on_action);
    let header = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(diag_err)
                        .child("✕ SQL Error"),
                )
                .children(err_state.info.sql_state.as_ref().map(|code| {
                    Badge::new(format!("SQLSTATE {code}"), PluginVariant::Error).render(p)
                }))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(p.text_muted)
                        .child(format_duration_ms(err_state.info.execution_ms)),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .children(err_state.snippet.resolved_line.map(|line| {
                    let col = err_state.snippet.resolved_column.unwrap_or(1);
                    let on_jump = Rc::clone(on_action);
                    div()
                        .id("db-sql-err-jump")
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(4.0))
                        .bg(p.accent.subtle_bg)
                        .border_1()
                        .border_color(p.accent.border)
                        .text_size(px(11.5))
                        .text_color(p.accent.subtle_fg)
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .on_click(move |_, window, cx| {
                            on_jump(DataGridAction::JumpToSqlError { line, col }, window, cx);
                        })
                        .child(format!("Ln {line}, Col {col} ↗"))
                }))
                .child(
                    Button::new("Copy Error", PluginVariant::Muted)
                        .render("db-copy-sql-error", p)
                        .on_click(move |_, window, cx| {
                            on_copy(DataGridAction::CopySqlError, window, cx);
                        }),
                )
                .child({
                    let on_send_agent = Rc::clone(on_action);
                    Button::new("Send to Agent", PluginVariant::Accent)
                        .render("db-error-send-agent", p)
                        .on_click(move |_, window, cx| {
                            on_send_agent(DataGridAction::SendResultToAgent, window, cx);
                        })
                }),
        );

    let mut banner = div()
        .w_full()
        .p(px(10.0))
        .rounded(px(6.0))
        .bg(error_bg)
        .border_1()
        .border_color(err_border)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(header)
        .child(
            div()
                .text_size(px(12.0))
                .text_color(error_text)
                .child(err_state.info.message.clone()),
        );

    if let Some(hint) = &err_state.info.hint {
        banner = banner.child(
            div()
                .text_size(px(11.5))
                .text_color(p.text_secondary)
                .child(format!("Hint: {hint}")),
        );
    }
    if let Some(detail) = &err_state.info.detail {
        banner = banner.child(
            div()
                .text_size(px(11.5))
                .text_color(p.text_muted)
                .child(format!("Detail: {detail}")),
        );
    }

    let mut container = div()
        .id("db-sql-error-scroll")
        .flex_1()
        .size_full()
        .min_h(px(0.0))
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .overflow_y_scroll()
        .child(banner);

    if !err_state.snippet.lines.is_empty() {
        let mut snippet_box = div()
            .w_full()
            .rounded(px(6.0))
            .bg(code_bg)
            .border_1()
            .border_color(border_subtle)
            .py(px(6.0))
            .font_family("JetBrains Mono")
            .text_size(px(11.5))
            .flex()
            .flex_col();

        for line in &err_state.snippet.lines {
            let mut row = div()
                .w_full()
                .px(px(10.0))
                .py(px(1.5))
                .flex()
                .items_center()
                .gap(px(12.0));
            if line.is_error_line {
                row = row.bg(error_bg).border_l_3().border_color(diag_err);
            } else {
                row = row.border_l_3().border_color(gpui::transparent_black());
            }
            row = row
                .child(
                    div()
                        .w(px(36.0))
                        .flex_none()
                        .text_color(if line.is_error_line {
                            diag_err
                        } else {
                            p.text_muted
                        })
                        .child(format!("{:>4}", line.line_number)),
                )
                .child(
                    div()
                        .flex_1()
                        .text_color(p.text)
                        .whitespace_nowrap()
                        .child(line.text.clone()),
                );
            snippet_box = snippet_box.child(row);

            if let Some(offset) = line.caret_col_offset {
                let spaces = " ".repeat(offset);
                snippet_box = snippet_box.child(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(1.0))
                        .bg(error_bg)
                        .border_l_3()
                        .border_color(diag_err)
                        .flex()
                        .items_center()
                        .gap(px(12.0))
                        .child(div().w(px(36.0)).flex_none())
                        .child(
                            div()
                                .text_color(diag_err)
                                .font_weight(FontWeight::BOLD)
                                .whitespace_nowrap()
                                .child(format!("{spaces}^^^^")),
                        ),
                );
            }
        }
        container = container.child(snippet_box);
    }

    container.into_any_element()
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "coordinates grid toolbar, optional banners, virtualized uniform_list body, and Value Inspector"
)]
fn render_grid_workspace(
    query_id: u64,
    is_explain: bool,
    grid: &DataGridState,
    export_menu_open: bool,
    theme: &KovaTheme,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
    render_rows_fn: RenderVisibleRowsFn<'_>,
) -> AnyElement {
    let surface_editor = hsla_from_rgba(theme.surfaces().editor);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);

    let toolbar = render_grid_toolbar(
        query_id,
        is_explain,
        grid,
        export_menu_open,
        theme,
        p,
        on_action,
    );

    let mut col_root = div()
        .flex_1()
        .size_full()
        .min_h(px(0.0))
        .min_w(px(0.0))
        .flex()
        .flex_col()
        .child(toolbar);

    if let Some(warning) = &grid.guard_warning {
        col_root = col_root.child(render_notice_bar(warning, PluginVariant::Warning, p, None));
    }
    if let Some(notice) = &grid.status_notice {
        col_root = col_root.child(render_notice_bar(notice, PluginVariant::Accent, p, None));
    }
    if let Some(dml_err) = &grid.dml_error {
        let on_dismiss = Rc::clone(on_action);
        let msg = format!(
            "DML Commit Failed{}: {}",
            dml_err
                .sql_state
                .as_ref()
                .map_or_else(String::new, |s| format!(" [SQLSTATE {s}]")),
            dml_err.message
        );
        col_root = col_root.child(render_notice_bar(
            &msg,
            PluginVariant::Error,
            p,
            Some(Rc::new(move |window, cx| {
                on_dismiss(DataGridAction::DismissDmlError, window, cx);
            })),
        ));
    }
    if grid.prod_confirm_open {
        col_root = col_root.child(render_prod_confirm_bar(grid, p, on_action));
    }
    if grid.preview_sql_open {
        col_root = col_root.child(render_preview_sql_bar(grid, theme, p, on_action));
    }

    let sticky_header = render_sticky_header(grid, theme, p, on_action);
    let body = if grid.visible_rows.is_empty() {
        div()
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.0))
            .text_color(p.text_muted)
            .child(if grid.page.rows.is_empty() {
                "Query returned 0 rows."
            } else {
                "No rows match the active filter."
            })
            .into_any_element()
    } else {
        render_rows_fn(grid.visible_rows.len())
    };

    let h_scrollbar = render_horizontal_scrollbar(grid, theme, on_action);
    let on_wheel = Rc::clone(on_action);
    let grid_area = div()
        .id("db-grid-scroll-area")
        .flex_1()
        .h_full()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .bg(surface_editor)
        .flex()
        .flex_col()
        .overflow_hidden()
        .on_scroll_wheel(move |event: &ScrollWheelEvent, window, cx| {
            let delta = event.delta.pixel_delta(px(GRID_ROW_HEIGHT_PX));
            let dx = if event.modifiers.shift && f32::from(delta.x).abs() < 0.01 {
                -f32::from(delta.y)
            } else {
                -f32::from(delta.x)
            };
            if dx.abs() > 0.01 {
                on_wheel(DataGridAction::ScrollHorizontal(dx), window, cx);
            }
        })
        .child(sticky_header)
        .child(body)
        .children(h_scrollbar);

    let mut main_split = div()
        .flex_1()
        .w_full()
        .min_h(px(0.0))
        .min_w(px(0.0))
        .flex()
        .flex_row()
        .child(grid_area);

    if grid.inspector.is_open {
        main_split = main_split
            .child(div().w(px(1.0)).h_full().flex_none().bg(border_subtle))
            .child(render_value_inspector(grid, theme, p, on_action));
    }

    col_root = col_root.child(main_split);
    col_root.into_any_element()
}

type DismissNoticeCallback = Rc<dyn Fn(&mut Window, &mut gpui::App)>;

fn render_notice_bar(
    message: &str,
    variant: PluginVariant,
    p: &ControlPalette,
    on_dismiss: Option<DismissNoticeCallback>,
) -> Div {
    let c = p.variant(variant);
    let mut bar = div()
        .w_full()
        .flex_none()
        .px(px(10.0))
        .py(px(4.0))
        .bg(c.subtle_bg)
        .border_b_1()
        .border_color(c.border)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .text_size(px(11.5))
        .text_color(c.subtle_fg)
        .child(message.to_owned());

    if let Some(dismiss) = on_dismiss {
        bar = bar.child(
            div()
                .id("db-notice-dismiss")
                .w(px(20.0))
                .h(px(20.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_click(move |_, window, cx| dismiss(window, cx))
                .child(render_grid_close_icon(p.text_muted)),
        );
    }
    bar
}

fn render_prod_confirm_bar(
    grid: &DataGridState,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> Div {
    let count = grid.pending.change_count();
    let on_preview = Rc::clone(on_action);
    let on_exec = Rc::clone(on_action);
    let on_cancel = Rc::clone(on_action);
    div()
        .w_full()
        .flex_none()
        .px(px(10.0))
        .py(px(6.0))
        .bg(p.danger.subtle_bg)
        .border_b_1()
        .border_color(p.danger.border)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.danger.subtle_fg)
                .child(format!(
                    "⚠ PROD Guard: Confirm executing {count} change(s) on production database."
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    Button::new("Preview SQL", PluginVariant::Muted)
                        .render("db-prod-preview", p)
                        .on_click(move |_, window, cx| {
                            on_preview(DataGridAction::TogglePreviewSql, window, cx);
                        }),
                )
                .child(
                    Button::new("Execute on PROD", PluginVariant::Error)
                        .render("db-prod-execute", p)
                        .on_click(move |_, window, cx| {
                            on_exec(DataGridAction::ConfirmProdSubmit, window, cx);
                        }),
                )
                .child(
                    Button::ghost("Cancel", PluginVariant::Muted)
                        .render("db-prod-cancel", p)
                        .on_click(move |_, window, cx| {
                            on_cancel(DataGridAction::CancelProdSubmit, window, cx);
                        }),
                ),
        )
}

fn render_preview_sql_bar(
    grid: &DataGridState,
    theme: &KovaTheme,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> Div {
    let code_bg = hsla_from_rgba(theme.surfaces().input);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);
    let preview_text = match grid.build_dml_batch() {
        Ok(stmts) => format_preview_sql(&stmts, grid.engine),
        Err(reason) => format!("-- Cannot generate DML: {reason}"),
    };
    let on_close = Rc::clone(on_action);
    div()
        .w_full()
        .max_h(px(120.0))
        .flex_none()
        .p(px(8.0))
        .bg(code_bg)
        .border_b_1()
        .border_color(border_subtle)
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_secondary)
                        .child("Parameterized SQL Preview"),
                )
                .child(
                    div()
                        .id("db-preview-close")
                        .w(px(20.0))
                        .h(px(20.0))
                        .rounded(px(4.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .on_click(move |_, window, cx| {
                            on_close(DataGridAction::TogglePreviewSql, window, cx);
                        })
                        .child(render_grid_close_icon(p.text_muted)),
                ),
        )
        .child(
            div()
                .id("db-preview-sql-scroll")
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .font_family("JetBrains Mono")
                .text_size(px(11.0))
                .text_color(p.text)
                .child(preview_text),
        )
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "single horizontal toolbar combining metrics, pagination, filter, DML actions, Send to Agent, and Export dropdown"
)]
fn render_grid_toolbar(
    _query_id: u64,
    is_explain: bool,
    grid: &DataGridState,
    export_menu_open: bool,
    theme: &KovaTheme,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> Div {
    let surface_island = hsla_from_rgba(theme.surfaces().island);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);

    let timing = format!(
        "{} (+{} fetch)",
        format_duration_ms(grid.page.execution_ms),
        format_duration_ms(grid.page.fetch_ms)
    );
    let rows_summary = grid.row_count_summary();

    let cur_page = grid.page.page.max(1);
    let total_pages = grid.total_pages();
    let has_prev = cur_page > 1;
    let has_next = grid.page.has_more || total_pages.is_some_and(|tp| cur_page < tp);

    let page_btn = |id: &'static str, kind: GridNavIcon, enabled: bool, target: usize| {
        let on_act = Rc::clone(on_action);
        let color = if enabled {
            p.text_secondary
        } else {
            p.text_muted
        };
        let mut btn = div()
            .id(id)
            .w(px(22.0))
            .h(px(22.0))
            .rounded(px(5.0))
            .flex()
            .items_center()
            .justify_center()
            .child(render_grid_nav_icon(kind, color));
        if enabled {
            btn = btn
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_click(move |_, window, cx| {
                    on_act(DataGridAction::GoToPage(target), window, cx);
                });
        } else {
            btn = btn.opacity(0.38);
        }
        btn
    };

    let page_field = {
        let on_focus = Rc::clone(on_action);
        let input = if grid.page_input_focused {
            TextInput::editing(&grid.page_input)
        } else {
            TextInput::new(cur_page.to_string())
        };
        input
            .render("db-page-input", 44.0, p)
            .on_click(move |_, window, cx| {
                on_focus(DataGridAction::FocusPageInput, window, cx);
            })
    };

    let page_label = total_pages.map_or_else(String::new, |tp| format!("of {tp}"));

    let mut page_size_row = div()
        .h(px(24.0))
        .p(px(2.0))
        .rounded(px(6.0))
        .bg(p.input)
        .border_1()
        .border_color(border_subtle)
        .flex()
        .items_center()
        .gap(px(1.0));
    for size in PAGE_SIZE_OPTIONS {
        let selected = grid.page.page_size == size;
        let on_ps = Rc::clone(on_action);
        page_size_row = page_size_row.child(
            div()
                .id(("db-page-size", size))
                .px(px(6.0))
                .h_full()
                .rounded(px(4.0))
                .flex()
                .items_center()
                .font_family("JetBrains Mono")
                .text_size(px(10.5))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .cursor_pointer()
                .bg(if selected {
                    p.elevated
                } else {
                    gpui::transparent_black()
                })
                .text_color(if selected { p.text } else { p.text_muted })
                .hover(|s| s.bg(p.hover).text_color(p.text))
                .on_click(move |_, window, cx| {
                    on_ps(DataGridAction::ChangePageSize(size), window, cx);
                })
                .child(size.to_string()),
        );
    }

    let filter_box = {
        let on_focus = Rc::clone(on_action);
        let on_mode = Rc::clone(on_action);
        let on_clear = Rc::clone(on_action);
        let placeholder = match grid.filter.mode {
            FilterMode::Local => "Filter rows… (col:val)",
            FilterMode::ServerWhere => "WHERE expr… (Enter)",
        };
        let input = if grid.filter.focused {
            TextInput::editing(&grid.filter.input).placeholder(placeholder)
        } else {
            TextInput::new(grid.filter.input.text()).placeholder(placeholder)
        };
        let is_where = grid.filter.mode == FilterMode::ServerWhere;
        div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(
                input
                    .render("db-grid-filter-input", 190.0, p)
                    .on_click(move |_, window, cx| {
                        on_focus(DataGridAction::FocusFilterInput, window, cx);
                    }),
            )
            .child(
                div()
                    .id("db-filter-mode-btn")
                    .h(px(24.0))
                    .px(px(6.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(if is_where { p.focus } else { p.border })
                    .bg(if is_where {
                        p.accent.subtle_bg
                    } else {
                        p.input
                    })
                    .text_size(px(10.5))
                    .text_color(if is_where {
                        p.accent.subtle_fg
                    } else {
                        p.text_muted
                    })
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .on_click(move |_, window, cx| {
                        on_mode(DataGridAction::ToggleFilterMode, window, cx);
                    })
                    .child("WHERE"),
            )
            .when(
                !grid.filter.input.text().is_empty() || grid.filter.active_server_where.is_some(),
                |d| {
                    d.child(
                        div()
                            .id("db-filter-clear")
                            .w(px(22.0))
                            .h(px(22.0))
                            .rounded(px(4.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .on_click(move |_, window, cx| {
                                on_clear(DataGridAction::ClearFilter, window, cx);
                            })
                            .child(render_grid_close_icon(p.text_muted)),
                    )
                },
            )
    };

    let editable = grid.is_editable();
    let pending_count = grid.pending.change_count();
    let on_add = Rc::clone(on_action);
    let on_del = Rc::clone(on_action);
    let on_rev = Rc::clone(on_action);
    let on_prev_sql = Rc::clone(on_action);
    let on_sub = Rc::clone(on_action);
    let on_insp = Rc::clone(on_action);
    let on_exp = Rc::clone(on_action);

    let toolbar_btn = |id: &'static str, label: &'static str, accent: bool| {
        div()
            .id(id)
            .h(px(24.0))
            .px(px(8.0))
            .rounded(px(5.0))
            .border_1()
            .border_color(if accent {
                p.primary.border.opacity(0.45)
            } else {
                gpui::transparent_black()
            })
            .bg(if accent {
                p.primary.subtle_bg
            } else {
                gpui::transparent_black()
            })
            .flex()
            .items_center()
            .gap(px(4.0))
            .text_size(px(11.5))
            .font_weight(if accent {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .text_color(if accent {
                p.primary.subtle_fg
            } else {
                p.text_secondary
            })
            .cursor_pointer()
            .hover(move |s| {
                s.bg(if accent { p.primary.subtle_bg } else { p.hover })
                    .text_color(p.text)
            })
            .child(label)
    };

    let mut dml_group = div().flex().items_center().gap(px(2.0));
    if editable {
        dml_group = dml_group
            .child(
                toolbar_btn("db-add-row", "+ Add", false).on_click(move |_, window, cx| {
                    on_add(DataGridAction::AddRow, window, cx);
                }),
            )
            .child(
                toolbar_btn("db-del-row", "− Del", false).on_click(move |_, window, cx| {
                    on_del(DataGridAction::DeleteSelectedRows, window, cx);
                }),
            );
        if pending_count > 0 {
            dml_group = dml_group
                .child(toolbar_btn("db-preview-sql-btn", "SQL", false).on_click(
                    move |_, window, cx| {
                        on_prev_sql(DataGridAction::TogglePreviewSql, window, cx);
                    },
                ))
                .child(
                    Button::ghost("Revert", PluginVariant::Warning)
                        .render("db-revert-btn", p)
                        .on_click(move |_, window, cx| {
                            on_rev(DataGridAction::RevertAll, window, cx);
                        }),
                )
                .child(
                    Button::new(format!("Submit ({pending_count})"), PluginVariant::Primary)
                        .render("db-submit-btn", p)
                        .on_click(move |_, window, cx| {
                            on_sub(DataGridAction::RequestSubmitChanges, window, cx);
                        }),
                );
        }
    } else {
        dml_group = dml_group.child(Badge::new("READ-ONLY", PluginVariant::Muted).render(p));
    }

    let mut export_wrap = div().relative().flex_none().child(
        toolbar_btn("db-export-btn", "Export", false)
            .child(render_grid_nav_icon(GridNavIcon::ChevronDown, p.text_muted))
            .on_click(move |_, window, cx| {
                on_exp(DataGridAction::ToggleExportMenu, window, cx);
            }),
    );
    if export_menu_open {
        export_wrap = export_wrap.child(render_export_popover(grid, p, on_action));
    }

    div()
        .w_full()
        .min_h(px(34.0))
        .flex_none()
        .px(px(10.0))
        .py(px(5.0))
        .bg(surface_island)
        .border_b_1()
        .border_color(border_subtle)
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .font_family("JetBrains Mono")
                        .text_size(px(10.5))
                        .text_color(p.text_muted)
                        .child(timing),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_secondary)
                        .child(rows_summary),
                )
                .child(div().w(px(1.0)).h(px(14.0)).bg(border_subtle))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .child(page_btn("db-page-first", GridNavIcon::First, has_prev, 1))
                        .child(page_btn(
                            "db-page-prev",
                            GridNavIcon::Prev,
                            has_prev,
                            cur_page.saturating_sub(1).max(1),
                        ))
                        .child(page_field)
                        .children((!page_label.is_empty()).then(|| {
                            div()
                                .px(px(2.0))
                                .text_size(px(11.0))
                                .text_color(p.text_muted)
                                .child(page_label)
                        }))
                        .child(page_btn(
                            "db-page-next",
                            GridNavIcon::Next,
                            has_next,
                            cur_page + 1,
                        ))
                        .children(total_pages.map(|last| {
                            page_btn("db-page-last", GridNavIcon::Last, cur_page < last, last)
                        })),
                )
                .child(page_size_row),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(filter_box)
                .child(div().w(px(1.0)).h(px(14.0)).mx(px(2.0)).bg(border_subtle))
                .child(dml_group)
                .child(toolbar_btn("db-inspect-btn", "Inspect", false).on_click(
                    move |_, window, cx| {
                        on_insp(DataGridAction::ToggleInspector, window, cx);
                    },
                ))
                .child({
                    let on_send_agent = Rc::clone(on_action);
                    let label = if is_explain {
                        "Send EXPLAIN to Agent"
                    } else {
                        "Send to Agent"
                    };
                    toolbar_btn("db-send-agent-btn", label, true).on_click(move |_, window, cx| {
                        on_send_agent(DataGridAction::SendResultToAgent, window, cx);
                    })
                })
                .child(export_wrap),
        )
}

#[derive(Clone, Copy)]
enum GridNavIcon {
    First,
    Prev,
    Next,
    Last,
    ChevronDown,
}

fn render_grid_nav_icon(kind: GridNavIcon, color: gpui::Hsla) -> AnyElement {
    crate::dock::project_icons::vector_icon(11.0, 11.0, move |ox, oy, window| {
        let segs: &[&[(f32, f32)]] = match kind {
            GridNavIcon::First => &[
                &[(3.0, 2.5), (3.0, 8.5)],
                &[(8.0, 2.5), (5.0, 5.5), (8.0, 8.5)],
            ],
            GridNavIcon::Prev => &[&[(7.2, 2.5), (4.0, 5.5), (7.2, 8.5)]],
            GridNavIcon::Next => &[&[(3.8, 2.5), (7.0, 5.5), (3.8, 8.5)]],
            GridNavIcon::Last => &[
                &[(3.0, 2.5), (6.0, 5.5), (3.0, 8.5)],
                &[(8.0, 2.5), (8.0, 8.5)],
            ],
            GridNavIcon::ChevronDown => &[&[(2.6, 4.0), (5.5, 7.0), (8.4, 4.0)]],
        };
        crate::dock::project_icons::stroke_segments(window, 1.3, color, segs, ox, oy);
    })
}

fn render_export_popover(
    grid: &DataGridState,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> Stateful<Div> {
    let has_selection = grid.selection.selected_rect().is_some();
    let scope = if has_selection {
        ExportScope::SelectedRows
    } else if grid.visible_rows.len() == grid.page.rows.len() {
        ExportScope::CurrentPage
    } else {
        ExportScope::FilteredRows
    };

    let mut menu = div()
        .id("db-export-popover")
        .absolute()
        .right(px(0.0))
        .top(px(28.0))
        .w(px(240.0))
        .p(px(6.0))
        .rounded(px(8.0))
        .bg(p.elevated)
        .border_1()
        .border_color(p.border)
        .shadow_lg()
        .occlude()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .px(px(6.0))
                .py(px(2.0))
                .text_size(px(10.5))
                .text_color(p.text_muted)
                .child(format!("Scope: {}", scope.label())),
        );

    for format in ExportFormat::ALL {
        menu = menu.child(render_export_format_row(format, scope, p, on_action));
    }

    menu
}

fn render_export_format_row(
    format: ExportFormat,
    scope: ExportScope,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> Div {
    let on_clip = Rc::clone(on_action);
    let on_file = Rc::clone(on_action);
    div()
        .h(px(24.0))
        .px(px(6.0))
        .rounded(px(4.0))
        .flex()
        .items_center()
        .justify_between()
        .text_size(px(11.5))
        .text_color(p.text)
        .child(format.label())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    div()
                        .id(("db-exp-clip", format as usize))
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .text_size(px(10.5))
                        .text_color(p.accent.subtle_fg)
                        .bg(p.accent.subtle_bg)
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .on_click(move |_, window, cx| {
                            on_clip(
                                DataGridAction::RunExport {
                                    format,
                                    scope,
                                    to_file: false,
                                },
                                window,
                                cx,
                            );
                        })
                        .child("Copy"),
                )
                .child(
                    div()
                        .id(("db-exp-file", format as usize))
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .text_size(px(10.5))
                        .text_color(p.primary.subtle_fg)
                        .bg(p.primary.subtle_bg)
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .on_click(move |_, window, cx| {
                            on_file(
                                DataGridAction::RunExport {
                                    format,
                                    scope,
                                    to_file: true,
                                },
                                window,
                                cx,
                            );
                        })
                        .child("File…"),
                ),
        )
}

fn render_sticky_header(
    grid: &DataGridState,
    theme: &KovaTheme,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> Div {
    let header_bg = hsla_from_rgba(theme.surfaces().tab_active);
    let island_bg = hsla_from_rgba(theme.surfaces().island);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);

    let total_w = grid.columns_total_width();
    let mut cols_strip = div()
        .h_full()
        .w(px(total_w))
        .ml(px(-grid.horizontal_scroll_px))
        .flex_none()
        .flex()
        .items_center();

    for (col_idx, col) in grid.page.columns.iter().enumerate() {
        cols_strip = cols_strip.child(render_column_header_cell(
            col_idx,
            col,
            grid,
            border_subtle,
            p,
            on_action,
        ));
    }

    div()
        .w_full()
        .h(px(GRID_HEADER_HEIGHT_PX))
        .flex_none()
        .bg(header_bg)
        .border_b_1()
        .border_color(border_subtle)
        .flex()
        .items_center()
        .child(
            div()
                .w(px(GRID_ROW_NUMBER_WIDTH_PX))
                .h_full()
                .flex_none()
                .px(px(6.0))
                .bg(island_bg)
                .border_r_1()
                .border_color(border_subtle)
                .flex()
                .items_center()
                .justify_end()
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_muted)
                .child("#"),
        )
        .child(
            div()
                .flex_1()
                .h_full()
                .min_w(px(0.0))
                .overflow_hidden()
                .child(cols_strip),
        )
}

fn render_column_header_cell(
    col_idx: usize,
    col: &GridColumnMeta,
    grid: &DataGridState,
    border_subtle: gpui::Hsla,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> Stateful<Div> {
    let width = grid
        .column_widths
        .get(col_idx)
        .copied()
        .unwrap_or(GRID_COL_DEFAULT_WIDTH_PX);
    let sort_info = grid
        .sort_specs
        .iter()
        .enumerate()
        .find(|(_, s)| s.column_index == col_idx)
        .map(|(priority, s)| (priority + 1, s.direction));
    let on_sort = Rc::clone(on_action);
    let resize_handle = render_column_resize_handle(col_idx, p, on_action);

    let mut left = div()
        .flex_1()
        .min_w(px(0.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .overflow_hidden()
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .whitespace_nowrap()
                .child(col.name.clone()),
        );
    if col.is_primary_key {
        left = left.child(Badge::new("PK", PluginVariant::Warning).render(p));
    }
    if col.is_foreign_key {
        left = left.child(Badge::new("FK", PluginVariant::Accent).render(p));
    }

    let mut right = div().flex_none().flex().items_center().gap(px(4.0)).child(
        div()
            .text_size(px(10.0))
            .text_color(p.text_muted)
            .whitespace_nowrap()
            .child(col.data_type.clone()),
    );
    if let Some((priority, dir)) = sort_info {
        let label = if grid.sort_specs.len() > 1 {
            format!("{priority}{}", dir.glyph())
        } else {
            dir.glyph().to_owned()
        };
        right = right.child(
            div()
                .text_size(px(10.5))
                .font_weight(FontWeight::BOLD)
                .text_color(p.focus)
                .child(label),
        );
    }

    div()
        .id(("db-col-hdr", col_idx))
        .relative()
        .w(px(width))
        .h_full()
        .flex_none()
        .px(px(8.0))
        .border_r_1()
        .border_color(border_subtle)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(4.0))
        .overflow_hidden()
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .on_click(move |event: &ClickEvent, window, cx| {
            on_sort(
                DataGridAction::ToggleSort {
                    col_idx,
                    multi: event.modifiers().shift,
                },
                window,
                cx,
            );
        })
        .child(left)
        .child(right)
        .child(resize_handle)
}

fn render_column_resize_handle(
    col_idx: usize,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> Stateful<Div> {
    let on_fit = Rc::clone(on_action);
    let on_resize = Rc::clone(on_action);
    div()
        .id(("db-col-resize", col_idx))
        .absolute()
        .right(px(0.0))
        .top(px(0.0))
        .w(px(GRID_COL_RESIZE_HANDLE_PX))
        .h_full()
        .cursor_col_resize()
        .hover(|s| s.bg(p.focus.opacity(0.6)))
        .on_mouse_down(
            MouseButton::Left,
            move |event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                on_resize(
                    DataGridAction::StartColumnResize {
                        col_idx,
                        mouse_x: f32::from(event.position.x),
                    },
                    window,
                    cx,
                );
            },
        )
        .on_click(move |event: &ClickEvent, window, cx| {
            cx.stop_propagation();
            if event.click_count() >= 2 {
                on_fit(DataGridAction::AutoFitColumn(col_idx), window, cx);
            }
        })
}

/// Renders one virtualized row inside `gpui::uniform_list` (`24.0 px` fixed height).
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "single virtualized row element with pinned row number and horizontally scrolled cells"
)]
pub fn render_grid_row(
    vis_row: usize,
    grid: &DataGridState,
    theme: &KovaTheme,
    on_action: &DataGridActionHandler,
) -> AnyElement {
    let p = ControlPalette::from_theme(theme);
    let island_bg = hsla_from_rgba(theme.surfaces().island);
    let editor_bg = hsla_from_rgba(theme.surfaces().editor);
    let selection_bg = hsla_from_rgba(theme.editor().selection);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);
    let git_added = hsla_from_rgba(theme.gutter().git_added);
    let git_modified = hsla_from_rgba(theme.gutter().git_modified);
    let syn_num = hsla_from_rgba(theme.tokens().syntax.number.fg);
    let syn_bool = hsla_from_rgba(theme.tokens().syntax.boolean.fg);
    let syn_prop = hsla_from_rgba(theme.tokens().syntax.property.fg);

    let Some(&row_ref) = grid.visible_rows.get(vis_row) else {
        return div().h(px(GRID_ROW_HEIGHT_PX)).into_any_element();
    };
    let is_deleted = grid.pending.is_row_deleted(row_ref);
    let is_inserted = matches!(row_ref, GridRowRef::Inserted(_));

    let row_bg = if is_deleted {
        p.danger.subtle_bg
    } else if vis_row % 2 == 1 {
        island_bg.opacity(0.45)
    } else {
        editor_bg
    };

    let row_label = match row_ref {
        GridRowRef::Existing(base_row) => {
            let offset = (grid.page.page.saturating_sub(1)) * grid.page.page_size;
            (offset + base_row + 1).to_string()
        }
        GridRowRef::Inserted(ins_idx) => format!("+{}", ins_idx + 1),
    };

    let mut gutter_cell = div()
        .w(px(GRID_ROW_NUMBER_WIDTH_PX))
        .h_full()
        .flex_none()
        .px(px(6.0))
        .bg(island_bg)
        .border_r_1()
        .border_color(border_subtle)
        .flex()
        .items_center()
        .justify_end()
        .font_family("JetBrains Mono")
        .text_size(px(10.5))
        .text_color(if is_deleted {
            p.danger.subtle_fg
        } else if is_inserted {
            git_added
        } else {
            p.text_muted
        });
    if is_inserted {
        gutter_cell = gutter_cell.border_l_2().border_color(git_added);
    } else if is_deleted {
        gutter_cell = gutter_cell.border_l_2().border_color(p.danger.border);
    }
    gutter_cell = gutter_cell.child(row_label);

    let total_w = grid.columns_total_width();
    let mut cells_strip = div()
        .h_full()
        .w(px(total_w))
        .ml(px(-grid.horizontal_scroll_px))
        .flex_none()
        .flex()
        .items_center();

    for (col_idx, col) in grid.page.columns.iter().enumerate() {
        let width = grid
            .column_widths
            .get(col_idx)
            .copied()
            .unwrap_or(GRID_COL_DEFAULT_WIDTH_PX);
        let is_selected = grid.selection.is_selected(vis_row, col_idx);
        let is_focused = grid.selection.is_focused(vis_row, col_idx);
        let is_dirty = grid.pending.is_cell_dirty(row_ref, col_idx);
        let is_editing = grid
            .inline_editor
            .as_ref()
            .is_some_and(|e| e.row_ref == row_ref && e.col_idx == col_idx);

        if is_editing && let Some(editor) = &grid.inline_editor {
            let input_el = TextInput::editing(&editor.input).render(
                ("db-inline-cell-edit", vis_row * 1024 + col_idx),
                width,
                &p,
            );
            cells_strip = cells_strip.child(
                div()
                    .w(px(width))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .child(input_el),
            );
            continue;
        }

        let is_default_placeholder = grid.is_inserted_default(row_ref, col_idx);
        let val = grid.cell_value(row_ref, col_idx);
        let is_null = !is_default_placeholder && val.is_null();
        let align_right = col.is_numeric || val.is_numeric();

        let (text, fg_color, use_mono) = if is_default_placeholder {
            ("<DEFAULT>".to_owned(), p.text_muted, true)
        } else {
            let text = val.display_compact();
            let (fg, mono) = match &val {
                DbValue::Null | DbValue::Bytes(_) => (p.text_muted, true),
                DbValue::Bool(_) => (syn_bool, true),
                DbValue::Int(_) | DbValue::Float(_) | DbValue::Decimal(_) => (syn_num, true),
                DbValue::Json(_) => (syn_prop, true),
                DbValue::Timestamp(_) | DbValue::Uuid(_) => (p.text_secondary, true),
                DbValue::Text(_) => (p.text, false),
            };
            (text, fg, mono)
        };

        let cell_bg = if is_selected {
            selection_bg
        } else if is_dirty {
            p.warning.subtle_bg
        } else if is_null {
            island_bg.opacity(0.65)
        } else {
            row_bg
        };

        let on_left_click = Rc::clone(on_action);
        let on_right_click = Rc::clone(on_action);
        let mut cell = div()
            .id(("db-cell", vis_row * 1024 + col_idx))
            .w(px(width))
            .h_full()
            .flex_none()
            .px(px(8.0))
            .bg(cell_bg)
            .border_r_1()
            .border_color(if is_focused { p.focus } else { border_subtle })
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(12.0))
            .text_color(if is_deleted {
                p.danger.subtle_fg
            } else {
                fg_color
            })
            .on_click(move |event: &ClickEvent, window, cx| {
                if event.click_count() >= 2 {
                    on_left_click(
                        DataGridAction::StartInlineEdit { vis_row, col_idx },
                        window,
                        cx,
                    );
                } else {
                    on_left_click(
                        DataGridAction::SelectCell {
                            vis_row,
                            col_idx,
                            extend: event.modifiers().shift,
                        },
                        window,
                        cx,
                    );
                }
            })
            .on_mouse_down(
                MouseButton::Right,
                move |event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    on_right_click(
                        DataGridAction::OpenCellContextMenu {
                            vis_row,
                            col_idx,
                            position: event.position,
                        },
                        window,
                        cx,
                    );
                },
            );

        if is_focused {
            cell = cell.border_1().border_color(p.focus);
        } else if is_dirty {
            cell = cell.border_l_2().border_color(git_modified);
        }
        if align_right && !is_null && !is_default_placeholder {
            cell = cell.justify_end();
        }
        if use_mono {
            cell = cell.font_family("JetBrains Mono");
        }
        if is_null || is_default_placeholder {
            cell = cell.italic();
        }
        if is_deleted {
            cell = cell.line_through();
        }

        cells_strip = cells_strip.child(cell.child(text));
    }

    div()
        .id(("db-row", vis_row))
        .w_full()
        .h(px(GRID_ROW_HEIGHT_PX))
        .flex()
        .items_center()
        .bg(row_bg)
        .border_b_1()
        .border_color(border_subtle)
        .child(gutter_cell)
        .child(
            div()
                .flex_1()
                .h_full()
                .min_w(px(0.0))
                .overflow_hidden()
                .child(cells_strip),
        )
        .into_any_element()
}

fn render_horizontal_scrollbar(
    grid: &DataGridState,
    theme: &KovaTheme,
    on_action: &DataGridActionHandler,
) -> Option<Div> {
    let max_scroll = grid.max_horizontal_scroll();
    if max_scroll <= 1.0 {
        return None;
    }
    let total = grid.columns_total_width().max(1.0);
    let viewport = (grid.viewport_width_px - GRID_ROW_NUMBER_WIDTH_PX).max(120.0);
    let thumb_ratio = (viewport / total).clamp(0.1, 1.0);
    let scroll_ratio = (grid.horizontal_scroll_px / max_scroll).clamp(0.0, 1.0);
    let track_w = viewport;
    let thumb_w = (track_w * thumb_ratio).max(28.0);
    let thumb_left = (track_w - thumb_w) * scroll_ratio;

    let thumb_bg = hsla_from_rgba(theme.surfaces().scrollbar_thumb);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);
    let on_left = Rc::clone(on_action);
    let on_right = Rc::clone(on_action);

    Some(
        div()
            .h(px(12.0))
            .w_full()
            .flex_none()
            .border_t_1()
            .border_color(border_subtle)
            .flex()
            .items_center()
            .child(
                div()
                    .id("db-hscroll-left")
                    .w(px(GRID_ROW_NUMBER_WIDTH_PX))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(9.0))
                    .text_color(hsla_from_rgba(theme.text().muted))
                    .cursor_pointer()
                    .on_click(move |_, window, cx| {
                        on_left(DataGridAction::ScrollHorizontal(-160.0), window, cx);
                    })
                    .child("◀"),
            )
            .child(
                div()
                    .id("db-hscroll-track")
                    .relative()
                    .flex_1()
                    .h_full()
                    .cursor_pointer()
                    .on_click(move |_, window, cx| {
                        on_right(DataGridAction::ScrollHorizontal(160.0), window, cx);
                    })
                    .child(
                        div()
                            .absolute()
                            .left(px(thumb_left))
                            .top(px(2.0))
                            .w(px(thumb_w))
                            .h(px(7.0))
                            .rounded(px(3.5))
                            .bg(thumb_bg),
                    ),
            ),
    )
}

#[allow(
    clippy::too_many_lines,
    reason = "self-contained side Value Inspector drawer with mode tabs, syntax tokens, and edit actions"
)]
fn render_value_inspector(
    grid: &DataGridState,
    theme: &KovaTheme,
    p: &ControlPalette,
    on_action: &DataGridActionHandler,
) -> Div {
    let insp = &grid.inspector;
    let editor_bg = hsla_from_rgba(theme.surfaces().editor);
    let code_bg = hsla_from_rgba(theme.surfaces().input);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);
    let syn_prop = hsla_from_rgba(theme.tokens().syntax.property.fg);
    let syn_str = hsla_from_rgba(theme.tokens().syntax.string.fg);
    let syn_num = hsla_from_rgba(theme.tokens().syntax.number.fg);
    let syn_bool = hsla_from_rgba(theme.tokens().syntax.boolean.fg);
    let syn_punct = hsla_from_rgba(theme.tokens().syntax.punctuation.fg);

    let on_close = Rc::clone(on_action);
    let on_wrap = Rc::clone(on_action);
    let on_focus = Rc::clone(on_action);
    let on_apply = Rc::clone(on_action);
    let on_null = Rc::clone(on_action);
    let on_copy_fmt = Rc::clone(on_action);
    let on_copy_min = Rc::clone(on_action);

    let header = div()
        .w_full()
        .px(px(10.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(border_subtle)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(format!(
                            "{} · Row #{}",
                            insp.column_name, insp.display_row_num
                        )),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(p.text_muted)
                        .child(format!("{} · {}", insp.data_type, insp.size_summary())),
                ),
        )
        .child(
            div()
                .id("db-insp-close")
                .w(px(22.0))
                .h(px(22.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_click(move |_, window, cx| {
                    on_close(DataGridAction::CloseInspector, window, cx);
                })
                .child(render_grid_close_icon(p.text_muted)),
        );

    let mode_btn = |id: &'static str, label: &'static str, mode: InspectorMode| {
        let active = insp.mode == mode;
        let on_m = Rc::clone(on_action);
        div()
            .id(id)
            .px(px(7.0))
            .py(px(3.0))
            .rounded(px(4.0))
            .text_size(px(11.0))
            .bg(if active {
                p.primary.subtle_bg
            } else {
                gpui::transparent_black()
            })
            .text_color(if active {
                p.primary.subtle_fg
            } else {
                p.text_muted
            })
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .on_click(move |_, window, cx| {
                on_m(DataGridAction::SetInspectorMode(mode), window, cx);
            })
            .child(label)
    };

    let mode_bar = div()
        .w_full()
        .px(px(10.0))
        .py(px(4.0))
        .border_b_1()
        .border_color(border_subtle)
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(mode_btn(
                    "db-insp-pretty",
                    "Pretty JSON",
                    InspectorMode::PrettyJson,
                ))
                .child(mode_btn("db-insp-raw", "Raw Text", InspectorMode::RawText))
                .child(mode_btn("db-insp-hex", "Hex Dump", InspectorMode::HexDump)),
        )
        .child(
            div()
                .id("db-insp-wrap")
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .text_size(px(10.5))
                .bg(if insp.word_wrap {
                    p.accent.subtle_bg
                } else {
                    gpui::transparent_black()
                })
                .text_color(if insp.word_wrap {
                    p.accent.subtle_fg
                } else {
                    p.text_muted
                })
                .cursor_pointer()
                .on_click(move |_, window, cx| {
                    on_wrap(DataGridAction::ToggleInspectorWrap, window, cx);
                })
                .child("Wrap"),
        );

    let mut content_area = div()
        .id("db-insp-editor-area")
        .flex_1()
        .w_full()
        .min_h(px(0.0))
        .p(px(8.0))
        .bg(code_bg)
        .border_1()
        .border_color(if insp.editor_focused {
            p.focus
        } else {
            border_subtle
        })
        .rounded(px(5.0))
        .font_family("JetBrains Mono")
        .text_size(px(11.5))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(1.5))
        .on_click(move |_, window, cx| {
            on_focus(DataGridAction::FocusInspectorEditor, window, cx);
        });

    if insp.is_null && insp.text_lines.iter().all(String::is_empty) {
        content_area = content_area.child(div().italic().text_color(p.text_muted).child("NULL"));
    } else if insp.mode == InspectorMode::PrettyJson && !insp.editor_focused {
        for line in &insp.text_lines {
            let tokens = tokenize_json_for_highlight(line);
            let mut line_row = div().flex().flex_wrap().items_center();
            if tokens.is_empty() {
                line_row = line_row.child(" ");
            } else {
                for (kind, text) in tokens {
                    let color = match kind {
                        JsonTokenKind::Key => syn_prop,
                        JsonTokenKind::String => syn_str,
                        JsonTokenKind::Number => syn_num,
                        JsonTokenKind::Boolean => syn_bool,
                        JsonTokenKind::Punctuation => syn_punct,
                        JsonTokenKind::Plain => p.text,
                    };
                    line_row = line_row.child(div().text_color(color).child(text));
                }
            }
            content_area = content_area.child(line_row);
        }
    } else {
        for (idx, line) in insp.text_lines.iter().enumerate() {
            let mut row = div().flex().items_center().text_color(p.text);
            if insp.editor_focused && idx == insp.cursor_line {
                let byte = byte_idx_at_char(line, insp.cursor_col);
                let (before, after) = line.split_at(byte);
                row = row
                    .child(before.to_owned())
                    .child(div().w(px(1.5)).h(px(14.0)).bg(p.caret))
                    .child(after.to_owned());
            } else if line.is_empty() {
                row = row.child(" ");
            } else {
                row = row.child(line.clone());
            }
            content_area = content_area.child(row);
        }
    }

    let mut body = div()
        .flex_1()
        .w_full()
        .min_h(px(0.0))
        .p(px(8.0))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(content_area);

    if let Some(err) = &insp.validation_error {
        body = body.child(
            div()
                .text_size(px(11.0))
                .text_color(p.error)
                .child(err.clone()),
        );
    }

    let mut footer = div()
        .w_full()
        .px(px(10.0))
        .py(px(6.0))
        .border_t_1()
        .border_color(border_subtle)
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    Button::new("Copy Formatted", PluginVariant::Muted)
                        .render("db-insp-copy-fmt", p)
                        .on_click(move |_, window, cx| {
                            on_copy_fmt(DataGridAction::CopyInspectorFormatted, window, cx);
                        }),
                )
                .children(insp.minified_copy_text().map(|_| {
                    Button::ghost("Copy Minified", PluginVariant::Muted)
                        .render("db-insp-copy-min", p)
                        .on_click(move |_, window, cx| {
                            on_copy_min(DataGridAction::CopyInspectorMinified, window, cx);
                        })
                })),
        );

    if insp.editable && insp.mode != InspectorMode::HexDump {
        footer = footer.child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    Button::ghost("Set NULL", PluginVariant::Warning)
                        .render("db-insp-null", p)
                        .on_click(move |_, window, cx| {
                            on_null(DataGridAction::SetInspectorNull, window, cx);
                        }),
                )
                .child(
                    Button::new("Apply to Cell", PluginVariant::Primary)
                        .render("db-insp-apply", p)
                        .on_click(move |_, window, cx| {
                            on_apply(DataGridAction::ApplyInspectorToCell, window, cx);
                        }),
                ),
        );
    }

    div()
        .w(px(insp
            .width_px
            .clamp(INSPECTOR_MIN_WIDTH_PX, INSPECTOR_MAX_WIDTH_PX)))
        .h_full()
        .flex_none()
        .bg(editor_bg)
        .flex()
        .flex_col()
        .child(header)
        .child(mode_bar)
        .child(body)
        .child(footer)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "data grid headless unit tests assert exact sorting, DML, JSON, and error slicing"
    )]

    use std::time::Instant;

    use super::*;
    use crate::database::DmlCommitSuccess;

    fn sample_cols() -> Vec<GridColumnMeta> {
        vec![
            GridColumnMeta {
                name: "id".to_owned(),
                data_type: "int8".to_owned(),
                nullable: false,
                is_primary_key: true,
                is_foreign_key: false,
                is_numeric: true,
            },
            GridColumnMeta {
                name: "status".to_owned(),
                data_type: "varchar(32)".to_owned(),
                nullable: false,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            },
            GridColumnMeta {
                name: "notes".to_owned(),
                data_type: "text".to_owned(),
                nullable: true,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            },
        ]
    }

    fn editable_page(
        rows: Vec<Vec<DbValue>>,
        total_rows: Option<u64>,
        has_more: bool,
    ) -> ResultSetPage {
        ResultSetPage {
            columns: sample_cols(),
            rows,
            total_rows,
            total_is_estimate: false,
            has_more,
            page: 1,
            page_size: 100,
            execution_ms: 12,
            fetch_ms: 2,
            editability: Editability::Editable {
                target_table: EditableTableRef {
                    schema: Some("public".to_owned()),
                    table: "orders".to_owned(),
                    pk_columns: vec!["id".to_owned()],
                },
            },
            source_sql: "SELECT id, status, notes FROM public.orders".to_owned(),
        }
    }

    #[test]
    fn handles_ten_thousand_rows_filter_and_sort_fast_with_nulls_last() {
        let mut rows = Vec::with_capacity(10_000);
        for i in 0..10_000_i64 {
            let status = if i % 3 == 0 { "paid" } else { "pending" };
            let notes = if i % 10 == 0 {
                DbValue::Null
            } else {
                DbValue::Text(format!("Note {}", 10_000 - i))
            };
            rows.push(vec![
                DbValue::Int(i),
                DbValue::Text(status.to_owned()),
                notes,
            ]);
        }
        let mut page = editable_page(rows, Some(10_000), false);
        page.page_size = 10_000;
        let start = Instant::now();
        let mut grid = DataGridState::from_page(page, DbEngine::PostgreSql, EnvironmentTag::Dev);
        grid.set_local_filter("status:paid");
        assert_eq!(grid.visible_rows.len(), 3334);

        let cmd = grid
            .toggle_sort(1, &DataSourceId("dev".to_owned()), 2, false)
            .expect("local sort allowed");
        assert!(cmd.is_none());
        let elapsed = start.elapsed();
        assert!(
            elapsed.as_millis() < 250,
            "10k filter+sort took unexpectedly long: {elapsed:?}"
        );

        // First visible row has non-null Note, last visible rows have NULL (`NULLS LAST`).
        let first_val = grid.cell_value(grid.visible_rows[0], 2);
        let last_val = grid.cell_value(*grid.visible_rows.last().unwrap(), 2);
        assert!(!first_val.is_null());
        assert!(last_val.is_null());

        // Desc also keeps NULLs last!
        grid.toggle_sort(1, &DataSourceId("dev".to_owned()), 2, false)
            .unwrap();
        assert!(!grid.cell_value(grid.visible_rows[0], 2).is_null());
        assert!(
            grid.cell_value(*grid.visible_rows.last().unwrap(), 2)
                .is_null()
        );

        // Third click clears sort.
        grid.toggle_sort(1, &DataSourceId("dev".to_owned()), 2, false)
            .unwrap();
        assert_eq!(grid.sort_specs.len(), 0);
    }

    #[test]
    fn multi_sort_and_server_sort_guard_work() {
        let rows = vec![
            vec![
                DbValue::Int(1),
                DbValue::Text("b".to_owned()),
                DbValue::Int(10),
            ],
            vec![
                DbValue::Int(2),
                DbValue::Text("a".to_owned()),
                DbValue::Int(20),
            ],
        ];
        let page = editable_page(rows, Some(500), true);
        let mut grid = DataGridState::from_page(page, DbEngine::PostgreSql, EnvironmentTag::Dev);
        assert!(grid.should_use_server_sort());

        let cmd = grid
            .toggle_sort(42, &DataSourceId("pg".to_owned()), 1, false)
            .expect("clean server sort");
        assert!(matches!(
            cmd,
            Some(DatabaseCommand::FetchPage { query_id: 42, .. })
        ));

        // Add shift+click secondary sort.
        let cmd2 = grid
            .toggle_sort(42, &DataSourceId("pg".to_owned()), 0, true)
            .expect("multi sort");
        assert!(matches!(cmd2, Some(DatabaseCommand::FetchPage { .. })));
        assert_eq!(grid.sort_specs.len(), 2);

        // Uncommitted edit blocks pagination and server sort.
        grid.apply_cell_edit(
            GridRowRef::Existing(0),
            1,
            DbValue::Text("shipped".to_owned()),
        )
        .unwrap();
        assert!(
            grid.toggle_sort(42, &DataSourceId("pg".to_owned()), 0, false)
                .is_err()
        );
        assert!(
            grid.request_page_change(42, &DataSourceId("pg".to_owned()), 2, 100)
                .is_err()
        );
    }

    #[test]
    fn build_dml_batch_never_interpolates_values_and_supports_all_dialects() {
        let rows = vec![
            vec![
                DbValue::Int(101),
                DbValue::Text("pending".to_owned()),
                DbValue::Text("old".to_owned()),
            ],
            vec![
                DbValue::Int(102),
                DbValue::Text("paid".to_owned()),
                DbValue::Null,
            ],
        ];
        let page = editable_page(rows, Some(2), false);
        let mut grid = DataGridState::from_page(page, DbEngine::PostgreSql, EnvironmentTag::Prod);

        // Inject SQL injection payload into edited cell — must become a bind parameter, NEVER SQL!
        let sqli = "'; DROP TABLE orders; --";
        grid.apply_cell_edit(GridRowRef::Existing(0), 1, DbValue::Text(sqli.to_owned()))
            .unwrap();
        grid.apply_cell_edit(GridRowRef::Existing(0), 2, DbValue::Null)
            .unwrap();

        let ins_vis = grid.add_inserted_row().unwrap();
        grid.apply_cell_edit(grid.visible_rows[ins_vis], 0, DbValue::Int(103))
            .unwrap();
        grid.apply_cell_edit(
            grid.visible_rows[ins_vis],
            1,
            DbValue::Text("new".to_owned()),
        )
        .unwrap();

        grid.selection.select_cell(1, 0, false);
        grid.delete_selected_rows().unwrap();

        let pg_stmts = grid.build_dml_batch().expect("valid pg batch");
        assert_eq!(pg_stmts.len(), 3);
        assert_eq!(pg_stmts[0].kind, DmlKind::Update);
        assert_eq!(
            pg_stmts[0].sql,
            "UPDATE \"public\".\"orders\" SET \"status\" = $1, \"notes\" = NULL WHERE \"id\" = $2;"
        );
        assert_eq!(
            pg_stmts[0].params,
            vec![SqlParam::Text(sqli.to_owned()), SqlParam::Int(101)]
        );
        assert!(!pg_stmts[0].sql.contains("DROP TABLE"));

        assert_eq!(pg_stmts[1].kind, DmlKind::Insert);
        assert_eq!(
            pg_stmts[1].sql,
            "INSERT INTO \"public\".\"orders\" (\"id\", \"status\") VALUES ($1, $2);"
        );

        assert_eq!(pg_stmts[2].kind, DmlKind::Delete);
        assert_eq!(
            pg_stmts[2].sql,
            "DELETE FROM \"public\".\"orders\" WHERE \"id\" = $1;"
        );

        // Check MySQL / MariaDB / SQLite placeholders and quoting.
        for (engine, expected_upd, expected_del) in [
            (
                DbEngine::MySql,
                "UPDATE `public`.`orders` SET `status` = ?, `notes` = NULL WHERE `id` = ?;",
                "DELETE FROM `public`.`orders` WHERE `id` = ?;",
            ),
            (
                DbEngine::MariaDb,
                "UPDATE `public`.`orders` SET `status` = ?, `notes` = NULL WHERE `id` = ?;",
                "DELETE FROM `public`.`orders` WHERE `id` = ?;",
            ),
            (
                DbEngine::Sqlite,
                "UPDATE \"public\".\"orders\" SET \"status\" = ?, \"notes\" = NULL WHERE \"id\" = ?;",
                "DELETE FROM \"public\".\"orders\" WHERE \"id\" = ?;",
            ),
        ] {
            grid.engine = engine;
            let stmts = grid.build_dml_batch().unwrap();
            assert_eq!(stmts[0].sql, expected_upd);
            assert_eq!(stmts[2].sql, expected_del);
        }
    }

    #[test]
    fn read_only_tables_block_edits_and_not_null_blocks_null() {
        let mut page = editable_page(
            vec![vec![
                DbValue::Int(1),
                DbValue::Text("ok".to_owned()),
                DbValue::Null,
            ]],
            Some(1),
            false,
        );
        page.editability = Editability::ReadOnly {
            reason: "Result has no primary key column in projection".to_owned(),
        };
        let mut readonly_grid =
            DataGridState::from_page(page, DbEngine::PostgreSql, EnvironmentTag::None);
        assert!(readonly_grid.start_inline_edit(0, 1).is_err());
        assert!(readonly_grid.add_inserted_row().is_err());
        assert!(matches!(
            readonly_grid.build_dml_batch(),
            Err(EditBlockedReason::ReadOnly(_))
        ));

        let mut writable_page = editable_page(
            vec![vec![
                DbValue::Int(1),
                DbValue::Text("ok".to_owned()),
                DbValue::Null,
            ]],
            Some(1),
            false,
        );
        writable_page.columns[1].nullable = false;
        let mut writable_grid =
            DataGridState::from_page(writable_page, DbEngine::PostgreSql, EnvironmentTag::None);
        assert!(writable_grid.set_cell_null(0, 1).is_err());
        assert!(writable_grid.set_cell_null(0, 2).is_ok());
    }

    #[test]
    fn selection_and_tsv_copy_work_for_single_and_multi_cell_rects() {
        let page = editable_page(
            vec![
                vec![
                    DbValue::Int(1),
                    DbValue::Text("a".to_owned()),
                    DbValue::Null,
                ],
                vec![
                    DbValue::Int(2),
                    DbValue::Text("b\tc".to_owned()),
                    DbValue::Text("x".to_owned()),
                ],
            ],
            Some(2),
            false,
        );
        let mut grid = DataGridState::from_page(page, DbEngine::PostgreSql, EnvironmentTag::None);
        grid.selection.select_cell(0, 1, false);
        assert_eq!(grid.copy_selection_text().as_deref(), Some("a"));

        grid.selection.move_cursor(1, 1, 2, 3, true);
        assert_eq!(grid.selection.selected_rect(), Some(((0, 1), (1, 2))));
        assert_eq!(grid.copy_selection_text().as_deref(), Some("a\t\nb\\tc\tx"));

        grid.selection.select_all(2, 3);
        assert_eq!(grid.selection.selected_rect(), Some(((0, 0), (1, 2))));
    }

    #[test]
    fn json_pretty_print_minify_and_hex_dump_work_without_deps() {
        let raw = "{\"id\":1,\"tags\":[\"a\",\"b\"],\"empty\":{},\"ok\":true}";
        let pretty = pretty_print_json(raw).expect("valid json");
        assert!(pretty.contains("{\n  \"id\": 1,\n  \"tags\": [\n"));
        assert!(pretty.contains("\"empty\": {}"));
        assert_eq!(minify_json(&pretty).as_deref(), Some(raw));
        assert!(pretty_print_json("{bad").is_none());

        let dump = format_hex_dump(&[0xDE, 0xAD, 0xBE, 0xEF, b'K', b'O', b'V', b'A', 0x00]);
        assert!(dump.starts_with("00000000  de ad be ef 4b 4f 56 41  00"));
        assert!(dump.ends_with("|....KOVA.|"));
    }

    #[test]
    fn error_snippet_slices_context_lines_and_utf8_column_offset() {
        let sql = "SELECT id,\n       customer_name,\n       zażółć\nFORM orders\nWHERE id = 1;\n";
        let snippet = extract_error_snippet(sql, Some(4), Some(1), None, 2);
        assert_eq!(snippet.resolved_line, Some(4));
        assert_eq!(snippet.resolved_column, Some(1));
        assert_eq!(snippet.lines.len(), 4);
        let err_line = snippet.lines.iter().find(|l| l.is_error_line).unwrap();
        assert_eq!(err_line.line_number, 4);
        assert_eq!(err_line.text, "FORM orders");
        assert_eq!(err_line.caret_col_offset, Some(0));

        // Position char fallback when line/column are None.
        let pos_snippet = extract_error_snippet(
            "SELECT *\nFROM zażółć\nWHERE x = 1",
            None,
            None,
            Some(15),
            1,
        );
        assert_eq!(pos_snippet.resolved_line, Some(2));
        assert_eq!(pos_snippet.resolved_column, Some(6));
    }

    #[test]
    fn model_preserves_pinned_tabs_and_preserves_pending_edits_on_dml_failure() {
        let mut model = DatabaseResultsModel::new();
        model.apply_event(DatabaseEvent::QueryStarted {
            query_id: 1,
            console_id: None,
            worktree_id: None,
            tab_title: "orders".to_owned(),
            source_id: DataSourceId("prod".to_owned()),
            source_name: "prod-pg".to_owned(),
            engine: DbEngine::PostgreSql,
            environment: EnvironmentTag::Prod,
            sql: "SELECT * FROM orders".to_owned(),
            editable_target: None,
            is_explain: false,
        });
        model.apply_event(DatabaseEvent::QuerySucceeded {
            query_id: 1,
            page: editable_page(
                vec![vec![
                    DbValue::Int(1),
                    DbValue::Text("open".to_owned()),
                    DbValue::Null,
                ]],
                Some(1),
                false,
            ),
        });
        model.toggle_pin(1);

        // Next query opens a new tab because tab 1 is pinned.
        model.apply_event(DatabaseEvent::QueryStarted {
            query_id: 2,
            console_id: None,
            worktree_id: None,
            tab_title: "users".to_owned(),
            source_id: DataSourceId("prod".to_owned()),
            source_name: "prod-pg".to_owned(),
            engine: DbEngine::PostgreSql,
            environment: EnvironmentTag::Prod,
            sql: "SELECT * FROM users".to_owned(),
            editable_target: None,
            is_explain: false,
        });
        assert_eq!(model.tabs.len(), 2);
        assert_eq!(model.active_tab_id, Some(2));

        // Edit tab 1 and simulate constraint error -> edits are preserved!
        model.select_tab(1);
        model
            .active_grid_mut()
            .unwrap()
            .apply_cell_edit(
                GridRowRef::Existing(0),
                1,
                DbValue::Text("bad_fk".to_owned()),
            )
            .unwrap();
        model.apply_event(DatabaseEvent::DmlBatchFinished {
            batch_id: 1,
            query_id: 1,
            outcome: Err(SqlErrorInfo {
                message: "violates foreign key constraint".to_owned(),
                sql_state: Some("23503".to_owned()),
                line: None,
                column: None,
                position_char: None,
                hint: None,
                detail: None,
                source_sql: String::new(),
                execution_ms: 4,
            }),
        });
        let grid = model.active_grid().unwrap();
        assert_eq!(grid.pending.change_count(), 1);
        assert!(grid.dml_error.is_some());

        // Simulate retry success -> edits committed and cleared.
        model.apply_event(DatabaseEvent::DmlBatchFinished {
            batch_id: 2,
            query_id: 1,
            outcome: Ok(DmlCommitSuccess {
                affected_rows: 1,
                execution_ms: 6,
                message: "Committed 1 change".to_owned(),
            }),
        });
        let grid_after = model.active_grid().unwrap();
        assert!(grid_after.pending.is_empty());
        assert_eq!(
            grid_after.cell_value(GridRowRef::Existing(0), 1),
            DbValue::Text("bad_fk".to_owned())
        );
    }
}
