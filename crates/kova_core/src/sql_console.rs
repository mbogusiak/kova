//! Headless SQL Query Console engine (`KOVA-068`): statement boundary parser,
//! caret/selection execution target resolver, transaction/execution state machine,
//! query history store, and schema-aware SQL completion resolver.
//!
//! Operates purely on plain UTF-8 SQL text with zero GPUI, `tokio`, or driver I/O
//! dependencies so 100% of domain logic is unit-tested in the headless core.

use std::collections::HashSet;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::WorktreeId;
use crate::completion::{
    CompletionProposal, CompletionProposalKind, CompletionSource, CompletionTriggerKind,
};

/// Default maximum number of entries kept in [`QueryHistoryStore`].
pub const DEFAULT_MAX_HISTORY: usize = 500;

/// Unique identifier for an open Query Console session/tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QueryConsoleId(pub u64);

/// Supported SQL database dialects for keyword suggestions and lexer rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum SqlDialect {
    /// `PostgreSQL`.
    #[default]
    PostgreSql,
    /// `MySQL`.
    MySql,
    /// `MariaDB`.
    MariaDb,
    /// `SQLite`.
    Sqlite,
}

impl SqlDialect {
    /// Returns a human-readable display name for UI badges and selectors.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::PostgreSql => "PostgreSQL",
            Self::MySql => "MySQL",
            Self::MariaDb => "MariaDB",
            Self::Sqlite => "SQLite",
        }
    }

    /// Returns dialect-specific SQL keywords in addition to ANSI SQL keywords.
    #[must_use]
    pub const fn dialect_keywords(self) -> &'static [&'static str] {
        match self {
            Self::PostgreSql => &[
                "ILIKE",
                "RETURNING",
                "CONFLICT",
                "DO NOTHING",
                "DO UPDATE",
                "JSONB",
                "TIMESTAMPTZ",
                "SERIAL",
                "BIGSERIAL",
                "LATERAL",
                "DISTINCT ON",
                "EXPLAIN ANALYZE",
                "VACUUM",
            ],
            Self::MySql | Self::MariaDb => &[
                "AUTO_INCREMENT",
                "STRAIGHT_JOIN",
                "SQL_CALC_FOUND_ROWS",
                "ON DUPLICATE KEY UPDATE",
                "REPLACE INTO",
                "SHOW TABLES",
                "SHOW DATABASES",
                "DESCRIBE",
                "EXPLAIN",
            ],
            Self::Sqlite => &[
                "PRAGMA",
                "AUTOINCREMENT",
                "WITHOUT ROWID",
                "STRICT",
                "ATTACH",
                "DETACH",
                "VACUUM",
                "EXPLAIN QUERY PLAN",
                "RETURNING",
            ],
        }
    }
}

/// Transaction commit policy for a Query Console tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TransactionMode {
    /// Every statement commits immediately unless wrapped in explicit `BEGIN`..`COMMIT`.
    #[default]
    Auto,
    /// Statements run inside an explicit transaction until `Commit` or `Rollback`.
    Manual,
}

impl TransactionMode {
    /// Returns the short UI label shown on the console header toggle.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Tx: Auto",
            Self::Manual => "Tx: Manual",
        }
    }

    /// Returns the opposite transaction mode.
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Auto => Self::Manual,
            Self::Manual => Self::Auto,
        }
    }
}

/// Active execution status of a Query Console tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ExecutionState {
    /// Console is idle with no completed run yet.
    #[default]
    Idle,
    /// A query with `execution_id` is currently running on the backend.
    Running {
        /// Monotonic execution identifier used to match events and cancel requests.
        execution_id: u64,
    },
    /// The last execution succeeded.
    LastSucceeded {
        /// Execution duration in milliseconds.
        duration_ms: u64,
        /// Returned or affected row count, if reported.
        row_count: Option<u64>,
    },
    /// The last execution failed with an engine error.
    LastFailed {
        /// Execution duration in milliseconds.
        duration_ms: u64,
        /// Diagnostic error message.
        message: String,
    },
    /// The last execution was cancelled by the user.
    LastCancelled,
}

/// Open dropdown menu inside a Query Console header bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConsoleDropdownKind {
    /// Data source selector popover.
    DataSource,
    /// Schema/database selector popover.
    Schema,
}

/// State machine for a single Query Console tab (or attached `.sql` script).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryConsoleState {
    /// Console session identifier.
    pub console_id: QueryConsoleId,
    /// Selected data source ID, if bound.
    pub source_id: Option<String>,
    /// Display name of the selected data source.
    pub source_name: Option<String>,
    /// Active schema/database name within the selected data source.
    pub schema: Option<String>,
    /// Dialect of the selected data source.
    pub dialect: SqlDialect,
    /// Commit mode (`Auto` vs `Manual`).
    pub tx_mode: TransactionMode,
    /// Whether an uncommitted manual transaction is open on the pinned session.
    pub in_transaction: bool,
    /// Number of statements executed in the current manual transaction.
    pub pending_tx_statements: usize,
    /// Current query execution state.
    pub execution_state: ExecutionState,
    /// Currently open header dropdown, if any.
    pub active_dropdown: Option<ConsoleDropdownKind>,
    /// `true` when attached to a workspace `.sql` file rather than a virtual console tab.
    pub is_attached_file: bool,
    /// Owning worktree identifier for per-worktree SQL console isolation (`KOVA-109`).
    pub worktree_id: Option<WorktreeId>,
}

impl QueryConsoleState {
    /// Creates a new [`QueryConsoleState`].
    #[must_use]
    pub const fn new(
        console_id: QueryConsoleId,
        source_id: Option<String>,
        source_name: Option<String>,
        schema: Option<String>,
        dialect: SqlDialect,
    ) -> Self {
        Self {
            console_id,
            source_id,
            source_name,
            schema,
            dialect,
            tx_mode: TransactionMode::Auto,
            in_transaction: false,
            pending_tx_statements: 0,
            execution_state: ExecutionState::Idle,
            active_dropdown: None,
            is_attached_file: false,
            worktree_id: None,
        }
    }

    /// Attaches the owning [`WorktreeId`] to this console state (`KOVA-109`).
    #[must_use]
    pub fn with_worktree_id(mut self, worktree_id: Option<WorktreeId>) -> Self {
        self.worktree_id = worktree_id;
        self
    }

    /// Updates the owning [`WorktreeId`] bound to this console tab (`KOVA-109`).
    pub fn set_worktree_id(&mut self, worktree_id: Option<WorktreeId>) {
        self.worktree_id = worktree_id;
    }

    /// Returns `true` when a data source is selected and no query is currently running.
    #[must_use]
    pub const fn can_run(&self) -> bool {
        self.source_id.is_some() && !matches!(self.execution_state, ExecutionState::Running { .. })
    }

    /// Returns `true` while a query is executing.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self.execution_state, ExecutionState::Running { .. })
    }

    /// Returns the active `execution_id` if a query is currently running.
    #[must_use]
    pub const fn running_execution_id(&self) -> Option<u64> {
        match self.execution_state {
            ExecutionState::Running { execution_id } => Some(execution_id),
            _ => None,
        }
    }

    /// Switches the bound data source, resetting schema and transaction state.
    pub fn set_source(
        &mut self,
        source_id: String,
        source_name: String,
        dialect: SqlDialect,
        default_schema: Option<String>,
    ) {
        self.source_id = Some(source_id);
        self.source_name = Some(source_name);
        self.dialect = dialect;
        self.schema = default_schema;
        self.in_transaction = false;
        self.pending_tx_statements = 0;
        self.active_dropdown = None;
    }

    /// Updates the active schema and closes any open header dropdown.
    pub fn set_schema(&mut self, schema: Option<String>) {
        self.schema = schema;
        self.active_dropdown = None;
    }

    /// Toggles between [`TransactionMode::Auto`] and [`TransactionMode::Manual`].
    pub fn toggle_tx_mode(&mut self) -> TransactionMode {
        self.tx_mode = self.tx_mode.toggled();
        if self.tx_mode == TransactionMode::Auto {
            self.in_transaction = false;
            self.pending_tx_statements = 0;
        }
        self.tx_mode
    }

    /// Marks `execution_id` as running.
    pub fn apply_started(&mut self, execution_id: u64) {
        self.execution_state = ExecutionState::Running { execution_id };
        self.active_dropdown = None;
    }

    /// Marks `execution_id` as succeeded; returns `false` if `execution_id` is stale.
    pub fn apply_finished(
        &mut self,
        execution_id: u64,
        duration_ms: u64,
        row_count: Option<u64>,
    ) -> bool {
        if matches!(
            self.execution_state,
            ExecutionState::Running { execution_id: active } if active != execution_id
        ) {
            return false;
        }
        self.execution_state = ExecutionState::LastSucceeded {
            duration_ms,
            row_count,
        };
        if self.tx_mode == TransactionMode::Manual {
            self.in_transaction = true;
            self.pending_tx_statements = self.pending_tx_statements.saturating_add(1);
        }
        true
    }

    /// Marks `execution_id` as failed; returns `false` if `execution_id` is stale.
    pub fn apply_failed(&mut self, execution_id: u64, duration_ms: u64, message: String) -> bool {
        if matches!(
            self.execution_state,
            ExecutionState::Running { execution_id: active } if active != execution_id
        ) {
            return false;
        }
        self.execution_state = ExecutionState::LastFailed {
            duration_ms,
            message,
        };
        true
    }

    /// Marks `execution_id` as cancelled; returns `false` if `execution_id` is stale.
    pub fn apply_cancelled(&mut self, execution_id: u64) -> bool {
        if matches!(
            self.execution_state,
            ExecutionState::Running { execution_id: active } if active != execution_id
        ) {
            return false;
        }
        self.execution_state = ExecutionState::LastCancelled;
        true
    }

    /// Synchronizes transaction mode and open-transaction status from backend events.
    pub const fn apply_transaction_state(&mut self, mode: TransactionMode, in_transaction: bool) {
        self.tx_mode = mode;
        self.in_transaction = in_transaction;
        if !in_transaction {
            self.pending_tx_statements = 0;
        }
    }

    /// Formats a compact status indicator string for the right side of the console header.
    #[must_use]
    pub fn status_label(&self, elapsed_running_ms: Option<u64>) -> String {
        match &self.execution_state {
            ExecutionState::Idle => String::new(),
            ExecutionState::Running { .. } => match elapsed_running_ms {
                Some(ms) => {
                    let tenths = (ms % 1_000) / 100;
                    format!("Running… {}.{}s", ms / 1_000, tenths)
                }
                None => "Running…".to_owned(),
            },
            ExecutionState::LastSucceeded {
                duration_ms,
                row_count,
            } => match row_count {
                Some(rows) => format!("✓ {rows} rows · {duration_ms} ms"),
                None => format!("✓ Done · {duration_ms} ms"),
            },
            ExecutionState::LastFailed { .. } => "✕ Error".to_owned(),
            ExecutionState::LastCancelled => "■ Cancelled".to_owned(),
        }
    }
}

