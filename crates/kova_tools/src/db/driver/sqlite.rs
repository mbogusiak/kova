//! `SQLite` driver backed by `rusqlite` (`bundled`) on a dedicated blocking actor.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kova_config::{ConnectionProfile, DatabaseDialect};
use rusqlite::types::{Value as SqliteValue, ValueRef};
use rusqlite::{Connection, ErrorCode, InterruptHandle, OpenFlags, params_from_iter};
use tokio::sync::{mpsc, oneshot};

use crate::db::driver::{
    DbConnection, DbFuture, await_with_cancel_and_timeout, ensure_read_only_sql,
    split_sql_statements,
};
use crate::db::error::DbError;
use crate::db::model::{CellValue, QueryCancelHandle, QueryResultSet, ResultColumn};

enum SqliteCommand {
    Ping {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    Execute {
        sql: String,
        max_rows: usize,
        reply: oneshot::Sender<Result<QueryResultSet, DbError>>,
    },
    ExecuteParams {
        sql: String,
        params: Vec<CellValue>,
        max_rows: usize,
        reply: oneshot::Sender<Result<QueryResultSet, DbError>>,
    },
    Begin {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    Commit {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    Rollback {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
}

/// Asynchronous handle to a pinned `SQLite` connection actor.
pub(crate) struct SqliteConnection {
    tx: mpsc::UnboundedSender<SqliteCommand>,
    interrupt: Arc<InterruptHandle>,
    server_version: Option<String>,
    read_only: bool,
    query_timeout: Duration,
    healthy: Arc<AtomicBool>,
}

impl fmt::Debug for SqliteConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteConnection")
            .field("server_version", &self.server_version)
            .field("read_only", &self.read_only)
            .field("healthy", &self.healthy.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl SqliteConnection {
    pub(crate) async fn connect(
        profile: &ConnectionProfile,
        cancel: &QueryCancelHandle,
    ) -> Result<Self, DbError> {
        let file_path = profile
            .file_path
            .clone()
            .ok_or_else(|| DbError::Validation("SQLite profile requires `file_path`".to_owned()))?;
        let read_only = profile.effective_read_only();
        let query_timeout = Duration::from_secs(profile.pool.query_timeout_secs.max(1));
        let connect_timeout = Duration::from_secs(profile.pool.connect_timeout_secs.max(1));

        let (ready_tx, ready_rx) = oneshot::channel();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SqliteCommand>();
        let healthy = Arc::new(AtomicBool::new(true));
        let healthy_clone = Arc::clone(&healthy);

        tokio::task::spawn_blocking(move || {
            let open_res = open_sqlite_connection(&file_path, read_only);
            let conn = match open_res {
                Ok(c) => c,
                Err(err) => {
                    healthy_clone.store(false, Ordering::Release);
                    drop(ready_tx.send(Err(err)));
                    return;
                }
            };

            let interrupt = Arc::new(conn.get_interrupt_handle());
            let version = conn
                .query_row("SELECT sqlite_version()", [], |row| row.get::<_, String>(0))
                .ok();

            if ready_tx.send(Ok((interrupt, version))).is_err() {
                return;
            }

            while let Some(cmd) = cmd_rx.blocking_recv() {
                match cmd {
                    SqliteCommand::Ping { reply } => {
                        let res = conn
                            .query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                            .map(|_| ())
                            .map_err(|e| map_sqlite_error(&e));
                        drop(reply.send(res));
                    }
                    SqliteCommand::Execute {
                        sql,
                        max_rows,
                        reply,
                    } => {
                        let res = execute_sqlite_script(&conn, &sql, max_rows, read_only);
                        drop(reply.send(res));
                    }
                    SqliteCommand::ExecuteParams {
                        sql,
                        params,
                        max_rows,
                        reply,
                    } => {
                        let res = execute_sqlite_params(&conn, &sql, &params, max_rows, read_only);
                        drop(reply.send(res));
                    }
                    SqliteCommand::Begin { reply } => {
                        let res = conn
                            .execute_batch("BEGIN")
                            .map_err(|e| map_sqlite_error(&e));
                        drop(reply.send(res));
                    }
                    SqliteCommand::Commit { reply } => {
                        let res = conn
                            .execute_batch("COMMIT")
                            .map_err(|e| map_sqlite_error(&e));
                        drop(reply.send(res));
                    }
                    SqliteCommand::Rollback { reply } => {
                        let res = conn
                            .execute_batch("ROLLBACK")
                            .map_err(|e| map_sqlite_error(&e));
                        drop(reply.send(res));
                    }
                }
            }
            healthy_clone.store(false, Ordering::Release);
        });

        let (interrupt, server_version) = await_with_cancel_and_timeout(
            async {
                ready_rx.await.map_err(|_| {
                    DbError::ConnectionFailed(
                        "SQLite worker thread terminated prematurely".to_owned(),
                    )
                })?
            },
            Some(connect_timeout),
            "SQLite connect",
            cancel,
        )
        .await?;

        Ok(Self {
            tx: cmd_tx,
            interrupt,
            server_version,
            read_only,
            query_timeout,
            healthy,
        })
    }

    fn register_interrupt(&self, cancel: &QueryCancelHandle) {
        let interrupt = Arc::clone(&self.interrupt);
        cancel.set_cancel_hook(Box::new(move || {
            Box::pin(async move {
                interrupt.interrupt();
                Ok(())
            })
        }));
    }
}

impl DbConnection for SqliteConnection {
    fn dialect(&self) -> DatabaseDialect {
        DatabaseDialect::Sqlite
    }

    fn server_version(&self) -> Option<&str> {
        self.server_version.as_deref()
    }

    fn ping<'a>(&'a self, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            self.register_interrupt(cancel);
            let (reply_tx, reply_rx) = oneshot::channel();
            self.tx
                .send(SqliteCommand::Ping { reply: reply_tx })
                .map_err(|_| DbError::ConnectionFailed("SQLite connection closed".to_owned()))?;
            let res = await_with_cancel_and_timeout(
                async {
                    reply_rx.await.map_err(|_| {
                        DbError::ConnectionFailed("SQLite actor dropped reply".to_owned())
                    })?
                },
                Some(self.query_timeout),
                "SQLite ping",
                cancel,
            )
            .await;
            cancel.clear_cancel_hook();
            res
        })
    }

    fn execute<'a>(
        &'a self,
        sql: &'a str,
        max_rows: usize,
        _schema: Option<&'a str>,
        cancel: &'a QueryCancelHandle,
    ) -> DbFuture<'a, QueryResultSet> {
        Box::pin(async move {
            ensure_read_only_sql(self.read_only, sql)?;
            self.register_interrupt(cancel);
            let (reply_tx, reply_rx) = oneshot::channel();
            self.tx
                .send(SqliteCommand::Execute {
                    sql: sql.to_owned(),
                    max_rows,
                    reply: reply_tx,
                })
                .map_err(|_| DbError::ConnectionFailed("SQLite connection closed".to_owned()))?;
            let res = await_with_cancel_and_timeout(
                async {
                    reply_rx.await.map_err(|_| {
                        DbError::ConnectionFailed("SQLite actor dropped reply".to_owned())
                    })?
                },
                Some(self.query_timeout),
                "SQLite query",
                cancel,
            )
            .await;
            cancel.clear_cancel_hook();
            res
        })
    }

