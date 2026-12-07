//! Asynchronous `Redis` wire-protocol (`RESP2`) driver (`KOVA-108`).
//!
//! Compiled strictly behind `#[cfg(feature = "db-drivers")]` so it runs only
//! inside the isolated `kova-db-worker` helper process (`0 B` pre-open RAM in `kova`).

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kova_config::{ConnectionProfile, DatabaseDialect, SslMode};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufStream};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::db::driver::postgres::build_rustls_client_config;
use crate::db::driver::{
    DbConnection, DbFuture, await_with_cancel_and_timeout, ensure_read_only_redis,
    redact_secrets_in_text, tokenize_redis_command,
};
use crate::db::error::DbError;
use crate::db::model::{CellValue, QueryCancelHandle, QueryResultSet, ResultColumn};
use crate::db::secrets::ConnectionSecrets;

const MAX_RESP_BULK_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESP_ARRAY_LEN: usize = 100_000;
const MAX_RESP_DEPTH: usize = 16;

enum RedisStream {
    Plain(BufStream<TcpStream>),
    Tls(Box<BufStream<TlsStream<TcpStream>>>),
}

impl RedisStream {
    async fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.write_all(buf).await,
            Self::Tls(s) => s.write_all(buf).await,
        }
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.flush().await,
            Self::Tls(s) => s.flush().await,
        }
    }

    async fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read_line(buf).await,
            Self::Tls(s) => s.read_line(buf).await,
        }
    }

    async fn read_exact(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read_exact(buf).await,
            Self::Tls(s) => s.read_exact(buf).await,
        }
    }
}

/// Decoded RESP2 value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RespValue {
    SimpleString(String),
    Error(String),
    Integer(i64),
    BulkString(Vec<u8>),
    Null,
    Array(Vec<Self>),
}

impl RespValue {
    fn as_lossy_string(&self) -> Option<String> {
        match self {
            Self::SimpleString(s) | Self::Error(s) => Some(s.clone()),
            Self::BulkString(b) => Some(String::from_utf8_lossy(b).into_owned()),
            Self::Integer(i) => Some(i.to_string()),
            Self::Null | Self::Array(_) => None,
        }
    }
}

/// Asynchronous `Redis` connection speaking `RESP2` over TCP or TLS.
pub(crate) struct RedisConnection {
    stream: Mutex<RedisStream>,
    healthy: AtomicBool,
    server_version: Option<String>,
    selected_db: Mutex<u16>,
    read_only: bool,
    query_timeout: Duration,
}