/// Byte span and gutter line of one parsed top-level SQL statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlStatementSpan {
    /// Byte span from the first non-whitespace byte after the previous `;` through this `;` (or EOF).
    pub full_range: Range<usize>,
    /// Executable SQL byte span trimmed of leading comments/whitespace and trailing `;`/whitespace.
    pub exec_range: Range<usize>,
    /// 0-based line number of the first non-comment SQL token (for gutter `▶` placement).
    pub gutter_line: usize,
}

/// Resolved execution target for `Cmd+Enter` / `▶ Run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlExecutionTarget {
    /// Single statement covering the caret (or immediately preceding `;` on the same line).
    Statement(SqlStatementSpan),
    /// Non-empty editor selection split into one or more statements.
    Selection {
        /// Clamped byte range of the user selection in the full source buffer.
        range: Range<usize>,
        /// Statements extracted from `range` (with offsets relative to the full source buffer).
        statements: Vec<SqlStatementSpan>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    Normal,
    LineComment,
    BlockComment { depth: usize },
    SingleQuote { escape_backslash: bool },
    DoubleQuote,
    Backtick,
    DollarQuote { tag_start: usize, tag_end: usize },
}

/// Splits `source` into executable SQL statements at top-level `;` boundaries.
///
/// Ignores `;` inside single-quoted (`'...'`, `''`), PostgreSQL `E'...'` (`\'`, `\\`),
/// double-quoted (`"..."`), backtick-quoted identifiers, PostgreSQL dollar-quoted strings
/// (`$$...$$`, `$tag$...$tag$`), line comments (`-- ...`), and nested block comments
/// (`/* /* ... */ */`). Empty segments containing only whitespace or comments are skipped.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "single-pass SQL scanner handling quotes, dollar-quotes, comments, and statement spans"
)]
pub fn parse_sql_statements(source: &str) -> Vec<SqlStatementSpan> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();

    let mut state = ScanState::Normal;
    let mut line: usize = 0;
    let mut seg_start: Option<usize> = None;
    let mut first_sql_token: Option<(usize, usize)> = None;
    let mut last_non_ws_end: usize = 0;

    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        match state {
            ScanState::Normal => {
                if b == b'\n' {
                    line += 1;
                    i += 1;
                    continue;
                }
                if b.is_ascii_whitespace() {
                    i += 1;
                    continue;
                }
                if b >= 0x80 {
                    let ch_len = utf8_char_len(source, i);
                    let ch = source[i..i + ch_len].chars().next();
                    if ch.is_some_and(char::is_whitespace) {
                        i += ch_len;
                        continue;
                    }
                    seg_start.get_or_insert(i);
                    first_sql_token.get_or_insert((i, line));
                    last_non_ws_end = i + ch_len;
                    i += ch_len;
                    continue;
                }

                // Line comment `--`
                if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
                    seg_start.get_or_insert(i);
                    state = ScanState::LineComment;
                    i += 2;
                    continue;
                }
                // Nested block comment `/*`
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    seg_start.get_or_insert(i);
                    state = ScanState::BlockComment { depth: 1 };
                    i += 2;
                    continue;
                }
                // Statement terminator `;`
                if b == b';' {
                    if let (Some(full_start), Some((exec_start, gutter_line))) =
                        (seg_start, first_sql_token)
                    {
                        let exec_end = last_non_ws_end.max(exec_start);
                        out.push(SqlStatementSpan {
                            full_range: full_start..(i + 1),
                            exec_range: exec_start..exec_end,
                            gutter_line,
                        });
                    }
                    seg_start = None;
                    first_sql_token = None;
                    last_non_ws_end = i + 1;
                    i += 1;
                    continue;
                }

                seg_start.get_or_insert(i);
                first_sql_token.get_or_insert((i, line));

                // PostgreSQL E'...' escaped string literal
                if (b == b'e' || b == b'E')
                    && bytes.get(i + 1) == Some(&b'\'')
                    && (i == 0 || !is_sql_ident_byte(bytes[i - 1]))
                {
                    state = ScanState::SingleQuote {
                        escape_backslash: true,
                    };
                    last_non_ws_end = i + 2;
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    state = ScanState::SingleQuote {
                        escape_backslash: false,
                    };
                    last_non_ws_end = i + 1;
                    i += 1;
                    continue;
                }
                if b == b'"' {
                    state = ScanState::DoubleQuote;
                    last_non_ws_end = i + 1;
                    i += 1;
                    continue;
                }
                if b == b'`' {
                    state = ScanState::Backtick;
                    last_non_ws_end = i + 1;
                    i += 1;
                    continue;
                }
                if b == b'$'
                    && let Some(tag_end) = parse_dollar_tag_end(bytes, i)
                {
                    state = ScanState::DollarQuote {
                        tag_start: i,
                        tag_end,
                    };
                    last_non_ws_end = tag_end;
                    i = tag_end;
                    continue;
                }

                last_non_ws_end = i + 1;
                i += 1;
            }
            ScanState::LineComment => {
                if b == b'\n' {
                    line += 1;
                    state = ScanState::Normal;
                } else if !b.is_ascii_whitespace() {
                    let ch_len = utf8_char_len(source, i);
                    if first_sql_token.is_some() {
                        last_non_ws_end = i + ch_len;
                    }
                    i += ch_len;
                    continue;
                }
                i += 1;
            }
            ScanState::BlockComment { depth } => {
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = ScanState::BlockComment { depth: depth + 1 };
                    i += 2;
                } else if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    if depth <= 1 {
                        state = ScanState::Normal;
                        if first_sql_token.is_some() {
                            last_non_ws_end = i + 2;
                        }
                    } else {
                        state = ScanState::BlockComment { depth: depth - 1 };
                    }
                    i += 2;
                } else {
                    if b == b'\n' {
                        line += 1;
                    }
                    i += utf8_char_len(source, i);
                }
            }
            ScanState::SingleQuote { escape_backslash } => {
                if escape_backslash && b == b'\\' {
                    let adv = if i + 1 < len {
                        1 + utf8_char_len(source, i + 1)
                    } else {
                        1
                    };
                    if bytes.get(i + 1) == Some(&b'\n') {
                        line += 1;
                    }
                    last_non_ws_end = i + adv;
                    i += adv;
                } else if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        last_non_ws_end = i + 2;
                        i += 2;
                    } else {
                        last_non_ws_end = i + 1;
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    if b == b'\n' {
                        line += 1;
                    }
                    let ch_len = utf8_char_len(source, i);
                    last_non_ws_end = i + ch_len;
                    i += ch_len;
                }
            }
            ScanState::DoubleQuote => {
                if b == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        last_non_ws_end = i + 2;
                        i += 2;
                    } else {
                        last_non_ws_end = i + 1;
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    if b == b'\n' {
                        line += 1;
                    }
                    let ch_len = utf8_char_len(source, i);
                    last_non_ws_end = i + ch_len;
                    i += ch_len;
                }
            }
            ScanState::Backtick => {
                if b == b'`' {
                    if bytes.get(i + 1) == Some(&b'`') {
                        last_non_ws_end = i + 2;
                        i += 2;
                    } else {
                        last_non_ws_end = i + 1;
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    if b == b'\n' {
                        line += 1;
                    }
                    let ch_len = utf8_char_len(source, i);
                    last_non_ws_end = i + ch_len;
                    i += ch_len;
                }
            }
            ScanState::DollarQuote { tag_start, tag_end } => {
                let tag = &bytes[tag_start..tag_end];
                if b == b'$' && bytes[i..].starts_with(tag) {
                    last_non_ws_end = i + tag.len();
                    state = ScanState::Normal;
                    i += tag.len();
                } else {
                    if b == b'\n' {
                        line += 1;
                    }
                    let ch_len = utf8_char_len(source, i);
                    last_non_ws_end = i + ch_len;
                    i += ch_len;
                }
            }
        }
    }

    if let (Some(full_start), Some((exec_start, gutter_line))) = (seg_start, first_sql_token) {
        let exec_end = last_non_ws_end.max(exec_start);
        let full_end = exec_end.max(full_start);
        out.push(SqlStatementSpan {
            full_range: full_start..full_end,
            exec_range: exec_start..exec_end,
            gutter_line,
        });
    }

    out
}

/// Resolves the SQL statement at `cursor_byte` (without selection).
///
/// Follows `IntelliJ`'s end-of-line `;` rule: if the caret sits immediately after `;`
/// (or on trailing horizontal spaces on the same line after `;`), the statement
/// ending at that `;` is returned. Blank gaps between statements return `None`.
#[must_use]
pub fn statement_at_cursor(source: &str, cursor_byte: usize) -> Option<SqlStatementSpan> {
    let cursor = clamp_to_char_boundary(source, cursor_byte);
    let statements = parse_sql_statements(source);

    if let Some(found) = statements
        .iter()
        .find(|stmt| stmt.full_range.start <= cursor && cursor <= stmt.full_range.end)
    {
        return Some(found.clone());
    }

    // Check if the caret sits on horizontal whitespace on the same line right after a statement.
    let prev = statements
        .iter()
        .rfind(|stmt| stmt.full_range.end <= cursor)?;
    let between = source.get(prev.full_range.end..cursor)?;
    if !between.contains('\n') && between.chars().all(char::is_whitespace) {
        Some(prev.clone())
    } else {
        None
    }
}