    fn execute_params<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [CellValue],
        max_rows: usize,
        _schema: Option<&'a str>,
        cancel: &'a QueryCancelHandle,
    ) -> DbFuture<'a, QueryResultSet> {
        Box::pin(async move {
            ensure_read_only_sql(self.read_only, sql)?;
            self.register_interrupt(cancel);
            let (reply_tx, reply_rx) = oneshot::channel();
            self.tx
                .send(SqliteCommand::ExecuteParams {
                    sql: sql.to_owned(),
                    params: params.to_vec(),
                    max_rows,
                    reply: reply_tx,
                })
                .map_err(|_| DbError::ConnectionFailed("SQLite connection closed".to_owned()))?;
            let res = await_with_cancel_and_timeout(
                async {
                    reply_rx.await.map_err(|_| {
                        DbError::ConnectionFailed("SQLite actor dropped reply".to_owned())
                    })?
                },
                Some(self.query_timeout),
                "SQLite parameterized query",
                cancel,
            )
            .await;
            cancel.clear_cancel_hook();
            res
        })
    }

    fn begin<'a>(&'a self, _read_only: bool, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            self.register_interrupt(cancel);
            let (reply_tx, reply_rx) = oneshot::channel();
            self.tx
                .send(SqliteCommand::Begin { reply: reply_tx })
                .map_err(|_| DbError::ConnectionFailed("SQLite connection closed".to_owned()))?;
            let res = await_with_cancel_and_timeout(
                async {
                    reply_rx.await.map_err(|_| {
                        DbError::ConnectionFailed("SQLite actor dropped reply".to_owned())
                    })?
                },
                Some(self.query_timeout),
                "SQLite BEGIN",
                cancel,
            )
            .await;
            cancel.clear_cancel_hook();
            res
        })
    }

    fn commit<'a>(&'a self, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            self.register_interrupt(cancel);
            let (reply_tx, reply_rx) = oneshot::channel();
            self.tx
                .send(SqliteCommand::Commit { reply: reply_tx })
                .map_err(|_| DbError::ConnectionFailed("SQLite connection closed".to_owned()))?;
            let res = await_with_cancel_and_timeout(
                async {
                    reply_rx.await.map_err(|_| {
                        DbError::ConnectionFailed("SQLite actor dropped reply".to_owned())
                    })?
                },
                Some(self.query_timeout),
                "SQLite COMMIT",
                cancel,
            )
            .await;
            cancel.clear_cancel_hook();
            res
        })
    }

    fn rollback(&self) -> DbFuture<'_, ()> {
        Box::pin(async move {
            let (reply_tx, reply_rx) = oneshot::channel();
            self.tx
                .send(SqliteCommand::Rollback { reply: reply_tx })
                .map_err(|_| DbError::ConnectionFailed("SQLite connection closed".to_owned()))?;
            reply_rx
                .await
                .map_err(|_| DbError::ConnectionFailed("SQLite actor dropped reply".to_owned()))?
        })
    }

    fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire) && !self.tx.is_closed()
    }
}