impl fmt::Debug for RedisConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedisConnection")
            .field("server_version", &self.server_version)
            .field("read_only", &self.read_only)
            .field("healthy", &self.healthy.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl RedisConnection {
    #[allow(
        clippy::too_many_lines,
        reason = "linear Redis TCP/TLS connect, AUTH, SELECT, PING, and INFO server handshake"
    )]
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
                DbError::Validation("Redis profile requires a non-empty host".to_owned())
            })?
            .to_owned();
        let original_port = profile.effective_port().unwrap_or(6379);
        let (connect_host, connect_port) = endpoint_override
            .clone()
            .unwrap_or_else(|| (original_host.clone(), original_port));

        let connect_timeout = Duration::from_secs(profile.pool.connect_timeout_secs.max(1));
        let query_timeout = Duration::from_secs(profile.pool.query_timeout_secs.max(1));

        let tcp = await_with_cancel_and_timeout(
            async {
                TcpStream::connect((connect_host.as_str(), connect_port))
                    .await
                    .map_err(|err| {
                        DbError::ConnectionFailed(redact_secrets_in_text(
                            &format!(
                                "failed to connect to Redis at {connect_host}:{connect_port}: {err}"
                            ),
                            secrets,
                        ))
                    })
            },
            Some(connect_timeout),
            "Redis TCP connect",
            cancel,
        )
        .await?;

        let stream = if matches!(
            profile.ssl.mode,
            SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull
        ) {
            let client_cfg = build_rustls_client_config(&profile.ssl)?;
            let connector = TlsConnector::from(Arc::new(client_cfg));
            let sni_host = original_host.clone();
            let server_name = ServerName::try_from(sni_host.clone()).map_err(|err| {
                DbError::TlsError(format!("invalid TLS server name `{sni_host}`: {err}"))
            })?;
            let tls_stream = await_with_cancel_and_timeout(
                async {
                    connector.connect(server_name, tcp).await.map_err(|err| {
                        DbError::TlsError(format!("Redis TLS handshake failed: {err}"))
                    })
                },
                Some(connect_timeout),
                "Redis TLS handshake",
                cancel,
            )
            .await?;
            RedisStream::Tls(Box::new(BufStream::new(tls_stream)))
        } else {
            RedisStream::Plain(BufStream::new(tcp))
        };

        let initial_db = profile
            .database
            .as_deref()
            .and_then(parse_redis_db_index)
            .unwrap_or(0);

        let mut conn = Self {
            stream: Mutex::new(stream),
            healthy: AtomicBool::new(true),
            server_version: None,
            selected_db: Mutex::new(0),
            read_only: profile.effective_read_only(),
            query_timeout,
        };

        if let Some(password) = secrets.db_password.as_ref().filter(|p| !p.is_empty()) {
            let auth_args: Vec<&str> = match profile
                .username
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
            {
                Some(user) => vec!["AUTH", user, password.as_str()],
                None => vec!["AUTH", password.as_str()],
            };
            let reply = conn
                .send_command_with_secrets(&auth_args, Some(connect_timeout), secrets, cancel)
                .await?;
            if let RespValue::Error(msg) = reply {
                return Err(DbError::AuthFailed(redact_secrets_in_text(&msg, secrets)));
            }
        }

        if initial_db != 0 {
            let db_str = initial_db.to_string();
            let reply = conn
                .send_command_with_secrets(
                    &["SELECT", &db_str],
                    Some(connect_timeout),
                    secrets,
                    cancel,
                )
                .await?;
            if let RespValue::Error(msg) = reply {
                return Err(DbError::ConnectionFailed(redact_secrets_in_text(
                    &msg, secrets,
                )));
            }
            *conn.selected_db.lock().await = initial_db;
        }

        // Verify health via PING and extract version via INFO server.
        let ping_reply = conn
            .send_command_with_secrets(&["PING"], Some(connect_timeout), secrets, cancel)
            .await?;
        if let RespValue::Error(msg) = ping_reply {
            let redacted = redact_secrets_in_text(&msg, secrets);
            if redacted.to_ascii_uppercase().contains("NOAUTH")
                || redacted.to_ascii_uppercase().contains("WRONGPASS")
            {
                return Err(DbError::AuthFailed(redacted));
            }
            return Err(DbError::ConnectionFailed(redacted));
        }

        if let Ok(info_reply) = conn
            .send_command_with_secrets(&["INFO", "server"], Some(connect_timeout), secrets, cancel)
            .await
            && let Some(info_text) = info_reply.as_lossy_string()
        {
            conn.server_version = extract_info_field(&info_text, "redis_version");
        }

        Ok(conn)
    }

    async fn send_command_with_secrets(
        &self,
        args: &[&str],
        timeout: Option<Duration>,
        secrets: &ConnectionSecrets,
        cancel: &QueryCancelHandle,
    ) -> Result<RespValue, DbError> {
        let encoded = encode_resp_command(args);
        await_with_cancel_and_timeout(
            async {
                let mut stream = self.stream.lock().await;
                if let Err(err) = stream.write_all(&encoded).await {
                    self.healthy.store(false, Ordering::Relaxed);
                    return Err(DbError::ConnectionFailed(redact_secrets_in_text(
                        &format!("Redis write failed: {err}"),
                        secrets,
                    )));
                }
                if let Err(err) = stream.flush().await {
                    self.healthy.store(false, Ordering::Relaxed);
                    return Err(DbError::ConnectionFailed(redact_secrets_in_text(
                        &format!("Redis flush failed: {err}"),
                        secrets,
                    )));
                }
                read_resp_value(&mut stream, 0, secrets)
                    .await
                    .inspect_err(|_| {
                        self.healthy.store(false, Ordering::Relaxed);
                    })
            },
            timeout,
            "Redis command",
            cancel,
        )
        .await
    }

    async fn send_command(
        &self,
        args: &[&str],
        cancel: &QueryCancelHandle,
    ) -> Result<RespValue, DbError> {
        let empty = ConnectionSecrets::default();
        self.send_command_with_secrets(args, Some(self.query_timeout), &empty, cancel)
            .await
    }

    async fn ensure_db_selected(
        &self,
        db_index: u16,
        cancel: &QueryCancelHandle,
    ) -> Result<(), DbError> {
        let mut current = self.selected_db.lock().await;
        if *current == db_index {
            return Ok(());
        }
        let idx_str = db_index.to_string();
        let reply = self.send_command(&["SELECT", &idx_str], cancel).await?;
        if let RespValue::Error(msg) = reply {
            return Err(DbError::query(msg));
        }
        *current = db_index;
        Ok(())
    }

    async fn execute_keyspace_scan(
        &self,
        pattern: Option<&str>,
        max_rows: usize,
        started: Instant,
        cancel: &QueryCancelHandle,
    ) -> Result<QueryResultSet, DbError> {
        let cap = max_rows.clamp(1, 1000);
        let count_str = cap.saturating_add(1).to_string();
        let scan_args: Vec<&str> = match pattern {
            Some(pat) if !pat.is_empty() => vec!["SCAN", "0", "MATCH", pat, "COUNT", &count_str],
            _ => vec!["SCAN", "0", "COUNT", &count_str],
        };
        let reply = self.send_command(&scan_args, cancel).await?;
        let (next_cursor, keys) = parse_scan_reply(reply)?;
        let truncated = next_cursor != "0" || keys.len() > cap;

        let mut rows = Vec::with_capacity(keys.len().min(cap));
        for key in keys.into_iter().take(cap) {
            let key_type = match self.send_command(&["TYPE", &key], cancel).await? {
                RespValue::SimpleString(s) => s,
                RespValue::BulkString(b) => String::from_utf8_lossy(&b).into_owned(),
                _ => "unknown".to_owned(),
            };
            let ttl = match self.send_command(&["TTL", &key], cancel).await? {
                RespValue::Integer(n) => n,
                _ => -1,
            };
            rows.push(vec![
                CellValue::Text(key),
                CellValue::Text(key_type),
                CellValue::I64(ttl),
            ]);
        }

        Ok(QueryResultSet {
            columns: vec![
                ResultColumn {
                    name: "key".to_owned(),
                    type_name: "string".to_owned(),
                    nullable: false,
                    table_name: None,
                    is_primary_key: true,
                },
                ResultColumn {
                    name: "type".to_owned(),
                    type_name: "string".to_owned(),
                    nullable: false,
                    table_name: None,
                    is_primary_key: false,
                },
                ResultColumn {
                    name: "ttl".to_owned(),
                    type_name: "int64".to_owned(),
                    nullable: false,
                    table_name: None,
                    is_primary_key: false,
                },
            ],
            rows,
            rows_affected: None,
            execution_time_ms: elapsed_ms(started),
            truncated,
            warnings: Vec::new(),
        })
    }

    async fn execute_key_preview(
        &self,
        key: &str,
        max_rows: usize,
        started: Instant,
        cancel: &QueryCancelHandle,
    ) -> Result<QueryResultSet, DbError> {
        let key_type = match self.send_command(&["TYPE", key], cancel).await? {
            RespValue::SimpleString(s) => s,
            RespValue::BulkString(b) => String::from_utf8_lossy(&b).into_owned(),
            _ => "none".to_owned(),
        };
        let ttl = match self.send_command(&["TTL", key], cancel).await? {
            RespValue::Integer(n) => n,
            _ => -1,
        };
        let cap = max_rows.clamp(1, 500);
        let stop_idx = cap.saturating_sub(1).to_string();
        let value_reply = match key_type.as_str() {
            "string" => self.send_command(&["GET", key], cancel).await?,
            "hash" => self.send_command(&["HGETALL", key], cancel).await?,
            "list" => {
                self.send_command(&["LRANGE", key, "0", &stop_idx], cancel)
                    .await?
            }
            "set" => self.send_command(&["SMEMBERS", key], cancel).await?,
            "zset" => {
                self.send_command(&["ZRANGE", key, "0", &stop_idx, "WITHSCORES"], cancel)
                    .await?
            }
            _ => RespValue::Null,
        };
        let value_cell = resp_to_cell_value(&value_reply);

        Ok(QueryResultSet {
            columns: vec![
                ResultColumn {
                    name: "key".to_owned(),
                    type_name: "string".to_owned(),
                    nullable: false,
                    table_name: Some(key.to_owned()),
                    is_primary_key: true,
                },
                ResultColumn {
                    name: "type".to_owned(),
                    type_name: "string".to_owned(),
                    nullable: false,
                    table_name: Some(key.to_owned()),
                    is_primary_key: false,
                },
                ResultColumn {
                    name: "ttl".to_owned(),
                    type_name: "int64".to_owned(),
                    nullable: false,
                    table_name: Some(key.to_owned()),
                    is_primary_key: false,
                },
                ResultColumn {
                    name: "value".to_owned(),
                    type_name: key_type.clone(),
                    nullable: true,
                    table_name: Some(key.to_owned()),
                    is_primary_key: false,
                },
            ],
            rows: vec![vec![
                CellValue::Text(key.to_owned()),
                CellValue::Text(key_type),
                CellValue::I64(ttl),
                value_cell,
            ]],
            rows_affected: None,
            execution_time_ms: elapsed_ms(started),
            truncated: false,
            warnings: Vec::new(),
        })
    }
}