/// Resolves what `Cmd+Enter` / `▶ Run` should execute for the given caret and optional selection.
#[must_use]
pub fn resolve_execution_target(
    source: &str,
    cursor_byte: usize,
    selection: Option<Range<usize>>,
) -> Option<SqlExecutionTarget> {
    if let Some(sel) = selection {
        let start = clamp_to_char_boundary(source, sel.start);
        let end = clamp_to_char_boundary(source, sel.end);
        if start < end {
            let selected = source.get(start..end)?;
            let base_line = source[..start].bytes().filter(|&b| b == b'\n').count();
            let statements: Vec<SqlStatementSpan> = parse_sql_statements(selected)
                .into_iter()
                .map(|stmt| SqlStatementSpan {
                    full_range: (stmt.full_range.start + start)..(stmt.full_range.end + start),
                    exec_range: (stmt.exec_range.start + start)..(stmt.exec_range.end + start),
                    gutter_line: stmt.gutter_line + base_line,
                })
                .collect();
            if statements.is_empty() {
                return None;
            }
            return Some(SqlExecutionTarget::Selection {
                range: start..end,
                statements,
            });
        }
    }

    statement_at_cursor(source, cursor_byte).map(SqlExecutionTarget::Statement)
}

/// Result status of a completed query stored in [`QueryHistoryStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueryOutcome {
    /// Query succeeded (with optional row or affected-row count).
    Succeeded {
        /// Row count returned or affected, if available.
        row_count: Option<u64>,
    },
    /// Query failed with an engine error message.
    Failed {
        /// Diagnostic error message.
        message: String,
    },
    /// Query was cancelled before completion.
    Cancelled,
}

/// One recorded execution in [`QueryHistoryStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryHistoryEntry {
    /// Unique monotonic history entry ID.
    pub id: u64,
    /// Bound data source ID.
    pub source_id: String,
    /// Human-readable data source name.
    pub source_name: String,
    /// Active schema at execution time, if any.
    pub schema: Option<String>,
    /// Executed SQL text.
    pub sql: String,
    /// Execution start timestamp (Unix epoch milliseconds).
    pub executed_at_ms: u64,
    /// Elapsed wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Execution outcome.
    pub outcome: QueryOutcome,
    /// Pinned entries survive automatic capacity eviction and `clear_unpinned`.
    pub pinned: bool,
}

/// Scope filter for [`QueryHistoryStore::filtered`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum QueryHistoryScope {
    /// Show entries from all data sources.
    #[default]
    AllSources,
    /// Show only entries executed against the specified data source ID.
    CurrentSource(String),
}

/// Search and scope filter for [`QueryHistoryStore::filtered`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueryHistoryFilter {
    /// Case-insensitive substring matched against SQL, source name, and schema.
    pub text: String,
    /// Source filter scope.
    pub scope: QueryHistoryScope,
}

/// Bounded, newest-first store of executed SQL queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryHistoryStore {
    entries: Vec<QueryHistoryEntry>,
    max_entries: usize,
    next_id: u64,
}

impl Default for QueryHistoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl QueryHistoryStore {
    /// Creates a [`QueryHistoryStore`] with [`DEFAULT_MAX_HISTORY`] capacity.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_capacity(DEFAULT_MAX_HISTORY)
    }

    /// Creates a [`QueryHistoryStore`] retaining up to `max_entries` unpinned items.
    #[must_use]
    pub const fn with_capacity(max_entries: usize) -> Self {
        Self {
            entries: Vec::new(),
            max_entries,
            next_id: 1,
        }
    }

    /// Records a newly executed query at the front (LIFO) and enforces the capacity limit.
    #[allow(
        clippy::too_many_arguments,
        reason = "history entry fields are recorded together when a query finishes"
    )]
    pub fn record(
        &mut self,
        source_id: impl Into<String>,
        source_name: impl Into<String>,
        schema: Option<String>,
        sql: impl Into<String>,
        executed_at_ms: u64,
        duration_ms: u64,
        outcome: QueryOutcome,
    ) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.entries.insert(
            0,
            QueryHistoryEntry {
                id,
                source_id: source_id.into(),
                source_name: source_name.into(),
                schema,
                sql: sql.into(),
                executed_at_ms,
                duration_ms,
                outcome,
                pinned: false,
            },
        );
        self.enforce_capacity();
        id
    }

    fn enforce_capacity(&mut self) {
        while self.entries.len() > self.max_entries {
            if let Some(pos) = self.entries.iter().rposition(|entry| !entry.pinned) {
                self.entries.remove(pos);
            } else {
                break;
            }
        }
    }

    /// Returns all recorded entries in newest-first order.
    #[must_use]
    pub fn entries(&self) -> &[QueryHistoryEntry] {
        &self.entries
    }

    /// Looks up an entry by `id`.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&QueryHistoryEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// Returns entries matching `filter` in newest-first order.
    #[must_use]
    pub fn filtered(&self, filter: &QueryHistoryFilter) -> Vec<&QueryHistoryEntry> {
        let needle = filter.text.trim().to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|entry| match &filter.scope {
                QueryHistoryScope::AllSources => true,
                QueryHistoryScope::CurrentSource(id) => entry.source_id == *id,
            })
            .filter(|entry| {
                needle.is_empty()
                    || entry.sql.to_ascii_lowercase().contains(&needle)
                    || entry.source_name.to_ascii_lowercase().contains(&needle)
                    || entry
                        .schema
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
            })
            .collect()
    }

    /// Toggles the `pinned` flag on entry `id`; returns `true` if the entry was found.
    pub fn toggle_pin(&mut self, id: u64) -> bool {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.pinned = !entry.pinned;
            true
        } else {
            false
        }
    }

    /// Removes entry `id`; returns `true` if it existed.
    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }

    /// Removes all unpinned entries while keeping pinned ones intact.
    pub fn clear_unpinned(&mut self) {
        self.entries.retain(|entry| entry.pinned);
    }
}

/// Column metadata exposed to the SQL completion resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlColumnMeta {
    /// Column name.
    pub name: String,
    /// Engine data type label (e.g. `uuid`, `varchar(32)`).
    pub data_type: String,
    /// Whether `NULL` is allowed.
    pub nullable: bool,
    /// Whether this column participates in the primary key.
    pub is_primary_key: bool,
    /// Whether this column holds a foreign key constraint.
    pub is_foreign_key: bool,
}

/// Distinguishes base tables from views in [`SqlSchemaCatalog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SqlTableKind {
    /// Physical base table.
    Table,
    /// SQL view or materialized view.
    View,
}

/// Table or view metadata exposed to SQL code completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlTableMeta {
    /// Owning schema name.
    pub schema: String,
    /// Table or view name.
    pub name: String,
    /// Base table vs view.
    pub kind: SqlTableKind,
    /// Columns of the table or view.
    pub columns: Vec<SqlColumnMeta>,
}

/// Stored function or procedure metadata exposed to SQL code completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlFunctionMeta {
    /// Owning schema name.
    pub schema: String,
    /// Function/procedure name.
    pub name: String,
    /// Formatted argument signature (e.g. `"(uuid)"`).
    pub signature: String,
    /// Declared return type.
    pub return_type: String,
}

/// Schema catalog consumed by [`resolve_sql_completion`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SqlSchemaCatalog {
    /// Target database dialect.
    pub dialect: SqlDialect,
    /// Default/active schema selected in the console header.
    pub default_schema: Option<String>,
    /// Visible schema names.
    pub schemas: Vec<String>,
    /// Tables and views across all introspected schemas.
    pub tables: Vec<SqlTableMeta>,
    /// Stored functions across all introspected schemas.
    pub functions: Vec<SqlFunctionMeta>,
}

/// A table reference and optional alias extracted from `FROM`/`JOIN`/`UPDATE`/`INTO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlAliasBinding {
    /// Optional alias (e.g. `u` in `FROM users u`).
    pub alias: Option<String>,
    /// Optional explicit schema qualifier (e.g. `analytics` in `analytics.orders`).
    pub schema: Option<String>,
    /// Referenced table, view, or CTE name.
    pub table: String,
    /// Whether `table` matches a CTE declared in the current statement's `WITH` clause.
    pub is_cte: bool,
}

/// Syntactic cursor position inside a SQL statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlClauseContext {
    /// Cursor follows one or more `.`-separated qualifiers (e.g. `u.`, `schema.`, `schema.table.`).
    DotQualified {
        /// Qualifier identifiers before the final `.` in left-to-right order.
        qualifiers: Vec<String>,
        /// Typed identifier prefix after the final `.`.
        prefix: String,
    },
    /// Cursor expects a schema, table, view, or CTE (`FROM`, `JOIN`, `UPDATE`, `INTO`, ...).
    TablePosition {
        /// Typed identifier prefix.
        prefix: String,
    },
    /// Cursor expects a column, alias, expression, or function (`SELECT`, `WHERE`, `ON`, ...).
    ColumnPosition {
        /// Typed identifier prefix.
        prefix: String,
    },
    /// Statement start or general keyword position.
    General {
        /// Typed identifier prefix.
        prefix: String,
    },
}

/// Output of [`analyze_sql_completion_context`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlCompletionAnalysis {
    /// Classified clause position.
    pub clause: SqlClauseContext,
    /// Byte span in the full source buffer to replace when accepting an item.
    pub replace_range: Range<usize>,
    /// Typed prefix inside `replace_range`.
    pub prefix: String,
    /// Table/alias bindings visible in the current statement only.
    pub bindings: Vec<SqlAliasBinding>,
    /// CTE names declared in the current statement's `WITH` clause.
    pub ctes: Vec<String>,
}

/// Output of [`resolve_sql_completion`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlCompletionResult {
    /// Byte offset where replacement starts.
    pub anchor_byte: usize,
    /// Byte span in the full source buffer to replace.
    pub replace_range: Range<usize>,
    /// Typed prefix at `anchor_byte`.
    pub prefix: String,
    /// Ranked SQL completion proposals ready for `CompletionPopupState`.
    pub proposals: Vec<CompletionProposal>,
}

