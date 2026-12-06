//! Asynchronous `MySQL` 8+ and `MariaDB` 10+ driver using `mysql_async` (`rustls-tls`).

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kova_config::{ConnectionProfile, DatabaseDialect, SslConfig, SslMode};
use mysql_async::consts::ColumnType;
use mysql_async::prelude::{Protocol, Queryable as _};
use mysql_async::{
    ClientIdentity, Conn, Error as MysqlError, Opts, OptsBuilder, SslOpts, Value as MysqlValue,
};
use tokio::sync::Mutex;

use crate::db::driver::{
    DbConnection, DbFuture, await_with_cancel_and_timeout, ensure_read_only_sql,
    split_sql_statements,
};
use crate::db::error::DbError;
use crate::db::model::{CellValue, QueryCancelHandle, QueryResultSet, ResultColumn};
use crate::db::secrets::ConnectionSecrets;

/// Asynchronous `MySQL` / `MariaDB` connection backed by `mysql_async` (`rustls`).
pub(crate) struct MySqlConnection {
    dialect: DatabaseDialect,
    opts: Opts,
    conn: Mutex<Conn>,
    connection_id: u32,
    server_version: Option<String>,
    read_only: bool,
    query_timeout: Duration,
    healthy: Arc<AtomicBool>,
}

impl fmt::Debug for MySqlConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MySqlConnection")
            .field("dialect", &self.dialect)
            .field("connection_id", &self.connection_id)
            .field("server_version", &self.server_version)
            .field("read_only", &self.read_only)
            .field("healthy", &self.healthy.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl MySqlConnection {
    pub(crate) async fn connect(
        profile: &ConnectionProfile,
        secrets: &ConnectionSecrets,
        endpoint_override: Option<(String, u16)>,
        cancel: &QueryCancelHandle,
    ) -> Result<Self, DbError> {
        let opts = build_mysql_opts(profile, secrets, endpoint_override)?;
        let connect_timeout = Duration::from_secs(profile.pool.connect_timeout_secs.max(1));
        let query_timeout = Duration::from_secs(profile.pool.query_timeout_secs.max(1));

        let mut conn = await_with_cancel_and_timeout(
            async { Conn::new(opts.clone()).await.map_err(map_mysql_error) },
            Some(connect_timeout),
            "MySQL connect",
            cancel,
        )
        .await?;

        let read_only = profile.effective_read_only();
        if read_only {
            conn.query_drop("SET SESSION TRANSACTION READ ONLY")
                .await
                .map_err(map_mysql_error)?;
        }

        let connection_id = conn.id();
        let server_version: Option<String> = conn
            .query_first("SELECT VERSION()")
            .await
            .ok()
            .flatten()
            .or_else(|| {
                let (maj, min, patch) = conn.server_version();
                Some(format!("{maj}.{min}.{patch}"))
            });

        Ok(Self {
            dialect: profile.dialect,
            opts,
            conn: Mutex::new(conn),
            connection_id,
            server_version,
            read_only,
            query_timeout,
            healthy: Arc::new(AtomicBool::new(true)),
        })
    }

    fn register_cancel(&self, cancel: &QueryCancelHandle) {
        let opts = self.opts.clone();
        let conn_id = self.connection_id;
        cancel.set_cancel_hook(Box::new(move || {
            Box::pin(async move {
                let mut killer = Conn::new(opts).await.map_err(map_mysql_error)?;
                let res = killer
                    .query_drop(format!("KILL QUERY {conn_id}"))
                    .await
                    .map_err(map_mysql_error);
                drop(killer.disconnect().await);
                res
            })
        }));
    }
}

impl DbConnection for MySqlConnection {
    fn dialect(&self) -> DatabaseDialect {
        self.dialect
    }

    fn server_version(&self) -> Option<&str> {
        self.server_version.as_deref()
    }

    fn ping<'a>(&'a self, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            self.register_cancel(cancel);
            let res = await_with_cancel_and_timeout(
                async {
                    let mut conn = self.conn.lock().await;
                    conn.ping().await.map_err(map_mysql_error)
                },
                Some(self.query_timeout),
                "MySQL ping",
                cancel,
            )
            .await;
            cancel.clear_cancel_hook();
            if res.is_err() && !cancel.is_cancelled() {
                self.healthy.store(false, Ordering::Release);
            }
            res
        })
    }

    fn execute<'a>(
        &'a self,
        sql: &'a str,
        max_rows: usize,
        schema: Option<&'a str>,
        cancel: &'a QueryCancelHandle,
    ) -> DbFuture<'a, QueryResultSet> {
        Box::pin(async move {
            ensure_read_only_sql(self.read_only, sql)?;
            self.register_cancel(cancel);
            let started = Instant::now();

            let res = await_with_cancel_and_timeout(
                async {
                    let mut conn = self.conn.lock().await;
                    if let Some(schema_name) = schema.map(str::trim).filter(|s| !s.is_empty()) {
                        let quoted = self.dialect.quote_ident(schema_name);
                        conn.query_drop(format!("USE {quoted}"))
                            .await
                            .map_err(map_mysql_error)?;
                    }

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
                        let single =
                            execute_mysql_text(&mut conn, stmt_sql, max_rows, started).await?;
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
                },
                Some(self.query_timeout),
                "MySQL query",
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
        schema: Option<&'a str>,
        cancel: &'a QueryCancelHandle,
    ) -> DbFuture<'a, QueryResultSet> {
        Box::pin(async move {
            ensure_read_only_sql(self.read_only, sql)?;
            self.register_cancel(cancel);
            let started = Instant::now();

            let res = await_with_cancel_and_timeout(
                async {
                    let mut conn = self.conn.lock().await;
                    if let Some(schema_name) = schema.map(str::trim).filter(|s| !s.is_empty()) {
                        let quoted = self.dialect.quote_ident(schema_name);
                        conn.query_drop(format!("USE {quoted}"))
                            .await
                            .map_err(map_mysql_error)?;
                    }
                    let mysql_params: Vec<MysqlValue> =
                        params.iter().map(cell_to_mysql_value).collect();
                    execute_mysql_exec(&mut conn, sql, mysql_params, max_rows, started).await
                },
                Some(self.query_timeout),
                "MySQL parameterized query",
                cancel,
            )
            .await;

            cancel.clear_cancel_hook();
            res
        })
    }

    fn begin<'a>(&'a self, read_only: bool, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            self.register_cancel(cancel);
            let stmt = if read_only || self.read_only {
                "START TRANSACTION READ ONLY"
            } else {
                "START TRANSACTION"
            };
            let res = await_with_cancel_and_timeout(
                async {
                    let mut conn = self.conn.lock().await;
                    conn.query_drop(stmt).await.map_err(map_mysql_error)
                },
                Some(self.query_timeout),
                "MySQL START TRANSACTION",
                cancel,
            )
            .await;
            cancel.clear_cancel_hook();
            res
        })
    }

    fn commit<'a>(&'a self, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            self.register_cancel(cancel);
            let res = await_with_cancel_and_timeout(
                async {
                    let mut conn = self.conn.lock().await;
                    conn.query_drop("COMMIT").await.map_err(map_mysql_error)
                },
                Some(self.query_timeout),
                "MySQL COMMIT",
                cancel,
            )
            .await;
            cancel.clear_cancel_hook();
            res
        })
    }

    fn rollback(&self) -> DbFuture<'_, ()> {
        Box::pin(async move {
            let mut conn = self.conn.lock().await;
            conn.query_drop("ROLLBACK").await.map_err(map_mysql_error)
        })
    }

    fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }
}

