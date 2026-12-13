//! DB Results & EXPLAIN to Agent handoff packaging and secret redaction (`KOVA-109`).
//!
//! Packages the active DB Results selection (or EXPLAIN query plan) for the active
//! worktree's agent without depending on typing an `@db` mention. Secrets in SQL
//! values, data source configuration, and query/EXPLAIN output are redacted before
//! preview or transmission.

use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;

use kova_core::{ProjectId, WorktreeId};
pub use kova_tools::db::DEFAULT_PREVIEW_ROW_LIMIT;

use crate::agent_handoff::{REDACTED_PLACEHOLDER, is_handoff_secret_env_key, redact_handoff_text};
use crate::database::export::{ExportScope, export_markdown};
use crate::database::grid::{QueryOutcome, ResultTabState};
use crate::database::{DataSourceConfig, DataSourceId, DbEngine, DbValue, EnvironmentTag};

/// Kind of database execution output packaged for an agent handoff (`KOVA-109`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbResultAgentKind {
    /// Tabular SQL query result (or statement/error summary).
    QueryResult,
    /// SQL `EXPLAIN` / `EXPLAIN QUERY PLAN` output.
    ExplainPlan,
}

impl DbResultAgentKind {
    /// Human-readable title for status notices and prompt headers.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::QueryResult => "DB Results",
            Self::ExplainPlan => "EXPLAIN Plan",
        }
    }

    /// Short uppercase badge label.
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::QueryResult => "DB RESULT",
            Self::ExplainPlan => "EXPLAIN",
        }
    }
}

/// Sanitized DB Results or EXPLAIN handoff payload routed to the active worktree's agent (`KOVA-109`).
///
/// Custom [`fmt::Debug`] omits raw SQL, summary, and formatted prompt text so logs never
/// accidentally echo query data.
#[derive(Clone, PartialEq, Eq)]
pub struct DbResultAgentPayload {
    /// Owning project captured when the action was triggered.
    pub project_id: ProjectId,
    /// Target worktree captured when the action was triggered.
    pub worktree_id: WorktreeId,
    /// Data source identifier.
    pub source_id: DataSourceId,
    /// Redacted human-readable data source name.
    pub source_name: String,
    /// Redacted password-free connection preview (e.g. `postgresql://user@host:5432/db`).
    pub source_summary: String,
    /// Database engine / dialect.
    pub engine: DbEngine,
    /// Environment safety tag.
    pub environment: EnvironmentTag,
    /// Whether this payload represents a query result set or an `EXPLAIN` plan.
    pub kind: DbResultAgentKind,
    /// Originating result tab query identifier.
    pub query_id: u64,
    /// Redacted SQL statement that produced the result/plan.
    pub sql: String,
    /// Elapsed query execution duration in milliseconds.
    pub elapsed_ms: u64,
    /// Total rows visible in the result grid (or `0` for non-row outcomes).
    pub total_row_count: usize,
    /// Number of rows included in `summary` (capped at [`DEFAULT_PREVIEW_ROW_LIMIT`]).
    pub included_row_count: usize,
    /// `true` when additional rows were omitted to stay within the 100-row preview cap.
    pub truncated: bool,
    /// Redacted result table or `EXPLAIN` plan summary.
    pub summary: String,
    /// Complete redacted prompt ready for preview and Herdr delivery (no `@db` mention required).
    pub formatted_prompt: String,
    /// Total number of secret redactions applied across SQL, source config, and output.
    pub redaction_count: usize,
}

impl fmt::Debug for DbResultAgentPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbResultAgentPayload")
            .field("project_id", &self.project_id)
            .field("worktree_id", &self.worktree_id)
            .field("source_id", &self.source_id)
            .field("engine", &self.engine)
            .field("environment", &self.environment)
            .field("kind", &self.kind)
            .field("query_id", &self.query_id)
            .field("elapsed_ms", &self.elapsed_ms)
            .field("included_row_count", &self.included_row_count)
            .field("redaction_count", &self.redaction_count)
            .field("prompt_len", &self.formatted_prompt.len())
            .finish_non_exhaustive()
    }
}