impl DbConnection for RedisConnection {
    fn dialect(&self) -> DatabaseDialect {
        DatabaseDialect::Redis
    }

    fn server_version(&self) -> Option<&str> {
        self.server_version.as_deref()
    }

    fn ping<'a>(&'a self, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            let reply = self.send_command(&["PING"], cancel).await?;
            match reply {
                RespValue::Error(msg) => Err(DbError::ConnectionFailed(msg)),
                _ => Ok(()),
            }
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
            ensure_read_only_redis(self.read_only, sql)?;
            let started = Instant::now();
            if let Some(db_idx) = schema.and_then(parse_redis_db_index) {
                self.ensure_db_selected(db_idx, cancel).await?;
            }

            let trimmed = sql.trim().trim_end_matches(';').trim();
            if trimmed.is_empty() {
                return Ok(QueryResultSet {
                    columns: Vec::new(),
                    rows: Vec::new(),
                    rows_affected: None,
                    execution_time_ms: elapsed_ms(started),
                    truncated: false,
                    warnings: Vec::new(),
                });
            }

            // Support Database Explorer `SELECT * FROM "<db>"."<key>" [LIMIT N]` preview.
            if let Some((db_opt, key)) = parse_explorer_key_select(trimmed) {
                if let Some(db_idx) = db_opt.as_deref().and_then(parse_redis_db_index) {
                    self.ensure_db_selected(db_idx, cancel).await?;
                }
                return self
                    .execute_key_preview(&key, max_rows, started, cancel)
                    .await;
            }