fn open_sqlite_connection(file_path: &Path, read_only: bool) -> Result<Connection, DbError> {
    let is_memory = file_path == Path::new(":memory:");
    let conn = if is_memory {
        Connection::open_in_memory().map_err(|err| {
            DbError::ConnectionFailed(format!("failed to open in-memory SQLite DB: {err}"))
        })?
    } else if read_only {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        Connection::open_with_flags(file_path, flags).map_err(|err| {
            DbError::ConnectionFailed(format!(
                "failed to open SQLite file `{}` read-only: {err}",
                file_path.display()
            ))
        })?
    } else {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        Connection::open_with_flags(file_path, flags).map_err(|err| {
            DbError::ConnectionFailed(format!(
                "failed to open SQLite file `{}`: {err}",
                file_path.display()
            ))
        })?
    };

    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| map_sqlite_error(&e))?;
    if read_only {
        conn.execute_batch("PRAGMA query_only = ON;")
            .map_err(|e| map_sqlite_error(&e))?;
    } else {
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(|e| map_sqlite_error(&e))?;
    }
    Ok(conn)
}

fn execute_sqlite_script(
    conn: &Connection,
    sql: &str,
    max_rows: usize,
    read_only: bool,
) -> Result<QueryResultSet, DbError> {
    ensure_read_only_sql(read_only, sql)?;
    let started = Instant::now();
    let statements = split_sql_statements(sql);
    if statements.is_empty() {
        return Ok(QueryResultSet {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected: Some(0),
            execution_time_ms: elapsed_ms(started),
            truncated: false,
            warnings: Vec::new(),
        });
    }

    let mut last_result: Option<QueryResultSet> = None;
    let mut total_affected = 0u64;
    let mut saw_dml = false;

    for stmt_sql in statements {
        let single = execute_sqlite_single(conn, stmt_sql, &[], max_rows, started)?;
        if let Some(affected) = single.rows_affected {
            total_affected = total_affected.saturating_add(affected);
            saw_dml = true;
        }
        if !single.columns.is_empty() || last_result.is_none() {
            last_result = Some(single);
        }
    }

    let mut result = last_result.unwrap_or_else(|| QueryResultSet {
        columns: Vec::new(),
        rows: Vec::new(),
        rows_affected: None,
        execution_time_ms: 0,
        truncated: false,
        warnings: Vec::new(),
    });
    if result.columns.is_empty() && saw_dml {
        result.rows_affected = Some(total_affected);
    }
    result.execution_time_ms = elapsed_ms(started);
    Ok(result)
}

fn execute_sqlite_params(
    conn: &Connection,
    sql: &str,
    params: &[CellValue],
    max_rows: usize,
    read_only: bool,
) -> Result<QueryResultSet, DbError> {
    ensure_read_only_sql(read_only, sql)?;
    let started = Instant::now();
    let bound: Vec<SqliteValue> = params.iter().map(cell_to_sqlite_value).collect();
    execute_sqlite_single(conn, sql, &bound, max_rows, started)
}

