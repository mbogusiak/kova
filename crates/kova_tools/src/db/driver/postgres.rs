//! Asynchronous `PostgreSQL` driver using `tokio-postgres` + `tokio-rustls`.

use std::fmt::{self, Write as _};
use std::future::Future;
use std::io::{self, BufReader};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use kova_config::{ConnectionProfile, DatabaseDialect, SslConfig, SslMode};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_postgres::error::{ErrorPosition, SqlState};
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, NoTls, TlsConnect, TlsStream};
use tokio_postgres::types::{FromSql, IsNull, ToSql, Type, accepts, to_sql_checked};
use tokio_postgres::{Client, Config as PgConfig, Error as PgError, Row, Socket};
use tokio_rustls::TlsConnector;

use crate::db::driver::{
    DbConnection, DbFuture, await_with_cancel_and_timeout, ensure_read_only_sql,
    split_sql_statements,
};
use crate::db::error::DbError;
use crate::db::model::{CellValue, QueryCancelHandle, QueryResultSet, ResultColumn};
use crate::db::secrets::ConnectionSecrets;

/// Asynchronous `PostgreSQL` connection backed by `tokio-postgres` and `rustls`.
pub(crate) struct PostgresConnection {
    client: Arc<Client>,
    op_lock: Mutex<()>,
    connection_task: JoinHandle<()>,
    healthy: Arc<AtomicBool>,
    server_version: Option<String>,
    read_only: bool,
    query_timeout: Duration,
    tls_connector: Option<RustlsMakeTlsConnect>,
}