async fn execute_mysql_text(
    conn: &mut Conn,
    sql: &str,
    max_rows: usize,
    started: Instant,
) -> Result<QueryResultSet, DbError> {
    let mut query_res = conn.query_iter(sql).await.map_err(map_mysql_error)?;
    collect_mysql_query_result(&mut query_res, max_rows, started).await
}

async fn execute_mysql_exec(
    conn: &mut Conn,
    sql: &str,
    params: Vec<MysqlValue>,
    max_rows: usize,
    started: Instant,
) -> Result<QueryResultSet, DbError> {
    let mut query_res = conn.exec_iter(sql, params).await.map_err(map_mysql_error)?;
    collect_mysql_query_result(&mut query_res, max_rows, started).await
}

async fn collect_mysql_query_result<P: Protocol>(
    query_res: &mut mysql_async::QueryResult<'_, '_, P>,
    max_rows: usize,
    started: Instant,
) -> Result<QueryResultSet, DbError> {
    let col_meta: Vec<ResultColumn> = query_res
        .columns_ref()
        .iter()
        .map(|col| {
            let table = col.table_str();
            ResultColumn {
                name: col.name_str().into_owned(),
                type_name: mysql_column_type_name(col.column_type()).to_owned(),
                nullable: !col
                    .flags()
                    .contains(mysql_async::consts::ColumnFlags::NOT_NULL_FLAG),
                table_name: (!table.is_empty()).then(|| table.into_owned()),
                is_primary_key: col
                    .flags()
                    .contains(mysql_async::consts::ColumnFlags::PRI_KEY_FLAG),
            }
        })
        .collect();

    let col_types: Vec<ColumnType> = query_res
        .columns_ref()
        .iter()
        .map(mysql_async::Column::column_type)
        .collect();

    let mut rows = Vec::new();
    let mut truncated = false;

    query_res
        .for_each(|row| {
            if rows.len() >= max_rows {
                truncated = true;
                return;
            }
            let cells: Vec<CellValue> = row
                .unwrap_raw()
                .into_iter()
                .enumerate()
                .map(|(idx, v)| {
                    mysql_value_to_cell(v.unwrap_or(MysqlValue::NULL), col_types.get(idx).copied())
                })
                .collect();
            rows.push(cells);
        })
        .await
        .map_err(map_mysql_error)?;

    let rows_affected = if col_meta.is_empty() {
        Some(query_res.affected_rows())
    } else {
        None
    };

    Ok(QueryResultSet {
        columns: col_meta,
        rows,
        rows_affected,
        execution_time_ms: elapsed_ms(started),
        truncated,
        warnings: Vec::new(),
    })
}