/// Callback routing a [`DbResultAgentPayload`] to the active worktree's agent (`KOVA-109`).
pub type DbResultAgentSink = Arc<dyn Fn(DbResultAgentPayload) -> Result<(), String> + Send + Sync>;

/// Redacts secrets from SQL text, covering:
/// - generic credentials, URIs, tokens, JWTs, PEM blocks (`redact_handoff_text`)
/// - SQL assignments/comparisons against secret-named columns (including quoted identifiers)
///   such as `WHERE "api_key" = 'xyz'` or `SET password = 'abc'`
/// - `INSERT INTO tbl (col1, password, ...) VALUES ('a', 'secret', ...)` positional literals.
///
/// Returns `(redacted_sql, redaction_count)`.
#[must_use]
pub fn redact_sql_values(sql: &str) -> (String, usize) {
    let (after_generic, mut count) = redact_handoff_text(sql);
    let (after_cmp, cmp_n) = redact_sql_column_comparisons(&after_generic);
    count += cmp_n;
    let (after_insert, ins_n) = redact_sql_insert_values(&after_cmp);
    count += ins_n;
    (after_insert, count)
}

/// Redacts a single [`DbValue`] for `column_name` before preview or agent handoff.
///
/// Any non-null value in a secret-named column (such as `password`, `api_key`, `token`,
/// `secret`, `private_key`, `dsn`, `credential`) is replaced with `[REDACTED]`.
/// Non-secret columns are still scanned by [`redact_handoff_text`] for embedded credentials.
#[must_use]
pub fn redact_db_value_for_column(column_name: &str, value: &DbValue) -> (DbValue, usize) {
    if is_handoff_secret_env_key(column_name) {
        return match value {
            DbValue::Null => (DbValue::Null, 0),
            DbValue::Text(s) if s == REDACTED_PLACEHOLDER => (value.clone(), 0),
            _ => (DbValue::Text(REDACTED_PLACEHOLDER.to_owned()), 1),
        };
    }

    match value {
        DbValue::Text(s) => {
            let (clean, n) = redact_handoff_text(s);
            (DbValue::Text(clean), n)
        }
        DbValue::Json(s) => {
            let (clean, n) = redact_handoff_text(s);
            (DbValue::Json(clean), n)
        }
        DbValue::Decimal(s) => {
            let (clean, n) = redact_handoff_text(s);
            (DbValue::Decimal(clean), n)
        }
        DbValue::Timestamp(s) => {
            let (clean, n) = redact_handoff_text(s);
            (DbValue::Timestamp(clean), n)
        }
        DbValue::Uuid(s) => {
            let (clean, n) = redact_handoff_text(s);
            (DbValue::Uuid(clean), n)
        }
        DbValue::Null | DbValue::Bool(_) | DbValue::Int(_) | DbValue::Float(_) => {
            (value.clone(), 0)
        }
        DbValue::Bytes(bytes) => {
            if let Ok(text) = std::str::from_utf8(bytes) {
                let (clean, n) = redact_handoff_text(text);
                if n > 0 {
                    return (DbValue::Text(clean), n);
                }
            }
            (value.clone(), 0)
        }
    }
}