/// Checks whether `cursor_byte` falls inside a SQL comment or string literal (`'...'`, `E'...'`,
/// `$$...$$`, `$tag$...$tag$`, `-- ...`, `/* ... */`).
///
/// Quoted identifiers (`"..."`, `` `...` ``) are not treated as string literals so table/column
/// names inside quotes remain inspectable.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "byte-accurate state machine tracking SQL strings, dollar-quotes, and nested comments"
)]
pub fn is_inside_sql_comment_or_string(source: &str, cursor_byte: usize) -> bool {
    let target = clamp_to_char_boundary(source, cursor_byte);
    let bytes = source.as_bytes();
    let len = target;
    let mut state = ScanState::Normal;
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        match state {
            ScanState::Normal => {
                if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
                    state = ScanState::LineComment;
                    i += 2;
                } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = ScanState::BlockComment { depth: 1 };
                    i += 2;
                } else if (b == b'e' || b == b'E')
                    && bytes.get(i + 1) == Some(&b'\'')
                    && (i == 0 || !is_sql_ident_byte(bytes[i - 1]))
                {
                    state = ScanState::SingleQuote {
                        escape_backslash: true,
                    };
                    i += 2;
                } else if b == b'\'' {
                    state = ScanState::SingleQuote {
                        escape_backslash: false,
                    };
                    i += 1;
                } else if b == b'"' {
                    state = ScanState::DoubleQuote;
                    i += 1;
                } else if b == b'`' {
                    state = ScanState::Backtick;
                    i += 1;
                } else if b == b'$'
                    && let Some(tag_end) = parse_dollar_tag_end(bytes, i)
                {
                    if tag_end > len {
                        return false;
                    }
                    state = ScanState::DollarQuote {
                        tag_start: i,
                        tag_end,
                    };
                    i = tag_end;
                } else {
                    i += utf8_char_len(source, i);
                }
            }
            ScanState::LineComment => {
                if b == b'\n' {
                    state = ScanState::Normal;
                }
                i += utf8_char_len(source, i);
            }
            ScanState::BlockComment { depth } => {
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = ScanState::BlockComment { depth: depth + 1 };
                    i += 2;
                } else if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    state = if depth <= 1 {
                        ScanState::Normal
                    } else {
                        ScanState::BlockComment { depth: depth - 1 }
                    };
                    i += 2;
                } else {
                    i += utf8_char_len(source, i);
                }
            }
            ScanState::SingleQuote { escape_backslash } => {
                if escape_backslash && b == b'\\' {
                    i += if i + 1 < bytes.len() {
                        1 + utf8_char_len(source, i + 1)
                    } else {
                        1
                    };
                } else if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += utf8_char_len(source, i);
                }
            }
            ScanState::DoubleQuote => {
                if b == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += utf8_char_len(source, i);
                }
            }
            ScanState::Backtick => {
                if b == b'`' {
                    if bytes.get(i + 1) == Some(&b'`') {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += utf8_char_len(source, i);
                }
            }
            ScanState::DollarQuote { tag_start, tag_end } => {
                let tag = &bytes[tag_start..tag_end];
                if b == b'$' && bytes[i..].starts_with(tag) {
                    state = ScanState::Normal;
                    i += tag.len();
                } else {
                    i += utf8_char_len(source, i);
                }
            }
        }
    }

    matches!(
        state,
        ScanState::LineComment
            | ScanState::BlockComment { .. }
            | ScanState::SingleQuote { .. }
            | ScanState::DollarQuote { .. }
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SqlTokenKind {
    Word(String),
    Dot,
    Comma,
    LParen,
    RParen,
    Other,
}

#[derive(Debug, Clone)]
struct SqlToken {
    kind: SqlTokenKind,
    range: Range<usize>,
}

/// Analyzes the SQL statement surrounding `cursor_byte`, extracting CTEs, `FROM`/`JOIN`
/// aliases, and the syntactic clause context at the caret.
#[must_use]
pub fn analyze_sql_completion_context(
    source: &str,
    cursor_byte: usize,
) -> Option<SqlCompletionAnalysis> {
    let cursor = clamp_to_char_boundary(source, cursor_byte);
    if is_inside_sql_comment_or_string(source, cursor) {
        return None;
    }

    let stmt_range = current_statement_window(source, cursor);
    let stmt_text = source.get(stmt_range.clone())?;
    let rel_cursor = cursor.saturating_sub(stmt_range.start);

    // Extract identifier prefix ending at `rel_cursor`.
    let before = &stmt_text[..rel_cursor];
    let mut anchor_rel = rel_cursor;
    while anchor_rel > 0 {
        let Some(ch) = before[..anchor_rel].chars().next_back() else {
            break;
        };
        if !is_sql_ident_char(ch) {
            break;
        }
        anchor_rel -= ch.len_utf8();
    }
    let prefix = before[anchor_rel..].to_owned();
    let anchor_abs = stmt_range.start + anchor_rel;
    let replace_range = anchor_abs..cursor;

    let tokens = tokenize_sql_statement(stmt_text);
    let ctes = extract_ctes(&tokens);
    let bindings = extract_table_bindings(&tokens, &ctes);

    // Detect `qualifier.` or `schema.table.` directly before `anchor_rel`.
    if let Some(qualifiers) = extract_dot_qualifiers(&before[..anchor_rel]) {
        return Some(SqlCompletionAnalysis {
            clause: SqlClauseContext::DotQualified {
                qualifiers,
                prefix: prefix.clone(),
            },
            replace_range,
            prefix,
            bindings,
            ctes,
        });
    }

    let clause = classify_clause_before(&tokens, anchor_rel, prefix.clone());
    Some(SqlCompletionAnalysis {
        clause,
        replace_range,
        prefix,
        bindings,
        ctes,
    })
}

/// Resolves SQL completion proposals for `source` at `cursor_byte` against `catalog`.
#[must_use]
pub fn resolve_sql_completion(
    source: &str,
    cursor_byte: usize,
    catalog: &SqlSchemaCatalog,
    trigger_kind: CompletionTriggerKind,
) -> Option<SqlCompletionResult> {
    let analysis = analyze_sql_completion_context(source, cursor_byte)?;
    let _ = trigger_kind;
    let mut proposals = Vec::new();
    let mut seen: HashSet<(String, CompletionProposalKind)> = HashSet::new();

    match &analysis.clause {
        SqlClauseContext::DotQualified { qualifiers, .. } => {
            collect_dot_proposals(
                catalog,
                &analysis.bindings,
                qualifiers,
                &mut seen,
                &mut proposals,
            );
        }
        SqlClauseContext::TablePosition { .. } => {
            collect_table_position_proposals(catalog, &analysis.ctes, &mut seen, &mut proposals);
        }
        SqlClauseContext::ColumnPosition { .. } => {
            collect_column_position_proposals(
                catalog,
                &analysis.bindings,
                &mut seen,
                &mut proposals,
            );
        }
        SqlClauseContext::General { .. } => {
            collect_general_keywords(catalog.dialect, &mut seen, &mut proposals);
        }
    }

    Some(SqlCompletionResult {
        anchor_byte: analysis.replace_range.start,
        replace_range: analysis.replace_range,
        prefix: analysis.prefix,
        proposals,
    })
}

fn collect_dot_proposals(
    catalog: &SqlSchemaCatalog,
    bindings: &[SqlAliasBinding],
    qualifiers: &[String],
    seen: &mut HashSet<(String, CompletionProposalKind)>,
    out: &mut Vec<CompletionProposal>,
) {
    match qualifiers {
        [single] => {
            // 1. Check matching alias or unaliased table in FROM/JOIN bindings.
            let matching_bindings: Vec<&SqlAliasBinding> = bindings
                .iter()
                .filter(|b| {
                    b.alias
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(single))
                        || (b.alias.is_none() && b.table.eq_ignore_ascii_case(single))
                })
                .collect();

            if !matching_bindings.is_empty() {
                let mut found_table = false;
                for binding in matching_bindings {
                    if let Some(table) =
                        find_table_in_catalog(catalog, binding.schema.as_deref(), &binding.table)
                    {
                        push_table_columns(table, 0, seen, out);
                        found_table = true;
                    }
                }
                if found_table {
                    return;
                }
            }

            // 2. Check if `single` is a schema name -> tables, views, functions in that schema.
            if catalog
                .schemas
                .iter()
                .any(|s| s.eq_ignore_ascii_case(single))
            {
                for table in catalog
                    .tables
                    .iter()
                    .filter(|t| t.schema.eq_ignore_ascii_case(single))
                {
                    push_table_or_view(table, 1, false, seen, out);
                }
                for func in catalog
                    .functions
                    .iter()
                    .filter(|f| f.schema.eq_ignore_ascii_case(single))
                {
                    push_function(func, 2, seen, out);
                }
                return;
            }

            // 3. Fallback: `single` as a table name in default_schema (or any schema).
            if let Some(table) = find_table_in_catalog(catalog, None, single) {
                push_table_columns(table, 1, seen, out);
            }
        }
        [schema, table_name] => {
            if let Some(table) = find_table_in_catalog(catalog, Some(schema), table_name) {
                push_table_columns(table, 0, seen, out);
            }
        }
        _ => {}
    }
}