impl fmt::Debug for PostgresConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresConnection")
            .field("server_version", &self.server_version)
            .field("read_only", &self.read_only)
            .field("healthy", &self.healthy.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Drop for PostgresConnection {
    fn drop(&mut self) {
        self.connection_task.abort();
    }
}

impl PostgresConnection {
    pub(crate) async fn connect(
        profile: &ConnectionProfile,
        secrets: &ConnectionSecrets,
        endpoint_override: Option<(String, u16)>,
        cancel: &QueryCancelHandle,
    ) -> Result<Self, DbError> {
        let original_host = profile
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .ok_or_else(|| {
                DbError::Validation("PostgreSQL profile requires a non-empty host".to_owned())
            })?
            .to_owned();
        let original_port = profile.effective_port().unwrap_or(5432);
        let (connect_host, connect_port) = endpoint_override
            .clone()
            .unwrap_or_else(|| (original_host.clone(), original_port));

        let connect_timeout = Duration::from_secs(profile.pool.connect_timeout_secs.max(1));
        let query_timeout = Duration::from_secs(profile.pool.query_timeout_secs.max(1));

        let mut pg_cfg = PgConfig::new();
        pg_cfg.host(&connect_host);
        pg_cfg.port(connect_port);
        pg_cfg.connect_timeout(connect_timeout);

        if let Some(user) = profile.username.as_deref().filter(|u| !u.trim().is_empty()) {
            pg_cfg.user(user.trim());
        }
        if let Some(db) = profile.database.as_deref().filter(|d| !d.trim().is_empty()) {
            pg_cfg.dbname(db.trim());
        }
        if let Some(pw) = secrets.db_password.as_ref() {
            pg_cfg.password(pw.as_str());
        }
        pg_cfg.ssl_mode(map_pg_ssl_mode(profile.ssl.mode));

        let sni_override = endpoint_override.map(|_| original_host);
        let tls_connector = if profile.ssl.mode == SslMode::Disable {
            None
        } else {
            let client_cfg = build_rustls_client_config(&profile.ssl)?;
            Some(RustlsMakeTlsConnect::new(client_cfg, sni_override))
        };

        let (client, connection_task, healthy) =
            spawn_pg_connection(&pg_cfg, tls_connector.as_ref(), connect_timeout, cancel).await?;

        let read_only = profile.effective_read_only();
        if read_only {
            client
                .batch_execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
                .await
                .map_err(|e| map_pg_error(&e))?;
        }

        let server_version = client
            .query_opt("SELECT version()", &[])
            .await
            .ok()
            .flatten()
            .and_then(|row| row.try_get::<_, String>(0).ok());

        Ok(Self {
            client: Arc::new(client),
            op_lock: Mutex::new(()),
            connection_task: task_handle_or(connection_task),
            healthy,
            server_version,
            read_only,
            query_timeout,
            tls_connector,
        })
    }

    fn register_cancel(&self, cancel: &QueryCancelHandle) {
        let token = self.client.cancel_token();
        let tls = self.tls_connector.clone();
        cancel.set_cancel_hook(Box::new(move || {
            Box::pin(async move {
                match tls {
                    Some(connector) => token
                        .cancel_query(connector)
                        .await
                        .map_err(|e| map_pg_error(&e)),
                    None => token
                        .cancel_query(NoTls)
                        .await
                        .map_err(|e| map_pg_error(&e)),
                }
            })
        }));
    }

    async fn apply_schema_if_set(&self, schema: Option<&str>) -> Result<(), DbError> {
        let Some(schema_name) = schema.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let quoted = DatabaseDialect::Postgres.quote_ident(schema_name);
        let stmt = format!("SET search_path TO {quoted}");
        self.client
            .batch_execute(&stmt)
            .await
            .map_err(|e| map_pg_error(&e))
    }
}

const fn task_handle_or(handle: JoinHandle<()>) -> JoinHandle<()> {
    handle
}

async fn spawn_pg_connection(
    pg_cfg: &PgConfig,
    tls_connector: Option<&RustlsMakeTlsConnect>,
    connect_timeout: Duration,
    cancel: &QueryCancelHandle,
) -> Result<(Client, JoinHandle<()>, Arc<AtomicBool>), DbError> {
    let healthy = Arc::new(AtomicBool::new(true));
    let healthy_clone = Arc::clone(&healthy);

    let (client, task) = match tls_connector {
        None => {
            let (client, connection) = await_with_cancel_and_timeout(
                async { pg_cfg.connect(NoTls).await.map_err(|e| map_pg_error(&e)) },
                Some(connect_timeout),
                "PostgreSQL connect",
                cancel,
            )
            .await?;
            let task = tokio::spawn(async move {
                drop(connection.await);
                healthy_clone.store(false, Ordering::Release);
            });
            (client, task)
        }
        Some(tls) => {
            let tls_clone = tls.clone();
            let (client, connection) = await_with_cancel_and_timeout(
                async {
                    pg_cfg
                        .connect(tls_clone)
                        .await
                        .map_err(|e| map_pg_error(&e))
                },
                Some(connect_timeout),
                "PostgreSQL TLS connect",
                cancel,
            )
            .await?;
            let task = tokio::spawn(async move {
                drop(connection.await);
                healthy_clone.store(false, Ordering::Release);
            });
            (client, task)
        }
    };

    Ok((client, task, healthy))
}

impl DbConnection for PostgresConnection {
    fn dialect(&self) -> DatabaseDialect {
        DatabaseDialect::Postgres
    }

    fn server_version(&self) -> Option<&str> {
        self.server_version.as_deref()
    }

    fn ping<'a>(&'a self, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            let _guard = self.op_lock.lock().await;
            self.register_cancel(cancel);
            let res = await_with_cancel_and_timeout(
                async {
                    self.client
                        .query_one("SELECT 1", &[])
                        .await
                        .map(|_| ())
                        .map_err(|e| map_pg_error(&e))
                },
                Some(self.query_timeout),
                "PostgreSQL ping",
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
        schema: Option<&'a str>,
        cancel: &'a QueryCancelHandle,
    ) -> DbFuture<'a, QueryResultSet> {
        Box::pin(async move {
            ensure_read_only_sql(self.read_only, sql)?;
            let _guard = self.op_lock.lock().await;
            self.register_cancel(cancel);
            let started = Instant::now();

            let res = await_with_cancel_and_timeout(
                async {
                    self.apply_schema_if_set(schema).await?;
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
                            execute_pg_single(&self.client, stmt_sql, &[], max_rows, started)
                                .await?;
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
                "PostgreSQL query",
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
            let _guard = self.op_lock.lock().await;
            self.register_cancel(cancel);
            let started = Instant::now();

            let res = await_with_cancel_and_timeout(
                async {
                    self.apply_schema_if_set(schema).await?;
                    execute_pg_single(&self.client, sql, params, max_rows, started).await
                },
                Some(self.query_timeout),
                "PostgreSQL parameterized query",
                cancel,
            )
            .await;

            cancel.clear_cancel_hook();
            res
        })
    }

    fn begin<'a>(&'a self, read_only: bool, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            let _guard = self.op_lock.lock().await;
            self.register_cancel(cancel);
            let stmt = if read_only || self.read_only {
                "BEGIN READ ONLY"
            } else {
                "BEGIN"
            };
            let res = await_with_cancel_and_timeout(
                async {
                    self.client
                        .batch_execute(stmt)
                        .await
                        .map_err(|e| map_pg_error(&e))
                },
                Some(self.query_timeout),
                "PostgreSQL BEGIN",
                cancel,
            )
            .await;
            cancel.clear_cancel_hook();
            res
        })
    }

    fn commit<'a>(&'a self, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            let _guard = self.op_lock.lock().await;
            self.register_cancel(cancel);
            let res = await_with_cancel_and_timeout(
                async {
                    self.client
                        .batch_execute("COMMIT")
                        .await
                        .map_err(|e| map_pg_error(&e))
                },
                Some(self.query_timeout),
                "PostgreSQL COMMIT",
                cancel,
            )
            .await;
            cancel.clear_cancel_hook();
            res
        })
    }

    fn rollback(&self) -> DbFuture<'_, ()> {
        Box::pin(async move {
            let _guard = self.op_lock.lock().await;
            self.client
                .batch_execute("ROLLBACK")
                .await
                .map_err(|e| map_pg_error(&e))
        })
    }

    fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire) && !self.client.is_closed()
    }
}