/// Packages the active [`ResultTabState`] (DB Results or EXPLAIN output) into a fully
/// redacted [`DbResultAgentPayload`] targeting `(project_id, worktree_id)`.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "assembles redacted DB result/EXPLAIN prompt from all QueryOutcome variants in one place"
)]
pub fn build_db_result_agent_payload(
    project_id: ProjectId,
    worktree_id: WorktreeId,
    tab: &ResultTabState,
    source_config: Option<&DataSourceConfig>,
) -> DbResultAgentPayload {
    let mut redactions = 0usize;

    let (source_name, name_redactions) = redact_handoff_text(&tab.source_name);
    redactions += name_redactions;

    let raw_source_summary = source_config.map_or_else(
        || format!("{} ({})", tab.source_id.as_str(), tab.engine.display_name()),
        DataSourceConfig::preview_url,
    );
    let (source_summary, summary_redactions) = redact_handoff_text(&raw_source_summary);
    redactions += summary_redactions;

    let (redacted_sql, sql_n) = redact_sql_values(&tab.sql);
    redactions += sql_n;

    let kind = if tab.is_explain || kova_tools::db::is_explain_sql(&tab.sql) {
        DbResultAgentKind::ExplainPlan
    } else {
        DbResultAgentKind::QueryResult
    };

    let (elapsed_ms, total_row_count, included_row_count, truncated, summary) = match &tab.outcome {
        QueryOutcome::Rows(grid) => {
            let use_selected = grid
                .selection
                .selected_rect()
                .is_some_and(|((r0, c0), (r1, c1))| r1 > r0 || c1 > c0);
            let scope = if use_selected {
                ExportScope::SelectedRows
            } else {
                ExportScope::FilteredRows
            };
            let (cols, owned_rows) = grid.export_scope_rows(scope);
            let total_rows = owned_rows.len();
            let capped_len = total_rows.min(DEFAULT_PREVIEW_ROW_LIMIT);
            let is_truncated = total_rows > DEFAULT_PREVIEW_ROW_LIMIT || grid.page.has_more;

            let mut redacted_rows: Vec<Vec<DbValue>> = Vec::with_capacity(capped_len);
            for row in owned_rows.iter().take(capped_len) {
                let mut clean_row = Vec::with_capacity(cols.len());
                for (col_idx, col) in cols.iter().enumerate() {
                    let cell = row.get(col_idx).unwrap_or(&DbValue::Null);
                    let (clean_cell, n) = redact_db_value_for_column(&col.name, cell);
                    redactions += n;
                    clean_row.push(clean_cell);
                }
                redacted_rows.push(clean_row);
            }

            let summary_text = if kind == DbResultAgentKind::ExplainPlan {
                let raw_plan = format_explain_summary(&cols, &redacted_rows);
                let (clean_plan, plan_n) = redact_sql_values(&raw_plan);
                redactions += plan_n;
                clean_plan
            } else {
                let row_refs: Vec<&[DbValue]> = redacted_rows.iter().map(Vec::as_slice).collect();
                export_markdown(&cols, &row_refs)
            };
            (
                grid.page.execution_ms,
                total_rows,
                capped_len,
                is_truncated,
                summary_text,
            )
        }
        QueryOutcome::StatementOk {
            affected_rows,
            execution_ms,
            message,
        } => {
            let (clean_msg, n) = redact_handoff_text(message);
            redactions += n;
            let text = if clean_msg.is_empty() {
                format!("Statement succeeded ({affected_rows} row(s) affected).")
            } else {
                format!("Statement succeeded: {clean_msg} ({affected_rows} row(s) affected).")
            };
            (*execution_ms, 0, 0, false, text)
        }
        QueryOutcome::Error(err_state) => {
            let (clean_err, n) = redact_handoff_text(&err_state.info.format_copy_text());
            redactions += n;
            (err_state.info.execution_ms, 0, 0, false, clean_err)
        }
        QueryOutcome::Cancelled { execution_ms } => (
            *execution_ms,
            0,
            0,
            false,
            format!("Query cancelled after {execution_ms} ms."),
        ),
        QueryOutcome::Loading { .. } => (0, 0, 0, false, "Query is still executing.".to_owned()),
    };

    let mut prompt = String::with_capacity(summary.len() + redacted_sql.len() + 256);
    let _ = writeln!(prompt, "# {} Handoff", kind.title());
    let _ = writeln!(prompt, "- Worktree: `{}`", worktree_id.as_str());
    let _ = writeln!(
        prompt,
        "- Data Source: `{}` (`{}`, {})",
        source_name,
        tab.engine.display_name(),
        tab.environment.display_name()
    );
    let _ = writeln!(prompt, "- Connection: `{source_summary}`");
    let _ = writeln!(prompt, "- Elapsed: {elapsed_ms} ms");
    if included_row_count > 0 || total_row_count > 0 {
        if truncated {
            let _ = writeln!(
                prompt,
                "- Rows: {included_row_count} of {total_row_count} (preview capped at {DEFAULT_PREVIEW_ROW_LIMIT} rows)"
            );
        } else {
            let _ = writeln!(prompt, "- Rows: {included_row_count}");
        }
    }
    let _ = writeln!(prompt);
    let _ = writeln!(prompt, "## SQL");
    let _ = writeln!(prompt, "```sql");
    let _ = writeln!(prompt, "{}", redacted_sql.trim());
    let _ = writeln!(prompt, "```");
    let _ = writeln!(prompt);
    let section = match kind {
        DbResultAgentKind::ExplainPlan => "## Query Plan (EXPLAIN)",
        DbResultAgentKind::QueryResult => "## Selected Result Summary",
    };
    let _ = writeln!(prompt, "{section}");
    let _ = writeln!(prompt, "{}", summary.trim());

    let (formatted_prompt, extra_n) = redact_handoff_text(&prompt);
    redactions += extra_n;

    DbResultAgentPayload {
        project_id,
        worktree_id,
        source_id: tab.source_id.clone(),
        source_name,
        source_summary,
        engine: tab.engine,
        environment: tab.environment,
        kind,
        query_id: tab.query_id,
        sql: redacted_sql,
        elapsed_ms,
        total_row_count,
        included_row_count,
        truncated,
        summary,
        formatted_prompt,
        redaction_count: redactions,
    }
}

