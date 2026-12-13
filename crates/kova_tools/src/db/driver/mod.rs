//! Asynchronous database driver abstraction and dialect implementations.

#[cfg(feature = "db-drivers")]
pub(crate) mod mongodb;
#[cfg(feature = "db-drivers")]
pub(crate) mod mysql;
#[cfg(feature = "db-drivers")]
pub(crate) mod postgres;
#[cfg(feature = "db-drivers")]
pub(crate) mod redis;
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
use kova_config::ConnectionProfile;
use kova_config::DatabaseDialect;

use crate::db::error::DbError;
#[cfg(feature = "db-drivers")]
use crate::db::model::{CellValue, QueryCancelHandle, QueryResultSet};
#[cfg(any(feature = "db-drivers", test))]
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
        DatabaseDialect::MongoDb => {
            let conn =
                mongodb::MongoDbConnection::connect(profile, secrets, endpoint_override, cancel)
                    .await?;
            Ok(Box::new(conn))
        }
        DatabaseDialect::Redis => {
            let conn = redis::RedisConnection::connect(profile, secrets, endpoint_override, cancel)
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

/// Dispatches read-only / destructive command enforcement according to `dialect`.
pub(crate) fn ensure_read_only_for_dialect(
    dialect: DatabaseDialect,
    read_only: bool,
    command: &str,
) -> Result<(), DbError> {
    match dialect {
        DatabaseDialect::Postgres
        | DatabaseDialect::MySql
        | DatabaseDialect::MariaDb
        | DatabaseDialect::Sqlite => ensure_read_only_sql(read_only, command),
        DatabaseDialect::MongoDb => ensure_read_only_mongodb(read_only, command),
        DatabaseDialect::Redis => ensure_read_only_redis(read_only, command),
    }
}

/// Blocks mutating or destructive `MongoDB` commands when `read_only` is `true`
/// (including every `EnvironmentTag::Prod` profile).
pub(crate) fn ensure_read_only_mongodb(read_only: bool, command: &str) -> Result<(), DbError> {
    if !read_only {
        return Ok(());
    }
    let trimmed = command.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let lower = trimmed.to_ascii_lowercase();

    // Allow explicit read-only shell shortcuts and Explorer preview SELECTs.
    if lower == "show dbs"
        || lower == "show databases"
        || lower == "show collections"
        || lower.starts_with("select ")
        || lower.starts_with("find ")
    {
        return Ok(());
    }

    if let Some(rest) = trimmed.strip_prefix("db.") {
        let method = rest
            .split_once('.')
            .and_then(|(_, after)| after.split('(').next())
            .map(str::trim)
            .unwrap_or_default();
        let allowed = matches!(
            method,
            "find"
                | "findOne"
                | "count"
                | "countDocuments"
                | "estimatedDocumentCount"
                | "distinct"
                | "getIndexes"
                | "stats"
                | "explain"
        ) || (method == "aggregate"
            && !lower.contains("\"$out\"")
            && !lower.contains("\"$merge\""));
        if allowed {
            return Ok(());
        }
        let label = if method.is_empty() {
            "<unknown>"
        } else {
            method
        };
        return Err(DbError::ReadOnlyViolation(format!(
            "MongoDB operation `{label}` is blocked on a read-only/PROD connection"
        )));
    }

    if trimmed.starts_with('{') {
        let parsed: serde_json::Value = serde_json::from_str(trimmed).map_err(|_| {
            DbError::ReadOnlyViolation(
                "malformed MongoDB JSON command is blocked on a read-only/PROD connection"
                    .to_owned(),
            )
        })?;
        let Some(obj) = parsed.as_object() else {
            return Err(DbError::ReadOnlyViolation(
                "non-object MongoDB command is blocked on a read-only/PROD connection".to_owned(),
            ));
        };
        let cmd_key = obj
            .keys()
            .find(|k| !k.starts_with('$'))
            .map_or("<unknown>", String::as_str);
        let allowed = matches!(
            cmd_key,
            "find"
                | "count"
                | "distinct"
                | "listDatabases"
                | "listCollections"
                | "listIndexes"
                | "collStats"
                | "dbStats"
                | "ping"
                | "hello"
                | "isMaster"
                | "ismaster"
                | "buildInfo"
                | "serverStatus"
                | "explain"
        ) || (cmd_key == "aggregate"
            && !lower.contains("\"$out\"")
            && !lower.contains("\"$merge\""));
        if allowed {
            return Ok(());
        }
        return Err(DbError::ReadOnlyViolation(format!(
            "MongoDB command `{cmd_key}` is blocked on a read-only/PROD connection"
        )));
    }

    Err(DbError::ReadOnlyViolation(
        "MongoDB command is blocked on a read-only/PROD connection".to_owned(),
    ))
}

/// Blocks mutating or destructive `Redis` commands when `read_only` is `true`
/// (including every `EnvironmentTag::Prod` profile).
pub(crate) fn ensure_read_only_redis(read_only: bool, command: &str) -> Result<(), DbError> {
    if !read_only {
        return Ok(());
    }
    let trimmed = command.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    // Allow Database Explorer's `SELECT * FROM "<db>"."<key>"` preview syntax.
    if trimmed.to_ascii_uppercase().starts_with("SELECT * FROM ") {
        return Ok(());
    }

    let tokens = tokenize_redis_command(trimmed)?;
    let Some(first) = tokens.first() else {
        return Ok(());
    };
    let verb = first.to_ascii_uppercase();
    let second = tokens.get(1).map(|s| s.to_ascii_uppercase());

    let allowed = match verb.as_str() {
        "PING" | "ECHO" | "INFO" | "DBSIZE" | "SELECT" | "SCAN" | "KEYS" | "TYPE" | "TTL"
        | "PTTL" | "EXPIRETIME" | "PEXPIRETIME" | "EXISTS" | "GET" | "MGET" | "STRLEN"
        | "GETRANGE" | "HGET" | "HGETALL" | "HKEYS" | "HVALS" | "HLEN" | "HEXISTS" | "HMGET"
        | "HSCAN" | "LRANGE" | "LLEN" | "LINDEX" | "SMEMBERS" | "SCARD" | "SISMEMBER" | "SSCAN"
        | "ZRANGE" | "ZCARD" | "ZSCORE" | "ZCOUNT" | "ZSCAN" | "XLEN" | "XRANGE" | "XREVRANGE"
        | "XINFO" | "TIME" | "ROLE" | "KEYSPACE" => true,
        "CONFIG" => matches!(second.as_deref(), Some("GET")),
        "CLIENT" => matches!(second.as_deref(), Some("LIST" | "INFO" | "ID" | "GETNAME")),
        "ACL" => matches!(second.as_deref(), Some("WHOAMI" | "LIST" | "USERS")),
        "CLUSTER" => matches!(second.as_deref(), Some("INFO" | "NODES" | "SLOTS")),
        "MEMORY" => matches!(second.as_deref(), Some("USAGE" | "STATS" | "DOCTOR")),
        "OBJECT" => matches!(
            second.as_deref(),
            Some("ENCODING" | "FREQ" | "IDLETIME" | "REFCOUNT")
        ),
        _ => false,
    };

    if !allowed {
        return Err(DbError::ReadOnlyViolation(format!(
            "Redis command `{verb}` is blocked on a read-only/PROD connection"
        )));
    }
    Ok(())
}

/// Tokenizes a single Redis CLI command line, supporting single/double quoted arguments.
pub(crate) fn tokenize_redis_command(input: &str) -> Result<Vec<String>, DbError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut in_token = false;

    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            '"' | '\'' => {
                in_token = true;
                let quote = ch;
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    if inner == '\\'
                        && quote == '"'
                        && let Some(escaped) = chars.next()
                    {
                        match escaped {
                            'n' => current.push('\n'),
                            'r' => current.push('\r'),
                            't' => current.push('\t'),
                            other => current.push(other),
                        }
                        continue;
                    }
                    if inner == quote {
                        closed = true;
                        break;
                    }
                    current.push(inner);
                }
                if !closed {
                    return Err(DbError::Validation(
                        "unterminated quoted string in Redis command".to_owned(),
                    ));
                }
            }
            other => {
                in_token = true;
                current.push(other);
            }
        }
    }

    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