fn collect_table_position_proposals(
    catalog: &SqlSchemaCatalog,
    ctes: &[String],
    seen: &mut HashSet<(String, CompletionProposalKind)>,
    out: &mut Vec<CompletionProposal>,
) {
    for cte in ctes {
        push_unique(
            CompletionProposal {
                label: cte.clone(),
                kind: CompletionProposalKind::Variable,
                params_signature: None,
                return_type: Some("CTE".to_owned()),
                detail_right: None,
                insert_text: cte.clone(),
                is_callable: false,
                has_params: false,
                is_method_reference: false,
                additional_text_edits: Vec::new(),
                source: CompletionSource::LocalScope,
                is_deprecated: false,
                sort_priority: 0,
                is_static: false,
                type_params: None,
                fqcn: None,
            },
            seen,
            out,
        );
    }

    let default_schema = catalog.default_schema.as_deref();
    for table in &catalog.tables {
        let in_default = default_schema.is_some_and(|ds| ds.eq_ignore_ascii_case(&table.schema));
        if in_default || default_schema.is_none() {
            push_table_or_view(table, 1, false, seen, out);
        } else {
            push_table_or_view(table, 2, true, seen, out);
        }
    }

    for schema in &catalog.schemas {
        push_unique(
            CompletionProposal {
                label: schema.clone(),
                kind: CompletionProposalKind::Module,
                params_signature: None,
                return_type: None,
                detail_right: Some("schema".to_owned()),
                insert_text: schema.clone(),
                is_callable: false,
                has_params: false,
                is_method_reference: false,
                additional_text_edits: Vec::new(),
                source: CompletionSource::Workspace,
                is_deprecated: false,
                sort_priority: 2,
                is_static: false,
                type_params: None,
                fqcn: None,
            },
            seen,
            out,
        );
    }

    for kw in TABLE_POSITION_KEYWORDS {
        push_keyword(kw, 4, seen, out);
    }
}

fn collect_column_position_proposals(
    catalog: &SqlSchemaCatalog,
    bindings: &[SqlAliasBinding],
    seen: &mut HashSet<(String, CompletionProposalKind)>,
    out: &mut Vec<CompletionProposal>,
) {
    for binding in bindings {
        if let Some(alias) = &binding.alias {
            push_unique(
                CompletionProposal {
                    label: alias.clone(),
                    kind: CompletionProposalKind::Variable,
                    params_signature: Some(format!(" → {}", binding.table)),
                    return_type: Some("alias".to_owned()),
                    detail_right: None,
                    insert_text: alias.clone(),
                    is_callable: false,
                    has_params: false,
                    is_method_reference: false,
                    additional_text_edits: Vec::new(),
                    source: CompletionSource::LocalScope,
                    is_deprecated: false,
                    sort_priority: 0,
                    is_static: false,
                    type_params: None,
                    fqcn: None,
                },
                seen,
                out,
            );
        }

        if let Some(table) =
            find_table_in_catalog(catalog, binding.schema.as_deref(), &binding.table)
        {
            push_table_columns(table, 0, seen, out);
        }
    }

    for func in &catalog.functions {
        push_function(func, 2, seen, out);
    }
    for builtin in BUILTIN_SQL_FUNCTIONS {
        push_unique(
            CompletionProposal {
                label: (*builtin).to_owned(),
                kind: CompletionProposalKind::Method,
                params_signature: Some("(...)".to_owned()),
                return_type: Some("sql".to_owned()),
                detail_right: None,
                insert_text: (*builtin).to_owned(),
                is_callable: true,
                has_params: true,
                is_method_reference: false,
                additional_text_edits: Vec::new(),
                source: CompletionSource::Keyword,
                is_deprecated: false,
                sort_priority: 3,
                is_static: false,
                type_params: None,
                fqcn: None,
            },
            seen,
            out,
        );
    }
    for kw in COLUMN_POSITION_KEYWORDS {
        push_keyword(kw, 4, seen, out);
    }
}

fn collect_general_keywords(
    dialect: SqlDialect,
    seen: &mut HashSet<(String, CompletionProposalKind)>,
    out: &mut Vec<CompletionProposal>,
) {
    for kw in STATEMENT_START_KEYWORDS {
        push_keyword(kw, 1, seen, out);
    }
    for kw in dialect.dialect_keywords() {
        push_keyword(kw, 2, seen, out);
    }
}

fn find_table_in_catalog<'a>(
    catalog: &'a SqlSchemaCatalog,
    schema: Option<&str>,
    table_name: &str,
) -> Option<&'a SqlTableMeta> {
    if let Some(s) = schema {
        return catalog
            .tables
            .iter()
            .find(|t| t.schema.eq_ignore_ascii_case(s) && t.name.eq_ignore_ascii_case(table_name));
    }
    if let Some(default_schema) = catalog.default_schema.as_deref()
        && let Some(found) = catalog.tables.iter().find(|t| {
            t.schema.eq_ignore_ascii_case(default_schema) && t.name.eq_ignore_ascii_case(table_name)
        })
    {
        return Some(found);
    }
    catalog
        .tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(table_name))
}

fn push_table_columns(
    table: &SqlTableMeta,
    priority: u16,
    seen: &mut HashSet<(String, CompletionProposalKind)>,
    out: &mut Vec<CompletionProposal>,
) {
    for col in &table.columns {
        let key_badge = match (col.is_primary_key, col.is_foreign_key) {
            (true, true) => " [PK,FK]",
            (true, false) => " [PK]",
            (false, true) => " [FK]",
            (false, false) => "",
        };
        let type_badge = format!("{}{key_badge}", col.data_type);
        push_unique(
            CompletionProposal {
                label: col.name.clone(),
                kind: CompletionProposalKind::Field,
                params_signature: Some(format!(" · {}", table.name)),
                return_type: Some(type_badge),
                detail_right: Some(table.name.clone()),
                insert_text: col.name.clone(),
                is_callable: false,
                has_params: false,
                is_method_reference: false,
                additional_text_edits: Vec::new(),
                source: CompletionSource::Workspace,
                is_deprecated: false,
                sort_priority: priority,
                is_static: false,
                type_params: None,
                fqcn: None,
            },
            seen,
            out,
        );
    }
}

fn push_table_or_view(
    table: &SqlTableMeta,
    priority: u16,
    qualify_with_schema: bool,
    seen: &mut HashSet<(String, CompletionProposalKind)>,
    out: &mut Vec<CompletionProposal>,
) {
    let kind = match table.kind {
        SqlTableKind::Table => CompletionProposalKind::Class,
        SqlTableKind::View => CompletionProposalKind::Interface,
    };
    let label = if qualify_with_schema {
        format!("{}.{}", table.schema, table.name)
    } else {
        table.name.clone()
    };
    push_unique(
        CompletionProposal {
            label: label.clone(),
            kind,
            params_signature: None,
            return_type: None,
            detail_right: Some(table.schema.clone()),
            insert_text: label,
            is_callable: false,
            has_params: false,
            is_method_reference: false,
            additional_text_edits: Vec::new(),
            source: CompletionSource::Workspace,
            is_deprecated: false,
            sort_priority: priority,
            is_static: false,
            type_params: None,
            fqcn: None,
        },
        seen,
        out,
    );
}

fn push_function(
    func: &SqlFunctionMeta,
    priority: u16,
    seen: &mut HashSet<(String, CompletionProposalKind)>,
    out: &mut Vec<CompletionProposal>,
) {
    let sig = if func.signature.starts_with('(') {
        func.signature.clone()
    } else {
        format!("({})", func.signature)
    };
    let has_params = sig != "()";
    push_unique(
        CompletionProposal {
            label: func.name.clone(),
            kind: CompletionProposalKind::Method,
            params_signature: Some(sig),
            return_type: Some(func.return_type.clone()),
            detail_right: Some(func.schema.clone()),
            insert_text: func.name.clone(),
            is_callable: true,
            has_params,
            is_method_reference: false,
            additional_text_edits: Vec::new(),
            source: CompletionSource::Workspace,
            is_deprecated: false,
            sort_priority: priority,
            is_static: false,
            type_params: None,
            fqcn: None,
        },
        seen,
        out,
    );
}

fn push_keyword(
    kw: &str,
    priority: u16,
    seen: &mut HashSet<(String, CompletionProposalKind)>,
    out: &mut Vec<CompletionProposal>,
) {
    push_unique(
        CompletionProposal {
            label: kw.to_owned(),
            kind: CompletionProposalKind::Keyword,
            params_signature: None,
            return_type: None,
            detail_right: Some("keyword".to_owned()),
            insert_text: kw.to_owned(),
            is_callable: false,
            has_params: false,
            is_method_reference: false,
            additional_text_edits: Vec::new(),
            source: CompletionSource::Keyword,
            is_deprecated: false,
            sort_priority: priority,
            is_static: false,
            type_params: None,
            fqcn: None,
        },
        seen,
        out,
    );
}

fn push_unique(
    proposal: CompletionProposal,
    seen: &mut HashSet<(String, CompletionProposalKind)>,
    out: &mut Vec<CompletionProposal>,
) {
    let key = (proposal.label.to_ascii_lowercase(), proposal.kind);
    if seen.insert(key) {
        out.push(proposal);
    }
}

fn current_statement_window(source: &str, cursor: usize) -> Range<usize> {
    let statements = parse_sql_statements(source);
    for stmt in &statements {
        let ends_with_semi = source
            .get(stmt.full_range.clone())
            .is_some_and(|s| s.ends_with(';'));
        let contains_cursor = if ends_with_semi {
            stmt.full_range.start <= cursor && cursor < stmt.full_range.end
        } else {
            stmt.full_range.start <= cursor
        };
        if contains_cursor {
            let end = if ends_with_semi {
                stmt.full_range.end
            } else {
                stmt.full_range.end.max(cursor)
            };
            return stmt.full_range.start..end;
        }
    }
    let start = statements
        .iter()
        .rfind(|s| s.full_range.end <= cursor)
        .map_or(0, |s| s.full_range.end);
    start..cursor.max(start)
}