            let tokens = tokenize_redis_command(trimmed)?;
            let Some(verb) = tokens.first() else {
                return Ok(QueryResultSet {
                    columns: Vec::new(),
                    rows: Vec::new(),
                    rows_affected: None,
                    execution_time_ms: elapsed_ms(started),
                    truncated: false,
                    warnings: Vec::new(),
                });
            };

            if verb.eq_ignore_ascii_case("KEYSPACE") {
                let pattern = tokens.get(1).map(String::as_str);
                return self
                    .execute_keyspace_scan(pattern, max_rows, started, cancel)
                    .await;
            }

            let arg_refs: Vec<&str> = tokens.iter().map(String::as_str).collect();
            let reply = self.send_command(&arg_refs, cancel).await?;
            if verb.eq_ignore_ascii_case("SELECT")
                && !matches!(reply, RespValue::Error(_))
                && let Some(idx) = tokens.get(1).and_then(|s| parse_redis_db_index(s))
            {
                *self.selected_db.lock().await = idx;
            }

            format_resp_result(reply, max_rows, started)
        })
    }

    fn execute_params<'a>(
        &'a self,
        sql: &'a str,
        _params: &'a [CellValue],
        max_rows: usize,
        schema: Option<&'a str>,
        cancel: &'a QueryCancelHandle,
    ) -> DbFuture<'a, QueryResultSet> {
        self.execute(sql, max_rows, schema, cancel)
    }

    fn begin<'a>(&'a self, _read_only: bool, _cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn commit<'a>(&'a self, _cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn rollback(&self) -> DbFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// RESP2 codec & formatting helpers