fn execute_sqlite_single(
    conn: &Connection,
    sql: &str,
    params: &[SqliteValue],
    max_rows: usize,
    started: Instant,
) -> Result<QueryResultSet, DbError> {
    let mut stmt = conn.prepare(sql).map_err(|e| map_sqlite_error(&e))?;
    let col_count = stmt.column_count();

    if col_count == 0 {
        let affected = stmt
            .execute(params_from_iter(params.iter()))
            .map_err(|e| map_sqlite_error(&e))?;
        return Ok(QueryResultSet {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected: Some(u64::try_from(affected).unwrap_or(u64::MAX)),
            execution_time_ms: elapsed_ms(started),
            truncated: false,
            warnings: Vec::new(),
        });
    }

    let mut columns = Vec::with_capacity(col_count);
    for idx in 0..col_count {
        let name = stmt
            .column_name(idx)
            .map_or_else(|_| format!("col_{idx}"), str::to_owned);
        columns.push(ResultColumn {
            name,
            type_name: String::new(),
            nullable: true,
            table_name: None,
            is_primary_key: false,
        });
    }

    let mut rows = Vec::new();
    let mut truncated = false;
    let mut query_rows = stmt
        .query(params_from_iter(params.iter()))
        .map_err(|e| map_sqlite_error(&e))?;

    while let Some(row) = query_rows.next().map_err(|e| map_sqlite_error(&e))? {
        if rows.len() >= max_rows {
            truncated = true;
            break;
        }
        let mut cells = Vec::with_capacity(col_count);
        for (idx, col) in columns.iter_mut().enumerate().take(col_count) {
            let val_ref = row.get_ref(idx).map_err(|e| map_sqlite_error(&e))?;
            let cell = sqlite_value_ref_to_cell(val_ref);
            if col.type_name.is_empty() {
                infer_sqlite_type_name(&cell).clone_into(&mut col.type_name);
            }
            cells.push(cell);
        }
        rows.push(cells);
    }

    Ok(QueryResultSet {
        columns,
        rows,
        rows_affected: None,
        execution_time_ms: elapsed_ms(started),
        truncated,
        warnings: Vec::new(),
    })
}

fn sqlite_value_ref_to_cell(val: ValueRef<'_>) -> CellValue {
    match val {
        ValueRef::Null => CellValue::Null,
        ValueRef::Integer(i) => CellValue::I64(i),
        ValueRef::Real(f) => CellValue::F64(f),
        ValueRef::Text(bytes) => CellValue::Text(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => CellValue::Bytes(bytes.to_vec()),
    }
}

fn cell_to_sqlite_value(cell: &CellValue) -> SqliteValue {
    match cell {
        CellValue::Null => SqliteValue::Null,
        CellValue::Bool(b) => SqliteValue::Integer(i64::from(*b)),
        CellValue::I64(i) => SqliteValue::Integer(*i),
        CellValue::U64(u) => match i64::try_from(*u) {
            Ok(i) => SqliteValue::Integer(i),
            Err(_) => SqliteValue::Text(u.to_string()),
        },
        CellValue::F64(f) => SqliteValue::Real(*f),
        CellValue::Decimal(s)
        | CellValue::Text(s)
        | CellValue::Json(s)
        | CellValue::Date(s)
        | CellValue::Time(s)
        | CellValue::Timestamp(s)
        | CellValue::Uuid(s) => SqliteValue::Text(s.clone()),
        CellValue::Bytes(b) => SqliteValue::Blob(b.clone()),
    }
}

const fn infer_sqlite_type_name(cell: &CellValue) -> &'static str {
    match cell {
        CellValue::Null => "",
        CellValue::I64(_) | CellValue::U64(_) | CellValue::Bool(_) => "INTEGER",
        CellValue::F64(_) => "REAL",
        CellValue::Bytes(_) => "BLOB",
        CellValue::Decimal(_)
        | CellValue::Text(_)
        | CellValue::Json(_)
        | CellValue::Date(_)
        | CellValue::Time(_)
        | CellValue::Timestamp(_)
        | CellValue::Uuid(_) => "TEXT",
    }
}

fn map_sqlite_error(err: &rusqlite::Error) -> DbError {
    match err {
        rusqlite::Error::SqliteFailure(ffi_err, msg) => match ffi_err.code {
            ErrorCode::OperationInterrupted => DbError::Cancelled,
            ErrorCode::ReadOnly => {
                DbError::ReadOnlyViolation(msg.clone().unwrap_or_else(|| err.to_string()))
            }
            ErrorCode::CannotOpen => {
                DbError::ConnectionFailed(msg.clone().unwrap_or_else(|| err.to_string()))
            }
            _ => DbError::QueryFailed {
                message: msg.clone().unwrap_or_else(|| err.to_string()),
                sql_state: Some(format!("SQLITE_{}", ffi_err.extended_code)),
                line: None,
                column: None,
                position: None,
                hint: None,
                detail: None,
            },
        },
        _ => DbError::query(err.to_string()),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