async fn execute_pg_single(
    client: &Client,
    sql: &str,
    params: &[CellValue],
    max_rows: usize,
    started: Instant,
) -> Result<QueryResultSet, DbError> {
    let stmt = client.prepare(sql).await.map_err(|e| map_pg_error(&e))?;
    let expected_types = stmt.params();
    if !params.is_empty() && expected_types.len() != params.len() {
        return Err(DbError::Validation(format!(
            "PostgreSQL parameter count mismatch: expected {}, got {}",
            expected_types.len(),
            params.len()
        )));
    }

    let bound_params: Vec<PgBindParam> = params
        .iter()
        .enumerate()
        .map(|(idx, val)| {
            let ty = expected_types.get(idx).unwrap_or(&Type::TEXT);
            PgBindParam::from_cell(val, ty)
        })
        .collect();
    let param_refs: Vec<&(dyn ToSql + Sync)> =
        bound_params.iter().map(PgBindParam::as_to_sql).collect();

    if stmt.columns().is_empty() {
        let affected = client
            .execute(&stmt, &param_refs)
            .await
            .map_err(|e| map_pg_error(&e))?;
        return Ok(QueryResultSet {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected: Some(affected),
            execution_time_ms: elapsed_ms(started),
            truncated: false,
            warnings: Vec::new(),
        });
    }

    let columns: Vec<ResultColumn> = stmt
        .columns()
        .iter()
        .map(|col| ResultColumn {
            name: col.name().to_owned(),
            type_name: col.type_().name().to_owned(),
            nullable: true,
            table_name: None,
            is_primary_key: false,
        })
        .collect();

    let pg_rows = client
        .query(&stmt, &param_refs)
        .await
        .map_err(|e| map_pg_error(&e))?;

    let truncated = pg_rows.len() > max_rows;
    let mut rows = Vec::with_capacity(pg_rows.len().min(max_rows));
    for row in pg_rows.into_iter().take(max_rows) {
        rows.push(decode_pg_row(&row)?);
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

fn decode_pg_row(row: &Row) -> Result<Vec<CellValue>, DbError> {
    let mut cells = Vec::with_capacity(row.len());
    for idx in 0..row.len() {
        let raw: PgRawCell = row.try_get(idx).map_err(|e| map_pg_error(&e))?;
        cells.push(raw.0);
    }
    Ok(cells)
}

#[derive(Debug)]
struct PgRawCell(CellValue);

impl<'a> FromSql<'a> for PgRawCell {
    fn from_sql(
        ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let cell = match *ty {
            Type::BOOL => CellValue::Bool(bool::from_sql(ty, raw)?),
            Type::INT2 => CellValue::I64(i64::from(i16::from_sql(ty, raw)?)),
            Type::INT4 => CellValue::I64(i64::from(i32::from_sql(ty, raw)?)),
            Type::INT8 => CellValue::I64(i64::from_sql(ty, raw)?),
            Type::OID => CellValue::U64(u64::from(u32::from_sql(ty, raw)?)),
            Type::FLOAT4 => CellValue::F64(f64::from(f32::from_sql(ty, raw)?)),
            Type::FLOAT8 => CellValue::F64(f64::from_sql(ty, raw)?),
            Type::BYTEA => CellValue::Bytes(raw.to_vec()),
            Type::JSON => CellValue::Json(String::from_utf8_lossy(raw).into_owned()),
            Type::JSONB => {
                let slice = if raw.first().copied() == Some(1) {
                    &raw[1..]
                } else {
                    raw
                };
                CellValue::Json(String::from_utf8_lossy(slice).into_owned())
            }
            Type::UUID if raw.len() == 16 => CellValue::Uuid(format_uuid_bytes(raw)),
            Type::NUMERIC => CellValue::Decimal(decode_pg_numeric(raw)?),
            Type::DATE if raw.len() == 4 => {
                let days = i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
                CellValue::Date(format_pg_date(days))
            }
            Type::TIME if raw.len() == 8 => {
                let usecs = i64::from_be_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ]);
                CellValue::Time(format_pg_time(usecs))
            }
            Type::TIMESTAMP if raw.len() == 8 => {
                let usecs = i64::from_be_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ]);
                CellValue::Timestamp(format_pg_timestamp(usecs, false))
            }
            Type::TIMESTAMPTZ if raw.len() == 8 => {
                let usecs = i64::from_be_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ]);
                CellValue::Timestamp(format_pg_timestamp(usecs, true))
            }
            _ => match std::str::from_utf8(raw) {
                Ok(s) => CellValue::Text(s.to_owned()),
                Err(_) => CellValue::Bytes(raw.to_vec()),
            },
        };
        Ok(Self(cell))
    }

    fn from_sql_null(_ty: &Type) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(CellValue::Null))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