#[allow(
    clippy::too_many_lines,
    reason = "lexical tokenizer for identifiers, strings, comments, and punctuation within a SQL statement"
)]
fn tokenize_sql_statement(text: &str) -> Vec<SqlToken> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut state = ScanState::Normal;
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        match state {
            ScanState::Normal => {
                if b.is_ascii_whitespace() {
                    i += 1;
                } else if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
                    state = ScanState::LineComment;
                    i += 2;
                } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = ScanState::BlockComment { depth: 1 };
                    i += 2;
                } else if (b == b'e' || b == b'E')
                    && bytes.get(i + 1) == Some(&b'\'')
                    && (i == 0 || !is_sql_ident_byte(bytes[i - 1]))
                {
                    state = ScanState::SingleQuote {
                        escape_backslash: true,
                    };
                    i += 2;
                } else if b == b'\'' {
                    state = ScanState::SingleQuote {
                        escape_backslash: false,
                    };
                    i += 1;
                } else if b == b'$'
                    && let Some(tag_end) = parse_dollar_tag_end(bytes, i)
                {
                    state = ScanState::DollarQuote {
                        tag_start: i,
                        tag_end,
                    };
                    i = tag_end;
                } else if b == b'"' {
                    let start = i;
                    i += 1;
                    let mut word = String::new();
                    while i < len {
                        if bytes[i] == b'"' {
                            if bytes.get(i + 1) == Some(&b'"') {
                                word.push('"');
                                i += 2;
                            } else {
                                i += 1;
                                break;
                            }
                        } else {
                            let ch_len = utf8_char_len(text, i);
                            word.push_str(&text[i..i + ch_len]);
                            i += ch_len;
                        }
                    }
                    if !word.is_empty() {
                        tokens.push(SqlToken {
                            kind: SqlTokenKind::Word(word),
                            range: start..i,
                        });
                    }
                } else if b == b'`' {
                    let start = i;
                    i += 1;
                    let mut word = String::new();
                    while i < len {
                        if bytes[i] == b'`' {
                            if bytes.get(i + 1) == Some(&b'`') {
                                word.push('`');
                                i += 2;
                            } else {
                                i += 1;
                                break;
                            }
                        } else {
                            let ch_len = utf8_char_len(text, i);
                            word.push_str(&text[i..i + ch_len]);
                            i += ch_len;
                        }
                    }
                    if !word.is_empty() {
                        tokens.push(SqlToken {
                            kind: SqlTokenKind::Word(word),
                            range: start..i,
                        });
                    }
                } else if b == b'.' {
                    tokens.push(SqlToken {
                        kind: SqlTokenKind::Dot,
                        range: i..(i + 1),
                    });
                    i += 1;
                } else if b == b',' {
                    tokens.push(SqlToken {
                        kind: SqlTokenKind::Comma,
                        range: i..(i + 1),
                    });
                    i += 1;
                } else if b == b'(' {
                    tokens.push(SqlToken {
                        kind: SqlTokenKind::LParen,
                        range: i..(i + 1),
                    });
                    i += 1;
                } else if b == b')' {
                    tokens.push(SqlToken {
                        kind: SqlTokenKind::RParen,
                        range: i..(i + 1),
                    });
                    i += 1;
                } else if is_sql_ident_byte(b) || b >= 0x80 {
                    let start = i;
                    while i < len {
                        if bytes[i] < 0x80 {
                            if !is_sql_ident_byte(bytes[i]) {
                                break;
                            }
                            i += 1;
                        } else {
                            let ch_len = utf8_char_len(text, i);
                            if text[i..i + ch_len]
                                .chars()
                                .next()
                                .is_some_and(char::is_whitespace)
                            {
                                break;
                            }
                            i += ch_len;
                        }
                    }
                    tokens.push(SqlToken {
                        kind: SqlTokenKind::Word(text[start..i].to_owned()),
                        range: start..i,
                    });
                } else {
                    tokens.push(SqlToken {
                        kind: SqlTokenKind::Other,
                        range: i..(i + 1),
                    });
                    i += 1;
                }
            }
            ScanState::LineComment => {
                if b == b'\n' {
                    state = ScanState::Normal;
                }
                i += utf8_char_len(text, i);
            }
            ScanState::BlockComment { depth } => {
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = ScanState::BlockComment { depth: depth + 1 };
                    i += 2;
                } else if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    state = if depth <= 1 {
                        ScanState::Normal
                    } else {
                        ScanState::BlockComment { depth: depth - 1 }
                    };
                    i += 2;
                } else {
                    i += utf8_char_len(text, i);
                }
            }
            ScanState::SingleQuote { escape_backslash } => {
                if escape_backslash && b == b'\\' {
                    i += if i + 1 < len {
                        1 + utf8_char_len(text, i + 1)
                    } else {
                        1
                    };
                } else if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += utf8_char_len(text, i);
                }
            }
            ScanState::DoubleQuote | ScanState::Backtick => {
                state = ScanState::Normal;
                i += 1;
            }
            ScanState::DollarQuote { tag_start, tag_end } => {
                let tag = &bytes[tag_start..tag_end];
                if b == b'$' && bytes[i..].starts_with(tag) {
                    state = ScanState::Normal;
                    i += tag.len();
                } else {
                    i += utf8_char_len(text, i);
                }
            }
        }
    }

    tokens
}

fn extract_ctes(tokens: &[SqlToken]) -> Vec<String> {
    let mut ctes = Vec::new();
    let Some(with_pos) = tokens.iter().position(|t| is_word(t, "WITH")) else {
        return ctes;
    };
    let mut idx = with_pos + 1;
    if tokens.get(idx).is_some_and(|t| is_word(t, "RECURSIVE")) {
        idx += 1;
    }

    while let Some(SqlToken {
        kind: SqlTokenKind::Word(name),
        ..
    }) = tokens.get(idx)
    {
        if is_sql_reserved(name) {
            break;
        }
        ctes.push(name.clone());
        idx += 1;

        // Optional column list `(c1, c2)`
        if matches!(
            tokens.get(idx),
            Some(SqlToken {
                kind: SqlTokenKind::LParen,
                ..
            })
        ) {
            idx = skip_balanced_parens(tokens, idx);
        }
        if !tokens.get(idx).is_some_and(|t| is_word(t, "AS")) {
            break;
        }
        idx += 1;
        // Skip optional `MATERIALIZED` / `NOT MATERIALIZED`
        if tokens.get(idx).is_some_and(|t| is_word(t, "NOT")) {
            idx += 1;
        }
        if tokens.get(idx).is_some_and(|t| is_word(t, "MATERIALIZED")) {
            idx += 1;
        }
        if matches!(
            tokens.get(idx),
            Some(SqlToken {
                kind: SqlTokenKind::LParen,
                ..
            })
        ) {
            idx = skip_balanced_parens(tokens, idx);
        } else {
            break;
        }
        if matches!(
            tokens.get(idx),
            Some(SqlToken {
                kind: SqlTokenKind::Comma,
                ..
            })
        ) {
            idx += 1;
        } else {
            break;
        }
    }
    ctes
}

fn skip_balanced_parens(tokens: &[SqlToken], open_idx: usize) -> usize {
    let mut depth = 0usize;
    let mut idx = open_idx;
    while let Some(tok) = tokens.get(idx) {
        match tok.kind {
            SqlTokenKind::LParen => depth += 1,
            SqlTokenKind::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return idx + 1;
                }
            }
            _ => {}
        }
        idx += 1;
    }
    idx
}

fn extract_table_bindings(tokens: &[SqlToken], ctes: &[String]) -> Vec<SqlAliasBinding> {
    let mut bindings = Vec::new();
    let mut idx = 0usize;

    while let Some(tok) = tokens.get(idx) {
        let SqlTokenKind::Word(kw) = &tok.kind else {
            idx += 1;
            continue;
        };

        let is_table_kw = kw.eq_ignore_ascii_case("FROM")
            || kw.eq_ignore_ascii_case("JOIN")
            || kw.eq_ignore_ascii_case("UPDATE")
            || kw.eq_ignore_ascii_case("INTO");
        if !is_table_kw {
            idx += 1;
            continue;
        }

        idx += 1;
        loop {
            if tokens.get(idx).is_some_and(|t| is_word(t, "ONLY")) {
                idx += 1;
            }
            let Some(SqlToken {
                kind: SqlTokenKind::Word(first_ident),
                ..
            }) = tokens.get(idx)
            else {
                break;
            };
            if is_sql_reserved(first_ident) {
                break;
            }
            idx += 1;

            let (schema, table) = if matches!(
                tokens.get(idx),
                Some(SqlToken {
                    kind: SqlTokenKind::Dot,
                    ..
                })
            ) && let Some(SqlToken {
                kind: SqlTokenKind::Word(second_ident),
                ..
            }) = tokens.get(idx + 1)
            {
                idx += 2;
                (Some(first_ident.clone()), second_ident.clone())
            } else {
                (None, first_ident.clone())
            };

            let alias = if tokens.get(idx).is_some_and(|t| is_word(t, "AS")) {
                if let Some(SqlToken {
                    kind: SqlTokenKind::Word(alias_word),
                    ..
                }) = tokens.get(idx + 1)
                {
                    if is_sql_reserved(alias_word) {
                        None
                    } else {
                        idx += 2;
                        Some(alias_word.clone())
                    }
                } else {
                    None
                }
            } else if let Some(SqlToken {
                kind: SqlTokenKind::Word(alias_word),
                ..
            }) = tokens.get(idx)
            {
                if is_sql_reserved(alias_word) {
                    None
                } else {
                    idx += 1;
                    Some(alias_word.clone())
                }
            } else {
                None
            };

            let is_cte =
                schema.is_none() && ctes.iter().any(|cte| cte.eq_ignore_ascii_case(&table));
            bindings.push(SqlAliasBinding {
                alias,
                schema,
                table,
                is_cte,
            });

            if matches!(
                tokens.get(idx),
                Some(SqlToken {
                    kind: SqlTokenKind::Comma,
                    ..
                })
            ) {
                idx += 1;
            } else {
                break;
            }
        }
    }

    bindings
}

fn extract_dot_qualifiers(before_anchor: &str) -> Option<Vec<String>> {
    let trimmed = before_anchor.trim_end();
    let rest = trimmed.strip_suffix('.')?;
    let mut parts_rev = Vec::new();
    let mut cursor = rest.trim_end();

    for _ in 0..2 {
        let end = cursor.len();
        let mut start = end;
        while start > 0 {
            let Some(ch) = cursor[..start].chars().next_back() else {
                break;
            };
            if !is_sql_ident_char(ch) {
                break;
            }
            start -= ch.len_utf8();
        }
        if start == end {
            break;
        }
        let segment = &cursor[start..end];
        if segment.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        parts_rev.push(segment.to_owned());
        let before_seg = cursor[..start].trim_end();
        if let Some(prev) = before_seg.strip_suffix('.') {
            cursor = prev.trim_end();
        } else {
            break;
        }
    }

    if parts_rev.is_empty() {
        None
    } else {
        parts_rev.reverse();
        Some(parts_rev)
    }
}

