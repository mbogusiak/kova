//! Asynchronous database driver abstraction and dialect implementations.

#[cfg(feature = "db-drivers")]
pub(crate) mod mysql;
#[cfg(feature = "db-drivers")]
pub(crate) mod postgres;
#[cfg(feature = "db-drivers")]
pub(crate) mod sqlite;

#[cfg(feature = "db-drivers")]
use std::fmt;
#[cfg(feature = "db-drivers")]
use std::future::Future;
#[cfg(feature = "db-drivers")]
use std::pin::Pin;
#[cfg(feature = "db-drivers")]
use std::time::Duration;

#[cfg(feature = "db-drivers")]
use kova_config::{ConnectionProfile, DatabaseDialect};

use crate::db::error::DbError;
#[cfg(feature = "db-drivers")]
use crate::db::model::{CellValue, QueryCancelHandle, QueryResultSet};
#[cfg(feature = "db-drivers")]
use crate::db::secrets::ConnectionSecrets;

/// Boxed future returned by [`DbConnection`] driver methods.
#[cfg(feature = "db-drivers")]
pub(crate) type DbFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DbError>> + Send + 'a>>;

/// Unified asynchronous connection contract implemented by every dialect driver.
#[cfg(feature = "db-drivers")]
pub(crate) trait DbConnection: Send + Sync + fmt::Debug {
    /// Dialect of this connection.
    fn dialect(&self) -> DatabaseDialect;

    /// Cached server version string discovered during connect/handshake.
    fn server_version(&self) -> Option<&str>;

    /// Lightweight connectivity check (`SELECT 1`).
    fn ping<'a>(&'a self, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()>;

    /// Executes a SQL statement (or multi-statement script) with row limit `max_rows`
    /// and optional active schema context (`SET search_path` / `USE`).
    fn execute<'a>(
        &'a self,
        sql: &'a str,
        max_rows: usize,
        schema: Option<&'a str>,
        cancel: &'a QueryCancelHandle,
    ) -> DbFuture<'a, QueryResultSet>;

    /// Executes a single parameterized SQL statement with bound [`CellValue`] arguments.
    fn execute_params<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [CellValue],
        max_rows: usize,
        schema: Option<&'a str>,
        cancel: &'a QueryCancelHandle,
    ) -> DbFuture<'a, QueryResultSet>;

    /// Starts an explicit transaction on this pinned connection.
    fn begin<'a>(&'a self, read_only: bool, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()>;

    /// Commits the active explicit transaction.
    fn commit<'a>(&'a self, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()>;

    /// Rolls back the active explicit transaction (best-effort during cleanup/drop).
    fn rollback(&self) -> DbFuture<'_, ()>;

    /// Returns `false` if the underlying connection or actor task has terminated.
    fn is_healthy(&self) -> bool;
}

/// Opens a direct (or SSH-tunneled endpoint) connection for `profile`.
#[cfg(feature = "db-drivers")]
pub(crate) async fn open_connection(
    profile: &ConnectionProfile,
    secrets: &ConnectionSecrets,
    endpoint_override: Option<(String, u16)>,
    cancel: &QueryCancelHandle,
) -> Result<Box<dyn DbConnection>, DbError> {
    if cancel.is_cancelled() {
        return Err(DbError::Cancelled);
    }

    match profile.dialect {
        DatabaseDialect::Sqlite => {
            let conn = sqlite::SqliteConnection::connect(profile, cancel).await?;
            Ok(Box::new(conn))
        }
        DatabaseDialect::Postgres => {
            let conn =
                postgres::PostgresConnection::connect(profile, secrets, endpoint_override, cancel)
                    .await?;
            Ok(Box::new(conn))
        }
        DatabaseDialect::MySql | DatabaseDialect::MariaDb => {
            let conn = mysql::MySqlConnection::connect(profile, secrets, endpoint_override, cancel)
                .await?;
            Ok(Box::new(conn))
        }
    }
}

/// Runs `fut` with optional `timeout` and `cancel` racing.
#[cfg(feature = "db-drivers")]
pub(crate) async fn await_with_cancel_and_timeout<T, F>(
    fut: F,
    timeout: Option<Duration>,
    operation: &str,
    cancel: &QueryCancelHandle,
) -> Result<T, DbError>
where
    F: Future<Output = Result<T, DbError>>,
{
    if cancel.is_cancelled() {
        return Err(DbError::Cancelled);
    }
    let mut cancel_rx = cancel.subscribe();

    match timeout {
        Some(limit) => {
            tokio::select! {
                res = fut => res,
                _ = cancel_rx.changed() => Err(DbError::Cancelled),
                () = tokio::time::sleep(limit) => {
                    Err(DbError::Timeout(format!(
                        "{operation} timed out after {}s",
                        limit.as_secs()
                    )))
                }
            }
        }
        None => {
            tokio::select! {
                res = fut => res,
                _ = cancel_rx.changed() => Err(DbError::Cancelled),
            }
        }
    }
}