#[derive(Debug)]
enum PgBindParam {
    Null,
    Bool(bool),
    I16(i16),
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl PgBindParam {
    fn as_to_sql(&self) -> &(dyn ToSql + Sync) {
        self
    }

    fn from_cell(cell: &CellValue, target_ty: &Type) -> Self {
        match cell {
            CellValue::Null => Self::Null,
            CellValue::Bool(b) => Self::Bool(*b),
            CellValue::I64(i) => match *target_ty {
                Type::INT2 => i16::try_from(*i).map_or_else(|_| Self::I64(*i), Self::I16),
                Type::INT4 => i32::try_from(*i).map_or_else(|_| Self::I64(*i), Self::I32),
                _ => Self::I64(*i),
            },
            CellValue::U64(u) => match *target_ty {
                Type::INT2 => {
                    i16::try_from(*u).map_or_else(|_| Self::Text(u.to_string()), Self::I16)
                }
                Type::INT4 => {
                    i32::try_from(*u).map_or_else(|_| Self::Text(u.to_string()), Self::I32)
                }
                _ => i64::try_from(*u).map_or_else(|_| Self::Text(u.to_string()), Self::I64),
            },
            #[allow(
                clippy::cast_possible_truncation,
                reason = "PostgreSQL FLOAT4 column explicitly expects 32-bit float"
            )]
            CellValue::F64(f) => {
                if *target_ty == Type::FLOAT4 {
                    Self::F32(*f as f32)
                } else {
                    Self::F64(*f)
                }
            }
            CellValue::Decimal(s)
            | CellValue::Text(s)
            | CellValue::Json(s)
            | CellValue::Date(s)
            | CellValue::Time(s)
            | CellValue::Timestamp(s)
            | CellValue::Uuid(s) => Self::Text(s.clone()),
            CellValue::Bytes(b) => Self::Bytes(b.clone()),
        }
    }
}

impl ToSql for PgBindParam {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut tokio_postgres::types::private::BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match self {
            Self::Null => Ok(IsNull::Yes),
            Self::Bool(v) => v.to_sql(ty, out),
            Self::I16(v) => v.to_sql(ty, out),
            Self::I32(v) => v.to_sql(ty, out),
            Self::I64(v) => v.to_sql(ty, out),
            Self::F32(v) => v.to_sql(ty, out),
            Self::F64(v) => v.to_sql(ty, out),
            Self::Text(v) => v.to_sql(ty, out),
            Self::Bytes(v) => v.to_sql(ty, out),
        }
    }

    accepts!(
        BOOL, INT2, INT4, INT8, FLOAT4, FLOAT8, TEXT, VARCHAR, BPCHAR, NAME, UNKNOWN, BYTEA, JSON,
        JSONB
    );
    to_sql_checked!();
}