pub(crate) fn build_mysql_opts(
    profile: &ConnectionProfile,
    secrets: &ConnectionSecrets,
    endpoint_override: Option<(String, u16)>,
) -> Result<Opts, DbError> {
    let original_host = profile
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| {
            DbError::Validation(format!(
                "{} profile requires a non-empty host",
                profile.dialect.display_name()
            ))
        })?
        .to_owned();
    let original_port = profile.effective_port().unwrap_or(3306);
    let (connect_host, connect_port) = endpoint_override
        .clone()
        .unwrap_or_else(|| (original_host.clone(), original_port));

    let sni_override = endpoint_override.map(|_| original_host);
    let ssl_opts = build_mysql_ssl_opts(&profile.ssl, sni_override.as_deref());

    let mut builder = OptsBuilder::default()
        .ip_or_hostname(connect_host)
        .tcp_port(connect_port)
        .user(profile.username.as_deref().map(str::trim))
        .pass(secrets.db_password.as_deref().map(String::as_str))
        .db_name(profile.database.as_deref().map(str::trim))
        .ssl_opts(ssl_opts);

    let _ = &mut builder;
    Ok(Opts::from(builder))
}

pub(crate) fn build_mysql_ssl_opts(
    ssl: &SslConfig,
    sni_hostname_override: Option<&str>,
) -> Option<SslOpts> {
    if ssl.mode == SslMode::Disable {
        return None;
    }

    let mut opts = match ssl.mode {
        SslMode::Disable => return None,
        SslMode::Prefer | SslMode::Require => SslOpts::default()
            .with_danger_accept_invalid_certs(true)
            .with_danger_skip_domain_validation(true),
        SslMode::VerifyCa => SslOpts::default().with_danger_skip_domain_validation(true),
        SslMode::VerifyFull => SslOpts::default(),
    };

    if let Some(ca_path) = ssl.ca_cert.as_ref() {
        opts = opts
            .with_root_certs(vec![ca_path.clone().into()])
            .with_disable_built_in_roots(true);
    }

    if let (Some(cert_path), Some(key_path)) = (ssl.client_cert.as_ref(), ssl.client_key.as_ref()) {
        let identity = ClientIdentity::new(cert_path.clone().into(), key_path.clone().into());
        opts = opts.with_client_identity(Some(identity));
    }

    if let Some(host_override) = sni_hostname_override {
        opts = opts.with_danger_tls_hostname_override(Some(host_override.to_owned()));
    }

    Some(opts)
}