/// Validates that `sql` contains only read-only statements when `read_only` is `true`.
///
/// Inspects every semicolon-delimited statement (ignoring comments and quoted literals)
/// so compound batches like `SELECT 1; DROP TABLE users` are rejected cleanly.
pub(crate) fn ensure_read_only_sql(read_only: bool, sql: &str) -> Result<(), DbError> {
    if !read_only {
        return Ok(());
    }

    for stmt in split_sql_statements(sql) {
        let trimmed = strip_leading_sql_comments(stmt).trim();
        if trimmed.is_empty() {
            continue;
        }
        let first_kw = first_sql_keyword(trimmed).to_ascii_uppercase();
        let allowed = match first_kw.as_str() {
            "SELECT" | "SHOW" | "DESCRIBE" | "DESC" | "VALUES" | "TABLE" | "COMMIT"
            | "ROLLBACK" | "END" => true,
            "WITH" | "EXPLAIN" => !contains_unquoted_mutating_keyword(trimmed),
            "BEGIN" | "START" => !contains_unquoted_read_write(trimmed),
            "PRAGMA" => !trimmed.contains('='),
            _ => false,
        };
        if !allowed {
            let label = if first_kw.is_empty() {
                "<unknown>".to_owned()
            } else {
                first_kw
            };
            return Err(DbError::ReadOnlyViolation(format!(
                "statement `{label}` is blocked on a read-only connection"
            )));
        }
    }

    Ok(())
}

/// Splits a SQL script into individual statements on top-level `;` delimiters,
/// respecting single-quoted, double-quoted, backtick-quoted, and comment spans.
pub(crate) fn split_sql_statements(sql: &str) -> Vec<&str> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;

    while i < len {
        match bytes[i] {
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(len);
            }
            quote @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && quote == b'\'' && i + 1 < len {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        if i + 1 < len && bytes[i + 1] == quote {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'$' => {
                if let Some(tag_len) = parse_dollar_quote_tag(&bytes[i..]) {
                    let tag = &bytes[i..i + tag_len];
                    i += tag_len;
                    while i < len {
                        if bytes[i..].starts_with(tag) {
                            i += tag_len;
                            break;
                        }
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            b';' => {
                let slice = &sql[start..i];
                if !strip_leading_sql_comments(slice).trim().is_empty() {
                    out.push(slice);
                }
                start = i + 1;
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    if start < len {
        let tail = &sql[start..];
        if !strip_leading_sql_comments(tail).trim().is_empty() {
            out.push(tail);
        }
    }

    out
}

fn parse_dollar_quote_tag(bytes: &[u8]) -> Option<usize> {
    if bytes.first().copied() != Some(b'$') {
        return None;
    }
    let mut j = 1usize;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'$' {
            return Some(j + 1);
        }
        let valid = if j == 1 {
            b.is_ascii_alphabetic() || b == b'_'
        } else {
            b.is_ascii_alphanumeric() || b == b'_'
        };
        if !valid {
            return None;
        }
        j += 1;
    }
    None
}

fn strip_leading_sql_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("--") {
            match rest.find('\n') {
                Some(idx) => s = &rest[idx + 1..],
                None => return "",
            }
        } else if let Some(rest) = s.strip_prefix("/*") {
            match rest.find("*/") {
                Some(idx) => s = &rest[idx + 2..],
                None => return "",
            }
        } else {
            return s;
        }
    }
}

fn first_sql_keyword(s: &str) -> &str {
    let trimmed = s.trim_start_matches('(').trim_start();
    let end = trimmed
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(trimmed.len());
    &trimmed[..end]
}

fn unquoted_sql_keywords(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut words = Vec::new();

    while i < len {
        match bytes[i] {
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(len);
            }
            quote @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && quote == b'\'' && i + 1 < len {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        if i + 1 < len && bytes[i + 1] == quote {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                words.push(sql[start..i].to_ascii_uppercase());
            }
            _ => {
                i += 1;
            }
        }
    }
    words
}

fn contains_unquoted_mutating_keyword(sql: &str) -> bool {
    const MUTATING: [&str; 15] = [
        "INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "CREATE", "ALTER", "DROP", "TRUNCATE",
        "GRANT", "REVOKE", "ATTACH", "DETACH", "VACUUM", "REINDEX",
    ];
    unquoted_sql_keywords(sql)
        .iter()
        .any(|kw| MUTATING.contains(&kw.as_str()))
}

fn contains_unquoted_read_write(sql: &str) -> bool {
    let words = unquoted_sql_keywords(sql);
    words
        .windows(2)
        .any(|pair| pair[0] == "READ" && pair[1] == "WRITE")
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use super::{ensure_read_only_sql, split_sql_statements};
    use crate::db::error::DbError;

    #[test]
    fn read_only_guard_allows_queries_and_blocks_mutations() {
        ensure_read_only_sql(true, "  -- comment\nSELECT * FROM users;").expect("select ok");
        ensure_read_only_sql(
            true,
            "/* header */ WITH cte AS (SELECT 1) SELECT * FROM cte",
        )
        .expect("cte ok");
        ensure_read_only_sql(true, "PRAGMA table_info('users')").expect("read pragma ok");

        for bad in [
            "INSERT INTO users VALUES (1)",
            "SELECT 1; DELETE FROM users;",
            "UPDATE users SET name = 'x'",
            "DROP TABLE users",
            "PRAGMA journal_mode = WAL",
        ] {
            let err = ensure_read_only_sql(true, bad).expect_err("must block mutation");
            assert!(matches!(err, DbError::ReadOnlyViolation(_)), "got {err:?}");
        }

        ensure_read_only_sql(false, "DROP TABLE users").expect("writable allows DDL");
    }

    #[test]
    fn sql_splitter_ignores_semicolons_in_quotes_and_comments() {
        let script = "SELECT 'a;b' -- semi ; in comment\n; /* ; */ INSERT INTO t VALUES (1);";
        let stmts = split_sql_statements(script);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("'a;b'"));
        assert!(stmts[1].contains("INSERT INTO t"));
    }
}