/// Redacts any known secret values and URL/AUTH credential patterns from `text`
/// before returning errors or writing diagnostics.
#[cfg(any(feature = "db-drivers", test))]
#[must_use]
pub(crate) fn redact_secrets_in_text(text: &str, secrets: &ConnectionSecrets) -> String {
    let mut out = text.to_owned();
    for secret in [
        secrets.db_password.as_deref(),
        secrets.ssh_password.as_deref(),
        secrets.ssh_passphrase.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    // Redact `scheme://user:password@host` URL userinfo if echoed by any driver or server.
    for scheme in ["mongodb://", "mongodb+srv://", "redis://", "rediss://"] {
        if let Some(start) = out.find(scheme) {
            let after = start + scheme.len();
            if let Some(at_rel) = out[after..].find('@') {
                let auth_slice = &out[after..after + at_rel];
                if let Some(colon_rel) = auth_slice.find(':') {
                    let pass_start = after + colon_rel + 1;
                    let pass_end = after + at_rel;
                    out.replace_range(pass_start..pass_end, "[REDACTED]");
                }
            }
        }
    }
    out
}

/// Validates that `sql` contains only read-only statements when `read_only` is `true`.
///
/// Inspects every semicolon-delimited statement (ignoring comments and quoted literals)
/// so compound batches like `SELECT 1; DROP TABLE users` are rejected cleanly.
///
/// # Errors
///
/// Returns [`DbError::ReadOnlyViolation`] if `read_only` is `true` and any statement
/// performs a mutating or non-read-only operation.
pub fn ensure_read_only_sql(read_only: bool, sql: &str) -> Result<(), DbError> {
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

/// Returns `true` when the first non-comment SQL statement starts with `EXPLAIN`.
#[must_use]
pub fn is_explain_sql(sql: &str) -> bool {
    for stmt in split_sql_statements(sql) {
        let trimmed = strip_leading_sql_comments(stmt).trim();
        if trimmed.is_empty() {
            continue;
        }
        return first_sql_keyword(trimmed).eq_ignore_ascii_case("EXPLAIN");
    }
    false
}

/// Wraps `sql` in a dialect-appropriate `EXPLAIN` statement unless it already starts with `EXPLAIN`.
///
/// - `PostgreSQL`, `MySQL`, `MariaDB`: `EXPLAIN <sql>`
/// - `SQLite`: `EXPLAIN QUERY PLAN <sql>`
#[must_use]
pub fn wrap_explain_sql(sql: &str, dialect: DatabaseDialect) -> String {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() || is_explain_sql(trimmed) {
        return trimmed.to_owned();
    }
    match dialect {
        DatabaseDialect::Sqlite => format!("EXPLAIN QUERY PLAN {trimmed}"),
        DatabaseDialect::Postgres | DatabaseDialect::MySql | DatabaseDialect::MariaDb => {
            format!("EXPLAIN {trimmed}")
        }
        DatabaseDialect::MongoDb | DatabaseDialect::Redis => trimmed.to_owned(),
    }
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
    use kova_config::DatabaseDialect;

    use super::{
        ensure_read_only_for_dialect, ensure_read_only_sql, redact_secrets_in_text,
        split_sql_statements,
    };
    use crate::db::error::DbError;
    use crate::db::secrets::ConnectionSecrets;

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

    #[test]
    fn dialect_read_only_guard_blocks_mongodb_and_redis_mutations() {
        ensure_read_only_for_dialect(DatabaseDialect::MongoDb, true, r#"{"find": "orders"}"#)
            .expect("mongo find allowed");
        ensure_read_only_for_dialect(DatabaseDialect::MongoDb, true, "show collections")
            .expect("mongo show collections allowed");
        for bad_mongo in [
            r#"{"insert": "orders", "documents": [{"a": 1}]}"#,
            r#"{"delete": "orders", "deletes": []}"#,
            r#"{"drop": "orders"}"#,
            r#"{"aggregate": "orders", "pipeline": [{"$out": "other"}]}"#,
        ] {
            let err = ensure_read_only_for_dialect(DatabaseDialect::MongoDb, true, bad_mongo)
                .expect_err("must block mongo mutation");
            assert!(matches!(err, DbError::ReadOnlyViolation(_)), "got {err:?}");
        }

        ensure_read_only_for_dialect(DatabaseDialect::Redis, true, "GET user:1")
            .expect("redis GET allowed");
        ensure_read_only_for_dialect(DatabaseDialect::Redis, true, "TTL user:1")
            .expect("redis TTL allowed");
        for bad_redis in [
            "SET user:1 val",
            "DEL user:1",
            "FLUSHDB",
            "FLUSHALL",
            "EVAL \"return 1\" 0",
        ] {
            let err = ensure_read_only_for_dialect(DatabaseDialect::Redis, true, bad_redis)
                .expect_err("must block redis mutation");
            assert!(matches!(err, DbError::ReadOnlyViolation(_)), "got {err:?}");
        }
    }

    #[test]
    fn redact_secrets_in_text_strips_passwords_and_url_userinfo() {
        let secrets = ConnectionSecrets {
            db_password: Some("s3cr3t-pass!".to_owned().into()),
            ssh_password: None,
            ssh_passphrase: None,
        };
        let raw = "auth failed for mongodb://admin:s3cr3t-pass!@db.internal:27017/orders (pw=s3cr3t-pass!)";
        let clean = redact_secrets_in_text(raw, &secrets);
        assert!(!clean.contains("s3cr3t-pass!"));
        assert!(clean.contains("[REDACTED]"));

        let url_only = "cannot dial redis://default:other_secret@cache.internal:6379/0";
        let clean_url = redact_secrets_in_text(url_only, &ConnectionSecrets::default());
        assert!(!clean_url.contains("other_secret"));
        assert!(clean_url.contains("redis://default:[REDACTED]@cache.internal:6379/0"));
    }
}