fn classify_clause_before(
    tokens: &[SqlToken],
    anchor_rel: usize,
    prefix: String,
) -> SqlClauseContext {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        General,
        Table,
        Column,
    }

    let mut mode = Mode::General;
    let mut saw_table_in_clause = false;

    for tok in tokens {
        if tok.range.start >= anchor_rel {
            break;
        }
        match &tok.kind {
            SqlTokenKind::Word(word) => {
                if word.eq_ignore_ascii_case("FROM")
                    || word.eq_ignore_ascii_case("JOIN")
                    || word.eq_ignore_ascii_case("INTO")
                    || word.eq_ignore_ascii_case("UPDATE")
                    || word.eq_ignore_ascii_case("TRUNCATE")
                    || word.eq_ignore_ascii_case("TABLE")
                {
                    mode = Mode::Table;
                    saw_table_in_clause = false;
                } else if word.eq_ignore_ascii_case("SELECT")
                    || word.eq_ignore_ascii_case("WHERE")
                    || word.eq_ignore_ascii_case("ON")
                    || word.eq_ignore_ascii_case("USING")
                    || word.eq_ignore_ascii_case("AND")
                    || word.eq_ignore_ascii_case("OR")
                    || word.eq_ignore_ascii_case("HAVING")
                    || word.eq_ignore_ascii_case("SET")
                    || word.eq_ignore_ascii_case("RETURNING")
                    || word.eq_ignore_ascii_case("GROUP")
                    || word.eq_ignore_ascii_case("ORDER")
                    || word.eq_ignore_ascii_case("CASE")
                    || word.eq_ignore_ascii_case("WHEN")
                    || word.eq_ignore_ascii_case("THEN")
                    || word.eq_ignore_ascii_case("ELSE")
                {
                    mode = Mode::Column;
                    saw_table_in_clause = false;
                } else if word.eq_ignore_ascii_case("WITH")
                    || word.eq_ignore_ascii_case("UNION")
                    || word.eq_ignore_ascii_case("INTERSECT")
                    || word.eq_ignore_ascii_case("EXCEPT")
                {
                    mode = Mode::General;
                    saw_table_in_clause = false;
                } else if mode == Mode::Table
                    && !word.eq_ignore_ascii_case("ONLY")
                    && !word.eq_ignore_ascii_case("AS")
                    && !is_sql_reserved(word)
                {
                    saw_table_in_clause = true;
                }
            }
            SqlTokenKind::Comma => {
                if mode == Mode::Table {
                    saw_table_in_clause = false;
                }
            }
            SqlTokenKind::LParen => {
                if mode == Mode::Table && saw_table_in_clause {
                    mode = Mode::Column;
                }
            }
            SqlTokenKind::Dot | SqlTokenKind::RParen | SqlTokenKind::Other => {}
        }
    }

    match mode {
        Mode::Table => SqlClauseContext::TablePosition { prefix },
        Mode::Column => SqlClauseContext::ColumnPosition { prefix },
        Mode::General => SqlClauseContext::General { prefix },
    }
}

fn is_word(tok: &SqlToken, target: &str) -> bool {
    matches!(&tok.kind, SqlTokenKind::Word(w) if w.eq_ignore_ascii_case(target))
}

fn is_sql_reserved(word: &str) -> bool {
    SQL_RESERVED_KEYWORDS
        .iter()
        .any(|kw| kw.eq_ignore_ascii_case(word))
}

const fn is_sql_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

const fn is_sql_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
}

fn clamp_to_char_boundary(source: &str, byte: usize) -> usize {
    let mut b = byte.min(source.len());
    while b > 0 && !source.is_char_boundary(b) {
        b -= 1;
    }
    b
}

fn utf8_char_len(source: &str, byte_idx: usize) -> usize {
    source[byte_idx..].chars().next().map_or(1, char::len_utf8)
}

fn parse_dollar_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 1 >= len || bytes[start] != b'$' {
        return None;
    }
    if bytes[start + 1] == b'$' {
        return Some(start + 2);
    }
    if !(bytes[start + 1].is_ascii_alphabetic() || bytes[start + 1] == b'_') {
        return None;
    }
    let mut pos = start + 2;
    while pos < len && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
        pos += 1;
    }
    (pos < len && bytes[pos] == b'$').then_some(pos + 1)
}

const SQL_RESERVED_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "OUTER",
    "CROSS",
    "NATURAL",
    "ON",
    "USING",
    "GROUP",
    "BY",
    "ORDER",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "FIRST",
    "NEXT",
    "ROWS",
    "ONLY",
    "AS",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS",
    "NULL",
    "TRUE",
    "FALSE",
    "LIKE",
    "ILIKE",
    "BETWEEN",
    "EXISTS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "WITH",
    "RECURSIVE",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "RETURNING",
    "UNION",
    "ALL",
    "INTERSECT",
    "EXCEPT",
    "WINDOW",
    "FOR",
    "DISTINCT",
    "ASC",
    "DESC",
    "NULLS",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "TABLE",
    "VIEW",
    "INDEX",
];

const STATEMENT_START_KEYWORDS: &[&str] = &[
    "SELECT",
    "WITH",
    "INSERT INTO",
    "UPDATE",
    "DELETE FROM",
    "CREATE TABLE",
    "ALTER TABLE",
    "DROP TABLE",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "EXPLAIN",
];

const TABLE_POSITION_KEYWORDS: &[&str] = &[
    "WHERE",
    "ON",
    "USING",
    "JOIN",
    "LEFT JOIN",
    "INNER JOIN",
    "RIGHT JOIN",
    "FULL JOIN",
    "CROSS JOIN",
    "AS",
    "GROUP BY",
    "ORDER BY",
    "LIMIT",
];

const COLUMN_POSITION_KEYWORDS: &[&str] = &[
    "DISTINCT",
    "AS",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS NULL",
    "IS NOT NULL",
    "LIKE",
    "BETWEEN",
    "EXISTS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "ASC",
    "DESC",
];