const fn map_pg_ssl_mode(mode: SslMode) -> tokio_postgres::config::SslMode {
    match mode {
        SslMode::Disable => tokio_postgres::config::SslMode::Disable,
        SslMode::Prefer => tokio_postgres::config::SslMode::Prefer,
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
            tokio_postgres::config::SslMode::Require
        }
    }
}

/// Builds a `rustls::ClientConfig` with an explicit `ring` [`CryptoProvider`] for all 5 [`SslMode`]s.
pub(crate) fn build_rustls_client_config(ssl: &SslConfig) -> Result<ClientConfig, DbError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|err| {
            DbError::TlsError(format!("failed to select TLS protocol versions: {err}"))
        })?;

    let verifier: Arc<dyn ServerCertVerifier> = match ssl.mode {
        SslMode::Disable | SslMode::Prefer | SslMode::Require => {
            Arc::new(NoCertificateVerification { provider })
        }
        SslMode::VerifyCa => {
            let roots = Arc::new(load_root_cert_store(ssl)?);
            Arc::new(CaOnlyServerCertVerifier { roots, provider })
        }
        SslMode::VerifyFull => {
            let roots = Arc::new(load_root_cert_store(ssl)?);
            rustls::client::WebPkiServerVerifier::builder_with_provider(roots, provider)
                .build()
                .map_err(|err| {
                    DbError::TlsError(format!("failed to build WebPKI server verifier: {err}"))
                })?
        }
    };

    let partial = builder
        .dangerous()
        .with_custom_certificate_verifier(verifier);

    match (&ssl.client_cert, &ssl.client_key) {
        (Some(cert_path), Some(key_path)) => {
            let certs = load_pem_certs(cert_path)?;
            let key = load_pem_private_key(key_path)?;
            partial.with_client_auth_cert(certs, key).map_err(|err| {
                DbError::TlsError(format!("invalid client certificate/key pair: {err}"))
            })
        }
        _ => Ok(partial.with_no_client_auth()),
    }
}

fn load_root_cert_store(ssl: &SslConfig) -> Result<RootCertStore, DbError> {
    let mut store = RootCertStore::empty();
    if let Some(ca_path) = ssl.ca_cert.as_deref() {
        let certs = load_pem_certs(ca_path)?;
        let (added, _ignored) = store.add_parsable_certificates(certs);
        if added == 0 {
            return Err(DbError::TlsError(format!(
                "no valid CA certificates found in `{}`",
                ca_path.display()
            )));
        }
        return Ok(store);
    }

    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    let _ = store.add_parsable_certificates(native.certs);
    Ok(store)
}

fn load_pem_certs(path: &std::path::Path) -> Result<Vec<CertificateDer<'static>>, DbError> {
    let file = std::fs::File::open(path).map_err(|err| {
        DbError::TlsError(format!(
            "failed to open PEM certificate `{}`: {err}",
            path.display()
        ))
    })?;
    let mut reader = BufReader::new(file);
    let mut certs = Vec::new();
    for item in rustls_pemfile::certs(&mut reader) {
        let cert = item.map_err(|err| {
            DbError::TlsError(format!(
                "failed to parse PEM certificate `{}`: {err}",
                path.display()
            ))
        })?;
        certs.push(cert);
    }
    Ok(certs)
}

fn load_pem_private_key(path: &std::path::Path) -> Result<PrivateKeyDer<'static>, DbError> {
    let file = std::fs::File::open(path).map_err(|err| {
        DbError::TlsError(format!(
            "failed to open PEM private key `{}`: {err}",
            path.display()
        ))
    })?;
    let mut reader = BufReader::new(file);
    rustls_pemfile::private_key(&mut reader)
        .map_err(|err| {
            DbError::TlsError(format!(
                "failed to parse PEM private key `{}`: {err}",
                path.display()
            ))
        })?
        .ok_or_else(|| DbError::TlsError(format!("no private key found in `{}`", path.display())))
}

#[derive(Debug)]
struct NoCertificateVerification {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct CaOnlyServerCertVerifier {
    roots: Arc<RootCertStore>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for CaOnlyServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let cert = rustls::server::ParsedCertificate::try_from(end_entity)?;
        rustls::client::verify_server_cert_signed_by_trust_anchor(
            &cert,
            &self.roots,
            intermediates,
            now,
            self.provider.signature_verification_algorithms.all,
        )?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Clone)]
struct RustlsMakeTlsConnect {
    config: Arc<ClientConfig>,
    sni_host_override: Option<String>,
}