pub(crate) fn mysql_value_to_cell(val: MysqlValue, col_type: Option<ColumnType>) -> CellValue {
    match val {
        MysqlValue::NULL => CellValue::Null,
        MysqlValue::Int(i) => CellValue::I64(i),
        MysqlValue::UInt(u) => CellValue::U64(u),
        MysqlValue::Float(f) => CellValue::F64(f64::from(f)),
        MysqlValue::Double(d) => CellValue::F64(d),
        MysqlValue::Date(year, month, day, hour, min, sec, micro) => {
            if matches!(
                col_type,
                Some(ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE)
            ) || (hour == 0
                && min == 0
                && sec == 0
                && micro == 0
                && matches!(col_type, Some(ColumnType::MYSQL_TYPE_DATE)))
            {
                CellValue::Date(format!("{year:04}-{month:02}-{day:02}"))
            } else if micro == 0 {
                CellValue::Timestamp(format!(
                    "{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}"
                ))
            } else {
                CellValue::Timestamp(format!(
                    "{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}.{micro:06}"
                ))
            }
        }
        MysqlValue::Time(is_neg, days, hours, mins, secs, micro) => {
            let total_hours = days.saturating_mul(24).saturating_add(u32::from(hours));
            let sign = if is_neg { "-" } else { "" };
            if micro == 0 {
                CellValue::Time(format!("{sign}{total_hours:02}:{mins:02}:{secs:02}"))
            } else {
                CellValue::Time(format!(
                    "{sign}{total_hours:02}:{mins:02}:{secs:02}.{micro:06}"
                ))
            }
        }
        MysqlValue::Bytes(bytes) => match col_type {
            Some(
                ColumnType::MYSQL_TYPE_BLOB
                | ColumnType::MYSQL_TYPE_TINY_BLOB
                | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
                | ColumnType::MYSQL_TYPE_LONG_BLOB,
            ) => CellValue::Bytes(bytes),
            Some(ColumnType::MYSQL_TYPE_JSON) => {
                CellValue::Json(String::from_utf8_lossy(&bytes).into_owned())
            }
            Some(ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL) => {
                CellValue::Decimal(String::from_utf8_lossy(&bytes).into_owned())
            }
            _ => match String::from_utf8(bytes) {
                Ok(s) => CellValue::Text(s),
                Err(err) => CellValue::Bytes(err.into_bytes()),
            },
        },
    }
}

fn cell_to_mysql_value(cell: &CellValue) -> MysqlValue {
    match cell {
        CellValue::Null => MysqlValue::NULL,
        CellValue::Bool(b) => MysqlValue::Int(i64::from(*b)),
        CellValue::I64(i) => MysqlValue::Int(*i),
        CellValue::U64(u) => MysqlValue::UInt(*u),
        CellValue::F64(f) => MysqlValue::Double(*f),
        CellValue::Decimal(s)
        | CellValue::Text(s)
        | CellValue::Json(s)
        | CellValue::Date(s)
        | CellValue::Time(s)
        | CellValue::Timestamp(s)
        | CellValue::Uuid(s) => MysqlValue::Bytes(s.as_bytes().to_vec()),
        CellValue::Bytes(b) => MysqlValue::Bytes(b.clone()),
    }
}

const fn mysql_column_type_name(ty: ColumnType) -> &'static str {
    match ty {
        ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => "DECIMAL",
        ColumnType::MYSQL_TYPE_TINY => "TINYINT",
        ColumnType::MYSQL_TYPE_SHORT => "SMALLINT",
        ColumnType::MYSQL_TYPE_LONG => "INT",
        ColumnType::MYSQL_TYPE_FLOAT => "FLOAT",
        ColumnType::MYSQL_TYPE_DOUBLE => "DOUBLE",
        ColumnType::MYSQL_TYPE_NULL => "NULL",
        ColumnType::MYSQL_TYPE_TIMESTAMP | ColumnType::MYSQL_TYPE_TIMESTAMP2 => "TIMESTAMP",
        ColumnType::MYSQL_TYPE_LONGLONG => "BIGINT",
        ColumnType::MYSQL_TYPE_INT24 => "MEDIUMINT",
        ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE => "DATE",
        ColumnType::MYSQL_TYPE_TIME | ColumnType::MYSQL_TYPE_TIME2 => "TIME",
        ColumnType::MYSQL_TYPE_DATETIME | ColumnType::MYSQL_TYPE_DATETIME2 => "DATETIME",
        ColumnType::MYSQL_TYPE_YEAR => "YEAR",
        ColumnType::MYSQL_TYPE_VARCHAR | ColumnType::MYSQL_TYPE_VAR_STRING => "VARCHAR",
        ColumnType::MYSQL_TYPE_BIT => "BIT",
        ColumnType::MYSQL_TYPE_JSON => "JSON",
        ColumnType::MYSQL_TYPE_ENUM => "ENUM",
        ColumnType::MYSQL_TYPE_SET => "SET",
        ColumnType::MYSQL_TYPE_TINY_BLOB => "TINYBLOB",
        ColumnType::MYSQL_TYPE_MEDIUM_BLOB => "MEDIUMBLOB",
        ColumnType::MYSQL_TYPE_LONG_BLOB => "LONGBLOB",
        ColumnType::MYSQL_TYPE_BLOB => "BLOB",
        ColumnType::MYSQL_TYPE_STRING => "CHAR",
        _ => "UNKNOWN",
    }
}