// ---------------------------------------------------------------------------

pub(crate) fn encode_resp_command(args: &[&str]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out
}

async fn read_resp_value(
    stream: &mut RedisStream,
    depth: usize,
    secrets: &ConnectionSecrets,
) -> Result<RespValue, DbError> {
    if depth > MAX_RESP_DEPTH {
        return Err(DbError::ConnectionFailed(
            "Redis RESP nesting depth exceeded".to_owned(),
        ));
    }

    let mut line = String::new();
    let n = stream.read_line(&mut line).await.map_err(|err| {
        DbError::ConnectionFailed(redact_secrets_in_text(
            &format!("Redis read failed: {err}"),
            secrets,
        ))
    })?;
    if n == 0 {
        return Err(DbError::ConnectionFailed(
            "Redis connection closed unexpectedly".to_owned(),
        ));
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let Some(prefix) = trimmed.as_bytes().first().copied() else {
        return Err(DbError::ConnectionFailed(
            "empty Redis RESP line".to_owned(),
        ));
    };
    let rest = &trimmed[1..];

    match prefix {
        b'+' => Ok(RespValue::SimpleString(rest.to_owned())),
        b'-' => Ok(RespValue::Error(redact_secrets_in_text(rest, secrets))),
        b':' => {
            let val = rest.parse::<i64>().map_err(|err| {
                DbError::ConnectionFailed(format!("invalid Redis integer `{rest}`: {err}"))
            })?;
            Ok(RespValue::Integer(val))
        }
        b'$' => {
            let len = rest.parse::<isize>().map_err(|err| {
                DbError::ConnectionFailed(format!("invalid Redis bulk length `{rest}`: {err}"))
            })?;
            if len < 0 {
                return Ok(RespValue::Null);
            }
            let len_usize = usize::try_from(len).unwrap_or(0);
            if len_usize > MAX_RESP_BULK_BYTES {
                return Err(DbError::ConnectionFailed(format!(
                    "Redis bulk payload {len_usize} exceeds safety limit"
                )));
            }
            let mut buf = vec![0u8; len_usize + 2];
            stream.read_exact(&mut buf).await.map_err(|err| {
                DbError::ConnectionFailed(redact_secrets_in_text(
                    &format!("Redis bulk read failed: {err}"),
                    secrets,
                ))
            })?;
            buf.truncate(len_usize);
            Ok(RespValue::BulkString(buf))
        }
        b'*' => {
            let count = rest.parse::<isize>().map_err(|err| {
                DbError::ConnectionFailed(format!("invalid Redis array length `{rest}`: {err}"))
            })?;
            if count < 0 {
                return Ok(RespValue::Null);
            }
            let count_usize = usize::try_from(count).unwrap_or(0);
            if count_usize > MAX_RESP_ARRAY_LEN {
                return Err(DbError::ConnectionFailed(format!(
                    "Redis array length {count_usize} exceeds safety limit"
                )));
            }
            let mut items = Vec::with_capacity(count_usize);
            for _ in 0..count_usize {
                let item = Box::pin(read_resp_value(stream, depth + 1, secrets)).await?;
                items.push(item);
            }
            Ok(RespValue::Array(items))
        }
        other => Err(DbError::ConnectionFailed(format!(
            "unexpected Redis RESP prefix byte 0x{other:02x}"
        ))),
    }
}

fn format_resp_result(
    reply: RespValue,
    max_rows: usize,
    started: Instant,
) -> Result<QueryResultSet, DbError> {
    let cap = max_rows.max(1);
    match reply {
        RespValue::Error(msg) => Err(DbError::query(msg)),
        RespValue::Array(items) => {
            let truncated = items.len() > cap;
            let rows = items
                .into_iter()
                .take(cap)
                .map(|item| vec![resp_to_cell_value(&item)])
                .collect();
            Ok(QueryResultSet {
                columns: vec![ResultColumn {
                    name: "value".to_owned(),
                    type_name: "resp".to_owned(),
                    nullable: true,
                    table_name: None,
                    is_primary_key: false,
                }],
                rows,
                rows_affected: None,
                execution_time_ms: elapsed_ms(started),
                truncated,
                warnings: Vec::new(),
            })
        }
        other => Ok(QueryResultSet {
            columns: vec![ResultColumn {
                name: "value".to_owned(),
                type_name: "resp".to_owned(),
                nullable: true,
                table_name: None,
                is_primary_key: false,
            }],
            rows: vec![vec![resp_to_cell_value(&other)]],
            rows_affected: None,
            execution_time_ms: elapsed_ms(started),
            truncated: false,
            warnings: Vec::new(),
        }),
    }
}

fn resp_to_cell_value(val: &RespValue) -> CellValue {
    match val {
        RespValue::Null => CellValue::Null,
        RespValue::Integer(n) => CellValue::I64(*n),
        RespValue::SimpleString(s) | RespValue::Error(s) => CellValue::Text(s.clone()),
        RespValue::BulkString(b) => match std::str::from_utf8(b) {
            Ok(s) => CellValue::Text(s.to_owned()),
            Err(_) => CellValue::Bytes(b.clone()),
        },
        RespValue::Array(items) => {
            let json_items: Vec<serde_json::Value> = items
                .iter()
                .map(|i| match i {
                    RespValue::Null => serde_json::Value::Null,
                    RespValue::Integer(n) => serde_json::Value::from(*n),
                    RespValue::SimpleString(s) | RespValue::Error(s) => {
                        serde_json::Value::String(s.clone())
                    }
                    RespValue::BulkString(b) => {
                        serde_json::Value::String(String::from_utf8_lossy(b).into_owned())
                    }
                    RespValue::Array(_) => serde_json::Value::String(format!("{i:?}")),
                })
                .collect();
            CellValue::Json(serde_json::Value::Array(json_items).to_string())
        }
    }
}

fn parse_scan_reply(reply: RespValue) -> Result<(String, Vec<String>), DbError> {
    match reply {
        RespValue::Error(msg) => Err(DbError::query(msg)),
        RespValue::Array(mut items) if items.len() == 2 => {
            let keys_val = items.pop().unwrap_or(RespValue::Null);
            let cursor_val = items.pop().unwrap_or(RespValue::Null);
            let cursor = cursor_val
                .as_lossy_string()
                .unwrap_or_else(|| "0".to_owned());
            let keys = match keys_val {
                RespValue::Array(arr) => arr
                    .into_iter()
                    .filter_map(|v| v.as_lossy_string())
                    .collect(),
                _ => Vec::new(),
            };
            Ok((cursor, keys))
        }
        other => Err(DbError::ConnectionFailed(format!(
            "unexpected Redis SCAN reply: {other:?}"
        ))),
    }
}

pub(crate) fn parse_redis_db_index(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digits = trimmed
        .strip_prefix("db")
        .or_else(|| trimmed.strip_prefix("DB"))
        .unwrap_or(trimmed);
    digits.parse::<u16>().ok()
}

fn extract_info_field(info: &str, field: &str) -> Option<String> {
    for line in info.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case(field)
        {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
    }
    None
}

fn parse_explorer_key_select(sql: &str) -> Option<(Option<String>, String)> {
    let upper = sql.to_ascii_uppercase();
    if !upper.starts_with("SELECT ") {
        return None;
    }
    let from_idx = upper.find(" FROM ")?;
    let after_from = sql[from_idx + 6..].trim();
    let target_part = if let Some(lim_idx) = after_from.to_ascii_uppercase().find(" LIMIT ") {
        after_from[..lim_idx].trim()
    } else {
        after_from
    };
    let (db, key) = if let Some((left, right)) = target_part.split_once('.') {
        (
            Some(unquote_ident(left.trim())),
            unquote_ident(right.trim()),
        )
    } else {
        (None, unquote_ident(target_part.trim()))
    };
    if key.is_empty() {
        return None;
    }
    Some((db, key))
}

fn unquote_ident(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].replace("\"\"", "\"")
    } else {
        trimmed.to_owned()
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