impl fmt::Debug for RustlsMakeTlsConnect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RustlsMakeTlsConnect")
            .field("sni_host_override", &self.sni_host_override)
            .finish_non_exhaustive()
    }
}

impl RustlsMakeTlsConnect {
    fn new(config: ClientConfig, sni_host_override: Option<String>) -> Self {
        Self {
            config: Arc::new(config),
            sni_host_override,
        }
    }
}

impl MakeTlsConnect<Socket> for RustlsMakeTlsConnect {
    type Stream = PgRustlsStream<Socket>;
    type TlsConnect = RustlsTlsConnect;
    type Error = io::Error;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Self::Error> {
        let effective_domain = self.sni_host_override.as_deref().unwrap_or(domain);
        let server_name = ServerName::try_from(effective_domain.to_owned()).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid TLS server name `{effective_domain}`: {err}"),
            )
        })?;
        Ok(RustlsTlsConnect {
            connector: TlsConnector::from(Arc::clone(&self.config)),
            server_name,
        })
    }
}

struct RustlsTlsConnect {
    connector: TlsConnector,
    server_name: ServerName<'static>,
}

impl TlsConnect<Socket> for RustlsTlsConnect {
    type Stream = PgRustlsStream<Socket>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Stream, Self::Error>> + Send>>;

    fn connect(self, stream: Socket) -> Self::Future {
        Box::pin(async move {
            let tls = self.connector.connect(self.server_name, stream).await?;
            Ok(PgRustlsStream(tls))
        })
    }
}