fn map_mysql_error(err: MysqlError) -> DbError {
    match err {
        MysqlError::Server(server) => {
            // 1317: ER_QUERY_INTERRUPTED
            if server.code == 1317 {
                return DbError::Cancelled;
            }
            // 1045: ER_ACCESS_DENIED_ERROR, 1044: ER_DBACCESS_DENIED_ERROR
            if server.code == 1045 || server.code == 1044 {
                return DbError::AuthFailed(server.message);
            }
            // 1290 / 1792: ER_OPTION_PREVENTS_STATEMENT / ER_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION
            if server.code == 1290 || server.code == 1792 {
                return DbError::ReadOnlyViolation(server.message);
            }
            DbError::QueryFailed {
                message: server.message,
                sql_state: Some(server.state),
                line: None,
                column: None,
                position: None,
                hint: None,
                detail: Some(format!("MySQL error code {}", server.code)),
            }
        }
        other => {
            let msg = other.to_string();
            let lower = msg.to_ascii_lowercase();
            if lower.contains("tls") || lower.contains("certificate") || lower.contains("ssl") {
                DbError::TlsError(msg)
            } else if lower.contains("access denied") || lower.contains("auth") {
                DbError::AuthFailed(msg)
            } else {
                DbError::ConnectionFailed(msg)
            }
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use std::path::PathBuf;

    use kova_config::{SslConfig, SslMode};
    use mysql_async::Value as MysqlValue;
    use mysql_async::consts::ColumnType;

    use super::{build_mysql_ssl_opts, mysql_value_to_cell};
    use crate::db::model::CellValue;

    #[test]
    fn builds_mysql_ssl_opts_for_all_modes_and_tunnel_override() {
        assert!(build_mysql_ssl_opts(&SslConfig::default(), None).is_some());

        let disabled = SslConfig {
            mode: SslMode::Disable,
            ..SslConfig::default()
        };
        assert!(build_mysql_ssl_opts(&disabled, None).is_none());

        let require = SslConfig {
            mode: SslMode::Require,
            ..SslConfig::default()
        };
        let req_opts = build_mysql_ssl_opts(&require, None).expect("require ssl opts");
        assert!(req_opts.accept_invalid_certs());
        assert!(req_opts.skip_domain_validation());

        let verify_ca = SslConfig {
            mode: SslMode::VerifyCa,
            ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
            client_cert: None,
            client_key: None,
        };
        let ca_opts = build_mysql_ssl_opts(&verify_ca, None).expect("verify_ca ssl opts");
        assert!(!ca_opts.accept_invalid_certs());
        assert!(ca_opts.skip_domain_validation());
        assert!(ca_opts.disable_built_in_roots());

        let verify_full = SslConfig {
            mode: SslMode::VerifyFull,
            ..SslConfig::default()
        };
        let full_opts =
            build_mysql_ssl_opts(&verify_full, Some("db.prod.internal")).expect("verify_full");
        assert!(!full_opts.accept_invalid_certs());
        assert!(!full_opts.skip_domain_validation());
        assert_eq!(full_opts.tls_hostname_override(), Some("db.prod.internal"));
    }

    #[test]
    fn maps_mysql_values_to_cell_values() {
        assert_eq!(mysql_value_to_cell(MysqlValue::NULL, None), CellValue::Null);
        assert_eq!(
            mysql_value_to_cell(MysqlValue::Int(-42), None),
            CellValue::I64(-42)
        );
        assert_eq!(
            mysql_value_to_cell(MysqlValue::UInt(99), None),
            CellValue::U64(99)
        );
        assert_eq!(
            mysql_value_to_cell(
                MysqlValue::Bytes(b"123.45".to_vec()),
                Some(ColumnType::MYSQL_TYPE_NEWDECIMAL)
            ),
            CellValue::Decimal("123.45".to_owned())
        );
        assert_eq!(
            mysql_value_to_cell(
                MysqlValue::Date(2026, 5, 17, 14, 30, 5, 0),
                Some(ColumnType::MYSQL_TYPE_DATETIME)
            ),
            CellValue::Timestamp("2026-05-17 14:30:05".to_owned())
        );
    }
}