const BUILTIN_SQL_FUNCTIONS: &[&str] = &[
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "COALESCE",
    "NULLIF",
    "LOWER",
    "UPPER",
    "TRIM",
    "SUBSTRING",
    "LENGTH",
    "NOW",
    "CURRENT_TIMESTAMP",
    "CAST",
    "ROUND",
    "ROW_NUMBER",
    "RANK",
    "DENSE_RANK",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_catalog() -> SqlSchemaCatalog {
        SqlSchemaCatalog {
            dialect: SqlDialect::PostgreSql,
            default_schema: Some("public".to_owned()),
            schemas: vec!["public".to_owned(), "analytics".to_owned()],
            tables: vec![
                SqlTableMeta {
                    schema: "public".to_owned(),
                    name: "users".to_owned(),
                    kind: SqlTableKind::Table,
                    columns: vec![
                        SqlColumnMeta {
                            name: "id".to_owned(),
                            data_type: "uuid".to_owned(),
                            nullable: false,
                            is_primary_key: true,
                            is_foreign_key: false,
                        },
                        SqlColumnMeta {
                            name: "email".to_owned(),
                            data_type: "varchar(255)".to_owned(),
                            nullable: false,
                            is_primary_key: false,
                            is_foreign_key: false,
                        },
                    ],
                },
                SqlTableMeta {
                    schema: "public".to_owned(),
                    name: "orders".to_owned(),
                    kind: SqlTableKind::Table,
                    columns: vec![
                        SqlColumnMeta {
                            name: "id".to_owned(),
                            data_type: "uuid".to_owned(),
                            nullable: false,
                            is_primary_key: true,
                            is_foreign_key: false,
                        },
                        SqlColumnMeta {
                            name: "user_id".to_owned(),
                            data_type: "uuid".to_owned(),
                            nullable: false,
                            is_primary_key: false,
                            is_foreign_key: true,
                        },
                        SqlColumnMeta {
                            name: "total_amount".to_owned(),
                            data_type: "numeric(12,2)".to_owned(),
                            nullable: false,
                            is_primary_key: false,
                            is_foreign_key: false,
                        },
                    ],
                },
                SqlTableMeta {
                    schema: "analytics".to_owned(),
                    name: "daily_revenue".to_owned(),
                    kind: SqlTableKind::View,
                    columns: vec![SqlColumnMeta {
                        name: "revenue".to_owned(),
                        data_type: "numeric".to_owned(),
                        nullable: true,
                        is_primary_key: false,
                        is_foreign_key: false,
                    }],
                },
            ],
            functions: vec![SqlFunctionMeta {
                schema: "analytics".to_owned(),
                name: "calc_tax".to_owned(),
                signature: "uuid".to_owned(),
                return_type: "numeric".to_owned(),
            }],
        }
    }

    #[test]
    fn parses_multiple_statements_and_eof_without_semicolon() {
        let sql = "SELECT 1; SELECT 2;\nSELECT 3";
        let stmts = parse_sql_statements(sql);
        assert_eq!(stmts.len(), 3);
        assert_eq!(&sql[stmts[0].exec_range.clone()], "SELECT 1");
        assert_eq!(&sql[stmts[1].exec_range.clone()], "SELECT 2");
        assert_eq!(&sql[stmts[2].exec_range.clone()], "SELECT 3");
        assert_eq!(stmts[2].gutter_line, 1);
    }

    #[test]
    fn ignores_semicolons_in_strings_quotes_dollar_blocks_and_nested_comments() {
        let sql = "\
            SELECT 'a;b', 'it''s;ok', E'esc\\';semi';\n\
            SELECT \"col;name\", `tbl;1`;\n\
            CREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql;\n\
            CREATE FUNCTION g() RETURNS int AS $body$ SELECT 1; SELECT 2; $body$ LANGUAGE sql;\n\
            -- comment; ignored\n\
            /* outer ; /* nested ; */ still comment ; */\n\
            SELECT 42;\n\
            SELECT 1;; ; SELECT 2;";
        let stmts = parse_sql_statements(sql);
        assert_eq!(stmts.len(), 7);
        assert!(sql[stmts[0].exec_range.clone()].contains("E'esc\\';semi'"));
        assert_eq!(
            &sql[stmts[1].exec_range.clone()],
            "SELECT \"col;name\", `tbl;1`"
        );
        assert!(sql[stmts[2].exec_range.clone()].contains("$$ BEGIN RETURN 1; END; $$"));
        assert!(sql[stmts[3].exec_range.clone()].contains("$body$ SELECT 1; SELECT 2; $body$"));
        assert_eq!(&sql[stmts[4].exec_range.clone()], "SELECT 42");
        assert_eq!(stmts[4].gutter_line, 6);
        assert_eq!(&sql[stmts[5].exec_range.clone()], "SELECT 1");
        assert_eq!(&sql[stmts[6].exec_range.clone()], "SELECT 2");
    }

    #[test]
    fn gutter_line_skips_leading_comments_and_handles_utf8() {
        let sql = "-- nagłówek z polskimi znakami: zażółć\n/* blok\n   komentarz */\nSELECT 'zażółć;🚀' AS label;\n";
        let stmts = parse_sql_statements(sql);
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].gutter_line, 3);
        assert_eq!(
            &sql[stmts[0].exec_range.clone()],
            "SELECT 'zażółć;🚀' AS label"
        );
    }

    #[test]
    fn resolves_caret_end_of_line_semicolon_blank_gaps_and_selection() {
        let sql = "SELECT 1;\n\nSELECT 2;\nSELECT 3;";
        // Caret inside second statement
        let pos2 = sql.find("2;").unwrap_or(0);
        let Some(SqlExecutionTarget::Statement(s2)) = resolve_execution_target(sql, pos2, None)
        else {
            panic!("expected second statement");
        };
        assert_eq!(&sql[s2.exec_range], "SELECT 2");

        // Caret directly after `;` of first statement
        let after_semi = "SELECT 1;".len();
        let Some(SqlExecutionTarget::Statement(s1)) =
            resolve_execution_target(sql, after_semi, None)
        else {
            panic!("expected first statement after semicolon");
        };
        assert_eq!(&sql[s1.exec_range], "SELECT 1");

        // Caret on blank line between statements
        let blank_line = "SELECT 1;\n".len();
        assert_eq!(resolve_execution_target(sql, blank_line, None), None);

        // Non-empty selection spanning statements 2 and 3
        let sel_start = sql.find("SELECT 2").unwrap_or(0);
        let sel_end = sql.len();
        let Some(SqlExecutionTarget::Selection { statements, .. }) =
            resolve_execution_target(sql, sel_start, Some(sel_start..sel_end))
        else {
            panic!("expected selection target");
        };
        assert_eq!(statements.len(), 2);
        assert_eq!(&sql[statements[0].exec_range.clone()], "SELECT 2");
        assert_eq!(&sql[statements[1].exec_range.clone()], "SELECT 3");
    }

    #[test]
    fn console_state_tracks_execution_transactions_and_ignores_stale_ids() {
        let mut console = QueryConsoleState::new(
            QueryConsoleId(1),
            Some("pg-dev".to_owned()),
            Some("Local PG".to_owned()),
            Some("public".to_owned()),
            SqlDialect::PostgreSql,
        );
        assert!(console.can_run());
        console.apply_started(10);
        assert!(!console.can_run());
        assert_eq!(console.running_execution_id(), Some(10));

        // Stale execution ID must be ignored
        assert!(!console.apply_finished(9, 12, Some(5)));
        assert!(console.is_running());

        assert!(console.apply_finished(10, 14, Some(42)));
        assert!(console.can_run());
        assert_eq!(console.status_label(None), "✓ 42 rows · 14 ms");

        assert_eq!(console.toggle_tx_mode(), TransactionMode::Manual);
        console.apply_started(11);
        assert!(console.apply_finished(11, 5, Some(1)));
        assert!(console.in_transaction);
        assert_eq!(console.pending_tx_statements, 1);

        console.apply_transaction_state(TransactionMode::Manual, false);
        assert!(!console.in_transaction);
        assert_eq!(console.pending_tx_statements, 0);
    }

    #[test]
    fn history_store_is_lifo_evicts_unpinned_and_filters() {
        let mut store = QueryHistoryStore::with_capacity(2);
        let id1 = store.record(
            "pg-1",
            "Orders PG",
            Some("public".to_owned()),
            "SELECT * FROM users;",
            100,
            12,
            QueryOutcome::Succeeded { row_count: Some(5) },
        );
        assert!(store.toggle_pin(id1));
        let id2 = store.record(
            "pg-1",
            "Orders PG",
            Some("public".to_owned()),
            "SELECT * FROM orders;",
            200,
            18,
            QueryOutcome::Succeeded {
                row_count: Some(10),
            },
        );
        let id3 = store.record(
            "sqlite-1",
            "Local SQLite",
            Some("main".to_owned()),
            "DELETE FROM temp;",
            300,
            3,
            QueryOutcome::Failed {
                message: "locked".to_owned(),
            },
        );

        // id2 (unpinned oldest) was evicted, id1 (pinned) and id3 survive; id3 is newest.
        assert!(store.get(id2).is_none());
        assert!(store.get(id1).is_some());
        assert_eq!(store.entries()[0].id, id3);

        let filtered = store.filtered(&QueryHistoryFilter {
            text: "USERS".to_owned(),
            scope: QueryHistoryScope::CurrentSource("pg-1".to_owned()),
        });
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, id1);
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "end-to-end SQL completion scenario test covering clauses, aliases, schemas, and statement isolation"
    )]
    fn completion_suggests_tables_columns_aliases_schemas_and_isolates_statements() {
        let catalog = sample_catalog();

        // 1. FROM position -> tables, views, schemas
        let q_from = "SELECT * FROM ";
        let Some(res_from) = resolve_sql_completion(
            q_from,
            q_from.len(),
            &catalog,
            CompletionTriggerKind::Invoked,
        ) else {
            panic!("expected FROM completion");
        };
        let labels_from: Vec<&str> = res_from
            .proposals
            .iter()
            .map(|p| p.label.as_str())
            .collect();
        assert!(labels_from.contains(&"users"));
        assert!(labels_from.contains(&"orders"));
        assert!(labels_from.contains(&"analytics"));
        assert!(!labels_from.contains(&"total_amount"));

        // 2. SELECT / WHERE with multiple aliases
        let q_where = "SELECT  FROM users u JOIN orders o ON o.user_id = u.id";
        let cursor_select = "SELECT ".len();
        let Some(res_col) = resolve_sql_completion(
            q_where,
            cursor_select,
            &catalog,
            CompletionTriggerKind::Invoked,
        ) else {
            panic!("expected SELECT completion");
        };
        let labels_col: Vec<&str> = res_col.proposals.iter().map(|p| p.label.as_str()).collect();
        assert!(labels_col.contains(&"email"));
        assert!(labels_col.contains(&"total_amount"));
        assert!(labels_col.contains(&"u"));
        assert!(labels_col.contains(&"o"));

        // 3. Alias dot `u.` -> only columns from `users`
        let q_dot = "SELECT u. FROM users u JOIN orders o ON o.user_id = u.id";
        let cursor_dot = "SELECT u.".len();
        let Some(res_dot) = resolve_sql_completion(
            q_dot,
            cursor_dot,
            &catalog,
            CompletionTriggerKind::AutoChar('.'),
        ) else {
            panic!("expected dot completion");
        };
        let labels_dot: Vec<&str> = res_dot.proposals.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels_dot, vec!["id", "email"]);

        // 4. Schema dot `analytics.` -> views & functions in analytics
        let q_schema = "SELECT * FROM analytics.";
        let Some(res_schema) = resolve_sql_completion(
            q_schema,
            q_schema.len(),
            &catalog,
            CompletionTriggerKind::AutoChar('.'),
        ) else {
            panic!("expected schema completion");
        };
        let labels_schema: Vec<&str> = res_schema
            .proposals
            .iter()
            .map(|p| p.label.as_str())
            .collect();
        assert!(labels_schema.contains(&"daily_revenue"));
        assert!(labels_schema.contains(&"calc_tax"));

        // 5. Does not confuse `WHERE` keyword with table alias
        let q_where_kw = "SELECT * FROM users WHERE ";
        let Some(analysis_kw) = analyze_sql_completion_context(q_where_kw, q_where_kw.len()) else {
            panic!("expected WHERE analysis");
        };
        assert_eq!(analysis_kw.bindings.len(), 1);
        assert_eq!(analysis_kw.bindings[0].table, "users");
        assert_eq!(analysis_kw.bindings[0].alias, None);
        let Some(res_kw) = resolve_sql_completion(
            q_where_kw,
            q_where_kw.len(),
            &catalog,
            CompletionTriggerKind::Invoked,
        ) else {
            panic!("expected WHERE completion");
        };
        let labels_kw: Vec<&str> = res_kw.proposals.iter().map(|p| p.label.as_str()).collect();
        assert!(labels_kw.contains(&"email"));
        assert!(
            !res_kw
                .proposals
                .iter()
                .any(|p| p.kind == CompletionProposalKind::Variable && p.label == "WHERE")
        );

        // 6. Query isolation across `;`
        let q_iso = "SELECT * FROM users u;\nSELECT ";
        let Some(res_iso) =
            resolve_sql_completion(q_iso, q_iso.len(), &catalog, CompletionTriggerKind::Invoked)
        else {
            panic!("expected isolated completion");
        };
        let labels_iso: Vec<&str> = res_iso.proposals.iter().map(|p| p.label.as_str()).collect();
        assert!(!labels_iso.contains(&"u"));
        assert!(!labels_iso.contains(&"email"));

        // 7. No completion inside `'...'` or `-- ...`
        let q_str = "SELECT 'u.";
        assert!(
            resolve_sql_completion(
                q_str,
                q_str.len(),
                &catalog,
                CompletionTriggerKind::AutoChar('.')
            )
            .is_none()
        );
        let q_cmt = "-- SELECT u.";
        assert!(
            resolve_sql_completion(
                q_cmt,
                q_cmt.len(),
                &catalog,
                CompletionTriggerKind::AutoChar('.')
            )
            .is_none()
        );
    }
}