struct PgRustlsStream<S>(tokio_rustls::client::TlsStream<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for PgRustlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for PgRustlsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for PgRustlsStream<S> {
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

fn map_pg_error(err: &PgError) -> DbError {
    if let Some(db_err) = err.as_db_error() {
        let code = db_err.code();
        if *code == SqlState::QUERY_CANCELED {
            return DbError::Cancelled;
        }
        if *code == SqlState::INVALID_PASSWORD
            || *code == SqlState::INVALID_AUTHORIZATION_SPECIFICATION
        {
            return DbError::AuthFailed(db_err.message().to_owned());
        }
        if *code == SqlState::READ_ONLY_SQL_TRANSACTION {
            return DbError::ReadOnlyViolation(db_err.message().to_owned());
        }
        let position = db_err.position().map(|pos| match pos {
            ErrorPosition::Original(p) | ErrorPosition::Internal { position: p, .. } => *p,
        });
        return DbError::QueryFailed {
            message: db_err.message().to_owned(),
            sql_state: Some(code.code().to_owned()),
            line: db_err.line(),
            column: None,
            position,
            hint: db_err.hint().map(str::to_owned),
            detail: db_err.detail().map(str::to_owned),
        };
    }

    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("tls") || lower.contains("certificate") || lower.contains("ssl") {
        DbError::TlsError(msg)
    } else if lower.contains("authentication") || lower.contains("password") {
        DbError::AuthFailed(msg)
    } else {
        DbError::ConnectionFailed(msg)
    }
}

fn format_uuid_bytes(raw: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for (idx, &b) in raw.iter().enumerate() {
        if matches!(idx, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

pub(crate) fn decode_pg_numeric(raw: &[u8]) -> Result<String, &'static str> {
    if raw.len() < 8 {
        return Err("truncated PostgreSQL NUMERIC header");
    }
    let ndigits = u16::from_be_bytes([raw[0], raw[1]]) as usize;
    let weight = i16::from_be_bytes([raw[2], raw[3]]);
    let sign = u16::from_be_bytes([raw[4], raw[5]]);
    let dscale = u16::from_be_bytes([raw[6], raw[7]]) as usize;

    match sign {
        0xC000 => return Ok("NaN".to_owned()),
        0xD000 => return Ok("Infinity".to_owned()),
        0xF000 => return Ok("-Infinity".to_owned()),
        0x0000 | 0x4000 => {}
        _ => return Err("unknown PostgreSQL NUMERIC sign"),
    }

    if raw.len() < 8 + ndigits * 2 {
        return Err("truncated PostgreSQL NUMERIC digits");
    }

    let mut digits = Vec::with_capacity(ndigits);
    for i in 0..ndigits {
        let off = 8 + i * 2;
        digits.push(u16::from_be_bytes([raw[off], raw[off + 1]]));
    }

    let mut out = String::new();
    if sign == 0x4000 {
        out.push('-');
    }

    if ndigits == 0 {
        out.push('0');
        if dscale > 0 {
            out.push('.');
            for _ in 0..dscale {
                out.push('0');
            }
        }
        return Ok(out);
    }

    let int_groups = i32::from(weight) + 1;
    if int_groups <= 0 {
        out.push('0');
    } else {
        let int_len = usize::try_from(int_groups).unwrap_or(0);
        for g in 0..int_len {
            let d = digits.get(g).copied().unwrap_or(0);
            if g == 0 {
                let _ = write!(out, "{d}");
            } else {
                let _ = write!(out, "{d:04}");
            }
        }
    }

    if dscale > 0 {
        out.push('.');
        let mut frac = String::new();
        if int_groups < 0 {
            let leading_zero_groups = usize::try_from(-int_groups).unwrap_or(0);
            for _ in 0..leading_zero_groups {
                frac.push_str("0000");
            }
        }
        let start_idx = if int_groups <= 0 {
            0
        } else {
            usize::try_from(int_groups).unwrap_or(0)
        };
        for d in digits.iter().skip(start_idx) {
            let _ = write!(frac, "{d:04}");
        }
        while frac.len() < dscale {
            frac.push('0');
        }
        frac.truncate(dscale);
        out.push_str(&frac);
    }

    Ok(out)
}

fn format_pg_date(days_since_2000: i32) -> String {
    // PostgreSQL epoch is 2000-01-01 = Unix day 10957.
    let unix_days = i64::from(days_since_2000) + 10_957;
    let (year, month, day) = civil_from_days(unix_days);
    format!("{year:04}-{month:02}-{day:02}")
}

fn format_pg_time(usecs: i64) -> String {
    let clamped = usecs.max(0);
    let total_secs = clamped / 1_000_000;
    let rem_usecs = clamped % 1_000_000;
    let hours = total_secs / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;
    if rem_usecs == 0 {
        format!("{hours:02}:{mins:02}:{secs:02}")
    } else {
        format!("{hours:02}:{mins:02}:{secs:02}.{rem_usecs:06}")
    }
}

fn format_pg_timestamp(usecs_since_2000: i64, with_tz: bool) -> String {
    const SECS_PER_DAY: i64 = 86_400;
    const USECS_PER_DAY: i64 = SECS_PER_DAY * 1_000_000;
    let days = usecs_since_2000.div_euclid(USECS_PER_DAY);
    let day_usecs = usecs_since_2000.rem_euclid(USECS_PER_DAY);
    let unix_days = days + 10_957;
    let (year, month, day) = civil_from_days(unix_days);
    let time_str = format_pg_time(day_usecs);
    if with_tz {
        format!("{year:04}-{month:02}-{day:02}T{time_str}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02} {time_str}")
    }
}

// Howard Hinnant's civil-from-days algorithm (pure integer, no external deps).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    (year, m, d)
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
    use kova_config::{SslConfig, SslMode};

    use super::{
        build_rustls_client_config, decode_pg_numeric, format_pg_date, format_pg_timestamp,
    };

    #[test]
    fn builds_rustls_client_config_for_all_ssl_modes() {
        for mode in [
            SslMode::Disable,
            SslMode::Prefer,
            SslMode::Require,
            SslMode::VerifyCa,
            SslMode::VerifyFull,
        ] {
            let cfg = SslConfig {
                mode,
                ca_cert: None,
                client_cert: None,
                client_key: None,
            };
            build_rustls_client_config(&cfg).expect("rustls config must build with ring provider");
        }
    }

    #[test]
    fn decodes_pg_numeric_and_temporal_values() {
        // 123.45 -> ndigits=2, weight=0, sign=0, dscale=2, digits=[123, 4500]
        let mut raw = Vec::new();
        raw.extend_from_slice(&2u16.to_be_bytes());
        raw.extend_from_slice(&0i16.to_be_bytes());
        raw.extend_from_slice(&0u16.to_be_bytes());
        raw.extend_from_slice(&2u16.to_be_bytes());
        raw.extend_from_slice(&123u16.to_be_bytes());
        raw.extend_from_slice(&4500u16.to_be_bytes());
        assert_eq!(decode_pg_numeric(&raw).expect("numeric"), "123.45");

        assert_eq!(format_pg_date(0), "2000-01-01");
        assert_eq!(format_pg_timestamp(0, true), "2000-01-01T00:00:00Z");
    }
}