fn format_explain_summary(
    columns: &[crate::database::GridColumnMeta],
    rows: &[Vec<DbValue>],
) -> String {
    if rows.is_empty() {
        return "EXPLAIN returned no plan rows.".to_owned();
    }
    // Single-column Postgres EXPLAIN or SQLite detail-focused plans read best as plain plan lines;
    // multi-column MySQL/SQLite plans render cleanly as a Markdown table.
    if columns.len() == 1 {
        let mut out = String::from("```text\n");
        for row in rows {
            if let Some(cell) = row.first() {
                let _ = writeln!(out, "{}", cell.display_compact());
            }
        }
        out.push_str("```");
        return out;
    }
    let row_refs: Vec<&[DbValue]> = rows.iter().map(Vec::as_slice).collect();
    export_markdown(columns, &row_refs)
}

/// Redacts SQL comparisons like `"api_key" = 'secret'`, `` `password` = 'abc' ``, or
/// `u.access_token LIKE 'tok%'` when the left-hand column name is secret-like.
fn redact_sql_column_comparisons(sql: &str) -> (String, usize) {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut count = 0usize;

    while i < len {
        // Parse an optional quoted or bare SQL identifier (possibly table-qualified like `u.password`).
        let ident_start = i;
        let ident_name = if let Some((name, next_i)) = parse_sql_identifier(sql, i) {
            i = next_i;
            Some(name)
        } else {
            let ch = sql[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        };

        out.push_str(&sql[ident_start..i]);
        let Some(col_name) = ident_name else {
            continue;
        };
        if !is_handoff_secret_env_key(&col_name) {
            continue;
        }

        // Look ahead for whitespace + SQL comparison operator (`=`, `!=`, `<>`, `LIKE`, `ILIKE`).
        let mut look = skip_ascii_ws(bytes, i);
        let op_end = if bytes.get(look) == Some(&b'=') {
            Some(look + 1)
        } else if bytes.get(look..look + 2) == Some(b"!=")
            || bytes.get(look..look + 2) == Some(b"<>")
        {
            Some(look + 2)
        } else if starts_with_keyword_ci(sql, look, "LIKE") {
            Some(look + 4)
        } else if starts_with_keyword_ci(sql, look, "ILIKE") {
            Some(look + 5)
        } else {
            None
        };

        let Some(after_op) = op_end else {
            continue;
        };
        look = skip_ascii_ws(bytes, after_op);
        if bytes.get(look) != Some(&b'\'') {
            continue;
        }

        if let Some(lit_end) = scan_single_quoted_sql_literal(bytes, look) {
            let inner = &sql[look + 1..lit_end - 1];
            out.push_str(&sql[i..=look]);
            if inner == REDACTED_PLACEHOLDER {
                out.push_str(inner);
            } else {
                out.push_str(REDACTED_PLACEHOLDER);
                count += 1;
            }
            out.push('\'');
            i = lit_end;
        }
    }

    (out, count)
}

/// Redacts positional string literals inside `INSERT INTO tbl (col1, secret_col, ...) VALUES (...)`.
fn redact_sql_insert_values(sql: &str) -> (String, usize) {
    let lower = sql.to_ascii_lowercase();
    let Some(insert_pos) = lower.find("insert") else {
        return (sql.to_owned(), 0);
    };
    let Some(values_rel) = lower[insert_pos..].find("values") else {
        return (sql.to_owned(), 0);
    };
    let values_pos = insert_pos + values_rel;
    let header = &sql[insert_pos..values_pos];
    let (Some(open_cols), Some(close_cols)) = (header.find('('), header.rfind(')')) else {
        return (sql.to_owned(), 0);
    };
    if close_cols <= open_cols {
        return (sql.to_owned(), 0);
    }

    let secret_col_indices: Vec<usize> = header[open_cols + 1..close_cols]
        .split(',')
        .enumerate()
        .filter_map(|(idx, col)| {
            let clean = col
                .trim()
                .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
            is_handoff_secret_env_key(clean).then_some(idx)
        })
        .collect();
    if secret_col_indices.is_empty() {
        return (sql.to_owned(), 0);
    }

    let mut out = String::with_capacity(sql.len());
    out.push_str(&sql[..values_pos]);
    let tail = &sql[values_pos..];
    let bytes = tail.as_bytes();
    let mut i = 0usize;
    let mut count = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'(' {
            let ch = tail[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        // Inside a VALUES tuple `(v0, v1, ...)`
        out.push('(');
        i += 1;
        let mut col_idx = 0usize;
        let mut depth = 1usize;

        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'\'' => {
                    if let Some(lit_end) = scan_single_quoted_sql_literal(bytes, i) {
                        let inner = &tail[i + 1..lit_end - 1];
                        if depth == 1
                            && secret_col_indices.contains(&col_idx)
                            && inner != REDACTED_PLACEHOLDER
                        {
                            out.push('\'');
                            out.push_str(REDACTED_PLACEHOLDER);
                            out.push('\'');
                            count += 1;
                        } else {
                            out.push_str(&tail[i..lit_end]);
                        }
                        i = lit_end;
                    } else {
                        out.push('\'');
                        i += 1;
                    }
                }
                b'(' => {
                    depth += 1;
                    out.push('(');
                    i += 1;
                }
                b')' => {
                    depth -= 1;
                    out.push(')');
                    i += 1;
                }
                b',' if depth == 1 => {
                    col_idx += 1;
                    out.push(',');
                    i += 1;
                }
                _ => {
                    let ch = tail[i..].chars().next().unwrap_or(' ');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
    }

    (out, count)
}

fn parse_sql_identifier(sql: &str, start: usize) -> Option<(String, usize)> {
    let bytes = sql.as_bytes();
    let &first = bytes.get(start)?;
    if matches!(first, b'"' | b'`') {
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == first {
                if bytes.get(i + 1) == Some(&first) {
                    i += 2;
                    continue;
                }
                return Some((sql[start + 1..i].to_owned(), i + 1));
            }
            i += 1;
        }
        return None;
    }
    if first.is_ascii_alphabetic() || first == b'_' {
        let mut i = start + 1;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        return Some((sql[start..i].to_owned(), i));
    }
    None
}

fn skip_ascii_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn starts_with_keyword_ci(sql: &str, pos: usize, keyword: &str) -> bool {
    let Some(slice) = sql.get(pos..pos + keyword.len()) else {
        return false;
    };
    if !slice.eq_ignore_ascii_case(keyword) {
        return false;
    }
    let next = sql.as_bytes().get(pos + keyword.len());
    next.is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
}

fn scan_single_quoted_sql_literal(bytes: &[u8], quote_start: usize) -> Option<usize> {
    if bytes.get(quote_start) != Some(&b'\'') {
        return None;
    }
    let mut i = quote_start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return Some(i + 1);
        }
        i += 1;
    }
    None
}
