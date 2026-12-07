//! Asynchronous `MongoDB` wire-protocol (`OP_MSG` + BSON) driver (`KOVA-108`).
//!
//! Compiled strictly behind `#[cfg(feature = "db-drivers")]` so it runs only
//! inside the isolated `kova-db-worker` helper process (`0 B` pre-open RAM in `kova`).

use std::fmt::{self, Write as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use kova_config::{ConnectionProfile, DatabaseDialect, SslMode};
use rustls::pki_types::ServerName;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::db::driver::postgres::build_rustls_client_config;
use crate::db::driver::{
    DbConnection, DbFuture, await_with_cancel_and_timeout, ensure_read_only_mongodb,
    redact_secrets_in_text,
};
use crate::db::error::DbError;
use crate::db::model::{CellValue, QueryCancelHandle, QueryResultSet, ResultColumn};
use crate::db::secrets::ConnectionSecrets;

const OP_MSG: i32 = 2013;
const MAX_WIRE_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const HEADER_LEN: usize = 16;

type BsonDoc = Vec<(String, BsonValue)>;

enum MongoStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl MongoStream {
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

    async fn read_exact(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read_exact(buf).await,
            Self::Tls(s) => s.read_exact(buf).await,
        }
    }
}

/// Asynchronous `MongoDB` connection using `OP_MSG` + safe-Rust BSON framing.
pub(crate) struct MongoDbConnection {
    stream: Mutex<MongoStream>,
    next_request_id: AtomicI32,
    healthy: AtomicBool,
    server_version: Option<String>,
    default_db: String,
    read_only: bool,
    query_timeout: Duration,
}

impl fmt::Debug for MongoDbConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MongoDbConnection")
            .field("server_version", &self.server_version)
            .field("default_db", &self.default_db)
            .field("read_only", &self.read_only)
            .field("healthy", &self.healthy.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl MongoDbConnection {
    #[allow(
        clippy::too_many_lines,
        reason = "linear MongoDB TCP/TLS connect, hello handshake, SASL auth, and buildInfo setup"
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
                DbError::Validation("MongoDB profile requires a non-empty host".to_owned())
            })?
            .to_owned();
        let original_port = profile.effective_port().unwrap_or(27_017);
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
                                "failed to connect to MongoDB at {connect_host}:{connect_port}: {err}"
                            ),
                            secrets,
                        ))
                    })
            },
            Some(connect_timeout),
            "MongoDB TCP connect",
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
                        DbError::TlsError(format!("MongoDB TLS handshake failed: {err}"))
                    })
                },
                Some(connect_timeout),
                "MongoDB TLS handshake",
                cancel,
            )
            .await?;
            MongoStream::Tls(Box::new(tls_stream))
        } else {
            MongoStream::Plain(tcp)
        };

        let default_db = profile
            .database
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .unwrap_or("admin")
            .to_owned();

        let mut conn = Self {
            stream: Mutex::new(stream),
            next_request_id: AtomicI32::new(1),
            healthy: AtomicBool::new(true),
            server_version: None,
            default_db,
            read_only: profile.effective_read_only(),
            query_timeout,
        };

        // Handshake (`hello`) + optional authentication + `buildInfo`.
        let hello_cmd = vec![
            ("hello".to_owned(), BsonValue::Int32(1)),
            ("$db".to_owned(), BsonValue::String("admin".to_owned())),
        ];
        let hello_reply = conn
            .run_command_with_secrets(&hello_cmd, Some(connect_timeout), secrets, cancel)
            .await?;

        if let Some(password) = secrets.db_password.as_ref().filter(|p| !p.is_empty()) {
            let username = profile
                .username
                .as_deref()
                .map(str::trim)
                .unwrap_or_default();
            let mut payload = Vec::with_capacity(username.len() + password.len() + 2);
            payload.push(0);
            payload.extend_from_slice(username.as_bytes());
            payload.push(0);
            payload.extend_from_slice(password.as_bytes());
            let auth_db = if conn.default_db.is_empty() {
                "admin".to_owned()
            } else {
                conn.default_db.clone()
            };
            let auth_cmd = vec![
                ("saslStart".to_owned(), BsonValue::Int32(1)),
                (
                    "mechanism".to_owned(),
                    BsonValue::String("PLAIN".to_owned()),
                ),
                ("payload".to_owned(), BsonValue::Binary(0, payload)),
                ("$db".to_owned(), BsonValue::String(auth_db)),
            ];
            conn.run_command_with_secrets(&auth_cmd, Some(connect_timeout), secrets, cancel)
                .await
                .map_err(|err| match err {
                    DbError::QueryFailed { message, .. } => {
                        DbError::AuthFailed(redact_secrets_in_text(&message, secrets))
                    }
                    other => other,
                })?;
        }

        let mut server_version = bson_get_string(&hello_reply, "version").map(str::to_owned);
        if server_version.is_none() {
            let build_info_cmd = vec![
                ("buildInfo".to_owned(), BsonValue::Int32(1)),
                ("$db".to_owned(), BsonValue::String("admin".to_owned())),
            ];
            if let Ok(info) = conn
                .run_command_with_secrets(&build_info_cmd, Some(connect_timeout), secrets, cancel)
                .await
            {
                server_version = bson_get_string(&info, "version").map(str::to_owned);
            }
        }
        conn.server_version = server_version;

        Ok(conn)
    }

    async fn run_command_with_secrets(
        &self,
        doc: &[(String, BsonValue)],
        timeout: Option<Duration>,
        secrets: &ConnectionSecrets,
        cancel: &QueryCancelHandle,
    ) -> Result<Vec<(String, BsonValue)>, DbError> {
        let req_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let frame = encode_op_msg(req_id, doc)?;

        let result = await_with_cancel_and_timeout(
            async {
                let mut stream = self.stream.lock().await;
                if let Err(err) = stream.write_all(&frame).await {
                    self.healthy.store(false, Ordering::Relaxed);
                    return Err(DbError::ConnectionFailed(redact_secrets_in_text(
                        &format!("MongoDB write failed: {err}"),
                        secrets,
                    )));
                }
                if let Err(err) = stream.flush().await {
                    self.healthy.store(false, Ordering::Relaxed);
                    return Err(DbError::ConnectionFailed(redact_secrets_in_text(
                        &format!("MongoDB flush failed: {err}"),
                        secrets,
                    )));
                }
                read_op_msg_reply(&mut stream, secrets)
                    .await
                    .inspect_err(|_| {
                        self.healthy.store(false, Ordering::Relaxed);
                    })
            },
            timeout,
            "MongoDB command",
            cancel,
        )
        .await?;

        check_mongo_ok(&result, secrets)?;
        Ok(result)
    }

    async fn run_command(
        &self,
        doc: &[(String, BsonValue)],
        cancel: &QueryCancelHandle,
    ) -> Result<Vec<(String, BsonValue)>, DbError> {
        let empty = ConnectionSecrets::default();
        self.run_command_with_secrets(doc, Some(self.query_timeout), &empty, cancel)
            .await
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "bounded find helper takes db, collection, filter, limits, timing, and cancellation"
    )]
    async fn execute_find_bounded(
        &self,
        db_name: &str,
        collection: &str,
        filter: Vec<(String, BsonValue)>,
        requested_limit: Option<usize>,
        max_rows: usize,
        started: Instant,
        cancel: &QueryCancelHandle,
    ) -> Result<QueryResultSet, DbError> {
        let cap = max_rows.max(1);
        let effective_limit = requested_limit.map_or(cap, |l| l.clamp(1, cap));
        let fetch_limit = i64::try_from(effective_limit.saturating_add(1)).unwrap_or(i64::MAX);

        let cmd = vec![
            ("find".to_owned(), BsonValue::String(collection.to_owned())),
            ("filter".to_owned(), BsonValue::Document(filter)),
            ("limit".to_owned(), BsonValue::Int64(fetch_limit)),
            ("$db".to_owned(), BsonValue::String(db_name.to_owned())),
        ];
        let reply = self.run_command(&cmd, cancel).await?;
        let docs = extract_cursor_batch(&reply);
        let truncated = docs.len() > effective_limit;
        let rows = docs
            .into_iter()
            .take(effective_limit)
            .map(|doc| {
                let id_cell = bson_get(&doc, "_id").map_or(CellValue::Null, bson_to_cell_value);
                let json_text = bson_doc_to_json_string(&doc);
                vec![id_cell, CellValue::Json(json_text)]
            })
            .collect();

        Ok(QueryResultSet {
            columns: vec![
                ResultColumn {
                    name: "_id".to_owned(),
                    type_name: "ObjectId".to_owned(),
                    nullable: true,
                    table_name: Some(collection.to_owned()),
                    is_primary_key: true,
                },
                ResultColumn {
                    name: "document".to_owned(),
                    type_name: "json".to_owned(),
                    nullable: false,
                    table_name: Some(collection.to_owned()),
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
}

impl DbConnection for MongoDbConnection {
    fn dialect(&self) -> DatabaseDialect {
        DatabaseDialect::MongoDb
    }

    fn server_version(&self) -> Option<&str> {
        self.server_version.as_deref()
    }

    fn ping<'a>(&'a self, cancel: &'a QueryCancelHandle) -> DbFuture<'a, ()> {
        Box::pin(async move {
            let cmd = vec![
                ("ping".to_owned(), BsonValue::Int32(1)),
                ("$db".to_owned(), BsonValue::String("admin".to_owned())),
            ];
            let _reply = self.run_command(&cmd, cancel).await?;
            Ok(())
        })
    }

    #[allow(
        clippy::too_many_lines,
        reason = "single-entry MongoDB command dispatcher covers show, preview, shell find, and JSON commands"
    )]
    fn execute<'a>(
        &'a self,
        sql: &'a str,
        max_rows: usize,
        schema: Option<&'a str>,
        cancel: &'a QueryCancelHandle,
    ) -> DbFuture<'a, QueryResultSet> {
        Box::pin(async move {
            ensure_read_only_mongodb(self.read_only, sql)?;
            let started = Instant::now();
            let active_db = schema
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.default_db);
            let trimmed = sql.trim().trim_end_matches(';').trim();

            if trimmed.is_empty() {
                return Ok(empty_result(started));
            }

            let lower = trimmed.to_ascii_lowercase();
            if lower == "show dbs" || lower == "show databases" {
                let cmd = vec![
                    ("listDatabases".to_owned(), BsonValue::Int32(1)),
                    ("$db".to_owned(), BsonValue::String("admin".to_owned())),
                ];
                let reply = self.run_command(&cmd, cancel).await?;
                return Ok(format_list_databases_result(&reply, started));
            }

            if lower == "show collections" {
                let cmd = vec![
                    ("listCollections".to_owned(), BsonValue::Int32(1)),
                    ("$db".to_owned(), BsonValue::String(active_db.to_owned())),
                ];
                let reply = self.run_command(&cmd, cancel).await?;
                return Ok(format_list_collections_result(&reply, started));
            }

            if let Some((db_opt, collection, limit_opt)) = parse_explorer_select_preview(trimmed) {
                let target_db = db_opt.as_deref().unwrap_or(active_db);
                return self
                    .execute_find_bounded(
                        target_db,
                        &collection,
                        Vec::new(),
                        limit_opt,
                        max_rows,
                        started,
                        cancel,
                    )
                    .await;
            }

            if let Some((collection, filter)) = parse_shell_find(trimmed)? {
                return self
                    .execute_find_bounded(
                        active_db,
                        &collection,
                        filter,
                        None,
                        max_rows,
                        started,
                        cancel,
                    )
                    .await;
            }

            if trimmed.starts_with('{') {
                let json: JsonValue = serde_json::from_str(trimmed).map_err(|err| {
                    DbError::query(format!("invalid MongoDB JSON command: {err}"))
                })?;
                let JsonValue::Object(mut map) = json else {
                    return Err(DbError::Validation(
                        "MongoDB command must be a JSON object".to_owned(),
                    ));
                };

                let cmd_db = map
                    .get("$db")
                    .and_then(JsonValue::as_str)
                    .map_or_else(|| active_db.to_owned(), str::to_owned);

                // Bound `find` commands automatically.
                if let Some(collection) = map.get("find").and_then(JsonValue::as_str) {
                    let collection = collection.to_owned();
                    let filter = match map.get("filter") {
                        Some(JsonValue::Object(f)) => json_map_to_bson_doc(f),
                        _ => Vec::new(),
                    };
                    let requested_limit = map
                        .get("limit")
                        .and_then(JsonValue::as_u64)
                        .and_then(|v| usize::try_from(v).ok());
                    return self
                        .execute_find_bounded(
                            &cmd_db,
                            &collection,
                            filter,
                            requested_limit,
                            max_rows,
                            started,
                            cancel,
                        )
                        .await;
                }

                if !map.contains_key("$db") {
                    map.insert("$db".to_owned(), JsonValue::String(cmd_db));
                }
                let bson_cmd = json_map_to_bson_doc(&map);
                let reply = self.run_command(&bson_cmd, cancel).await?;
                return Ok(format_generic_command_reply(&reply, started));
            }

            Err(DbError::Validation(
                "unsupported MongoDB command syntax; use JSON command `{\"find\": \"collection\"}`, `db.<collection>.find({})`, `show dbs`, or `show collections`"
                    .to_owned(),
            ))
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
// Command helpers & result formatting
// ---------------------------------------------------------------------------

fn empty_result(started: Instant) -> QueryResultSet {
    QueryResultSet {
        columns: Vec::new(),
        rows: Vec::new(),
        rows_affected: None,
        execution_time_ms: elapsed_ms(started),
        truncated: false,
        warnings: Vec::new(),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn format_list_databases_result(reply: &[(String, BsonValue)], started: Instant) -> QueryResultSet {
    let mut rows = Vec::new();
    if let Some(BsonValue::Array(dbs)) = bson_get(reply, "databases") {
        for item in dbs {
            if let BsonValue::Document(doc) = item {
                let name = bson_get_string(doc, "name").unwrap_or_default().to_owned();
                let size = bson_get_i64(doc, "sizeOnDisk").unwrap_or(0);
                let empty = matches!(bson_get(doc, "empty"), Some(BsonValue::Bool(true)));
                rows.push(vec![
                    CellValue::Text(name),
                    CellValue::I64(size),
                    CellValue::Bool(empty),
                ]);
            }
        }
    }
    QueryResultSet {
        columns: vec![
            ResultColumn {
                name: "name".to_owned(),
                type_name: "string".to_owned(),
                nullable: false,
                table_name: None,
                is_primary_key: true,
            },
            ResultColumn {
                name: "size_bytes".to_owned(),
                type_name: "int64".to_owned(),
                nullable: false,
                table_name: None,
                is_primary_key: false,
            },
            ResultColumn {
                name: "empty".to_owned(),
                type_name: "bool".to_owned(),
                nullable: false,
                table_name: None,
                is_primary_key: false,
            },
        ],
        rows,
        rows_affected: None,
        execution_time_ms: elapsed_ms(started),
        truncated: false,
        warnings: Vec::new(),
    }
}

fn format_list_collections_result(
    reply: &[(String, BsonValue)],
    started: Instant,
) -> QueryResultSet {
    let docs = extract_cursor_batch(reply);
    let rows = docs
        .into_iter()
        .map(|doc| {
            let name = bson_get_string(&doc, "name").unwrap_or_default().to_owned();
            let kind = bson_get_string(&doc, "type")
                .unwrap_or("collection")
                .to_owned();
            vec![CellValue::Text(name), CellValue::Text(kind)]
        })
        .collect();
    QueryResultSet {
        columns: vec![
            ResultColumn {
                name: "name".to_owned(),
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
        ],
        rows,
        rows_affected: None,
        execution_time_ms: elapsed_ms(started),
        truncated: false,
        warnings: Vec::new(),
    }
}

fn format_generic_command_reply(reply: &[(String, BsonValue)], started: Instant) -> QueryResultSet {
    let batch = extract_cursor_batch(reply);
    if !batch.is_empty() {
        let rows = batch
            .into_iter()
            .map(|doc| vec![CellValue::Json(bson_doc_to_json_string(&doc))])
            .collect();
        return QueryResultSet {
            columns: vec![ResultColumn {
                name: "document".to_owned(),
                type_name: "json".to_owned(),
                nullable: false,
                table_name: None,
                is_primary_key: false,
            }],
            rows,
            rows_affected: None,
            execution_time_ms: elapsed_ms(started),
            truncated: false,
            warnings: Vec::new(),
        };
    }

    let rows_affected = bson_get_i64(reply, "n")
        .or_else(|| bson_get_i64(reply, "nModified"))
        .and_then(|n| u64::try_from(n).ok());

    QueryResultSet {
        columns: vec![ResultColumn {
            name: "result".to_owned(),
            type_name: "json".to_owned(),
            nullable: false,
            table_name: None,
            is_primary_key: false,
        }],
        rows: vec![vec![CellValue::Json(bson_doc_to_json_string(reply))]],
        rows_affected,
        execution_time_ms: elapsed_ms(started),
        truncated: false,
        warnings: Vec::new(),
    }
}

/// Parses Database Explorer's `SELECT * FROM "<db>"."<collection>" [LIMIT N]` preview query.
fn parse_explorer_select_preview(sql: &str) -> Option<(Option<String>, String, Option<usize>)> {
    let upper = sql.to_ascii_uppercase();
    if !upper.starts_with("SELECT ") {
        return None;
    }
    let from_idx = upper.find(" FROM ")?;
    let after_from = sql[from_idx + 6..].trim();
    let (target_part, limit_opt) =
        if let Some(lim_idx) = after_from.to_ascii_uppercase().find(" LIMIT ") {
            let target = after_from[..lim_idx].trim();
            let lim_str = after_from[lim_idx + 7..]
                .split_whitespace()
                .next()
                .unwrap_or("");
            (target, lim_str.parse::<usize>().ok())
        } else {
            (after_from, None)
        };

    let (db, coll) = if let Some((left, right)) = target_part.split_once('.') {
        (
            Some(unquote_ident(left.trim())),
            unquote_ident(right.trim()),
        )
    } else {
        (None, unquote_ident(target_part.trim()))
    };
    if coll.is_empty() {
        return None;
    }
    Some((db, coll, limit_opt))
}

fn unquote_ident(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('`') && trimmed.ends_with('`')))
    {
        trimmed[1..trimmed.len() - 1]
            .replace("\"\"", "\"")
            .replace("``", "`")
    } else {
        trimmed.to_owned()
    }
}

/// Parses `db.<collection>.find([json_filter])` or `find <collection> [json_filter]`.
fn parse_shell_find(input: &str) -> Result<Option<(String, BsonDoc)>, DbError> {
    if let Some(rest) = input.strip_prefix("db.")
        && let Some((coll, after_dot)) = rest.split_once(".find(")
        && let Some(arg) = after_dot.strip_suffix(')')
    {
        let coll = coll.trim();
        if coll.is_empty() {
            return Ok(None);
        }
        let filter = parse_optional_json_filter(arg)?;
        return Ok(Some((coll.to_owned(), filter)));
    }

    let mut parts = input.splitn(3, char::is_whitespace);
    if parts
        .next()
        .is_some_and(|kw| kw.eq_ignore_ascii_case("find"))
        && let Some(coll) = parts.next().filter(|c| !c.is_empty())
    {
        let filter = parse_optional_json_filter(parts.next().unwrap_or(""))?;
        return Ok(Some((coll.to_owned(), filter)));
    }

    Ok(None)
}

fn parse_optional_json_filter(raw: &str) -> Result<Vec<(String, BsonValue)>, DbError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let val: JsonValue = serde_json::from_str(trimmed)
        .map_err(|err| DbError::query(format!("invalid MongoDB filter JSON: {err}")))?;
    match val {
        JsonValue::Object(map) => Ok(json_map_to_bson_doc(&map)),
        _ => Err(DbError::Validation(
            "MongoDB filter must be a JSON object".to_owned(),
        )),
    }
}

fn extract_cursor_batch(reply: &[(String, BsonValue)]) -> Vec<Vec<(String, BsonValue)>> {
    let Some(BsonValue::Document(cursor)) = bson_get(reply, "cursor") else {
        return Vec::new();
    };
    let Some(BsonValue::Array(batch)) = bson_get(cursor, "firstBatch") else {
        return Vec::new();
    };
    batch
        .iter()
        .filter_map(|v| match v {
            BsonValue::Document(d) => Some(d.clone()),
            _ => None,
        })
        .collect()
}

fn check_mongo_ok(
    reply: &[(String, BsonValue)],
    secrets: &ConnectionSecrets,
) -> Result<(), DbError> {
    let ok = match bson_get(reply, "ok") {
        Some(BsonValue::Double(v)) => *v > 0.5,
        Some(BsonValue::Int32(v)) => *v != 0,
        Some(BsonValue::Int64(v)) => *v != 0,
        Some(BsonValue::Bool(v)) => *v,
        _ => false,
    };
    if ok {
        return Ok(());
    }
    let raw_msg = bson_get_string(reply, "errmsg").unwrap_or("MongoDB command failed");
    let code = bson_get_i64(reply, "code").map(|c| c.to_string());
    let redacted = redact_secrets_in_text(raw_msg, secrets);
    let is_auth = matches!(code.as_deref(), Some("18" | "13" | "334"))
        || redacted.to_ascii_lowercase().contains("authentication");
    if is_auth {
        Err(DbError::AuthFailed(redacted))
    } else {
        Err(DbError::QueryFailed {
            message: redacted,
            sql_state: code,
            line: None,
            column: None,
            position: None,
            hint: None,
            detail: None,
        })
    }
}

// ---------------------------------------------------------------------------
// Minimal 100% safe-Rust OP_MSG + BSON codec
// ---------------------------------------------------------------------------

/// BSON value subset used by the `MongoDB` wire adapter.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BsonValue {
    Double(f64),
    String(String),
    Document(Vec<(String, Self)>),
    Array(Vec<Self>),
    Binary(u8, Vec<u8>),
    ObjectId([u8; 12]),
    Bool(bool),
    DateTime(i64),
    Null,
    Int32(i32),
    Timestamp(u64),
    Int64(i64),
}

pub(crate) fn encode_op_msg(
    request_id: i32,
    doc: &[(String, BsonValue)],
) -> Result<Vec<u8>, DbError> {
    let bson_body = encode_bson_doc(doc)?;
    let total_len = HEADER_LEN + 4 + 1 + bson_body.len();
    let total_len_i32 = i32::try_from(total_len)
        .map_err(|_| DbError::Validation("MongoDB OP_MSG exceeds i32 length".to_owned()))?;
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&total_len_i32.to_le_bytes());
    out.extend_from_slice(&request_id.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes()); // response_to
    out.extend_from_slice(&OP_MSG.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // flag_bits
    out.push(0u8); // section kind 0 (single BSON body)
    out.extend_from_slice(&bson_body);
    Ok(out)
}

async fn read_op_msg_reply(
    stream: &mut MongoStream,
    secrets: &ConnectionSecrets,
) -> Result<Vec<(String, BsonValue)>, DbError> {
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header).await.map_err(|err| {
        DbError::ConnectionFailed(redact_secrets_in_text(
            &format!("MongoDB failed reading header: {err}"),
            secrets,
        ))
    })?;
    let msg_len_i32 = i32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let op_code = i32::from_le_bytes([header[12], header[13], header[14], header[15]]);
    let msg_len = usize::try_from(msg_len_i32).unwrap_or(0);
    if !(HEADER_LEN + 5..=MAX_WIRE_MESSAGE_BYTES).contains(&msg_len) {
        return Err(DbError::ConnectionFailed(format!(
            "invalid MongoDB wire message length: {msg_len_i32}"
        )));
    }
    if op_code != OP_MSG {
        return Err(DbError::ConnectionFailed(format!(
            "unexpected MongoDB opcode {op_code} (expected OP_MSG {OP_MSG})"
        )));
    }

    let body_len = msg_len - HEADER_LEN;
    let mut body = vec![0u8; body_len];
    stream.read_exact(&mut body).await.map_err(|err| {
        DbError::ConnectionFailed(redact_secrets_in_text(
            &format!("MongoDB failed reading body: {err}"),
            secrets,
        ))
    })?;

    // Skip 4-byte flag_bits; inspect section kind.
    if body.len() < 5 {
        return Err(DbError::ConnectionFailed(
            "truncated MongoDB OP_MSG body".to_owned(),
        ));
    }
    let section_kind = body[4];
    if section_kind != 0 {
        return Err(DbError::ConnectionFailed(format!(
            "unsupported MongoDB OP_MSG section kind {section_kind}"
        )));
    }
    let (doc, _) = decode_bson_doc(&body[5..])?;
    Ok(doc)
}

pub(crate) fn encode_bson_doc(doc: &[(String, BsonValue)]) -> Result<Vec<u8>, DbError> {
    let mut body = Vec::new();
    for (key, value) in doc {
        if key.contains('\0') {
            return Err(DbError::Validation(
                "BSON field key must not contain NUL byte".to_owned(),
            ));
        }
        encode_bson_element(&mut body, key, value)?;
    }
    body.push(0x00);
    let total_len = i32::try_from(4 + body.len())
        .map_err(|_| DbError::Validation("BSON document exceeds i32 length".to_owned()))?;
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

fn encode_bson_element(out: &mut Vec<u8>, key: &str, value: &BsonValue) -> Result<(), DbError> {
    match value {
        BsonValue::Double(v) => {
            out.push(0x01);
            write_cstring(out, key);
            out.extend_from_slice(&v.to_le_bytes());
        }
        BsonValue::String(s) => {
            out.push(0x02);
            write_cstring(out, key);
            let len = i32::try_from(s.len() + 1)
                .map_err(|_| DbError::Validation("BSON string too long".to_owned()))?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(s.as_bytes());
            out.push(0x00);
        }
        BsonValue::Document(sub) => {
            out.push(0x03);
            write_cstring(out, key);
            let encoded = encode_bson_doc(sub)?;
            out.extend_from_slice(&encoded);
        }
        BsonValue::Array(items) => {
            out.push(0x04);
            write_cstring(out, key);
            let indexed: Vec<(String, BsonValue)> = items
                .iter()
                .enumerate()
                .map(|(idx, v)| (idx.to_string(), v.clone()))
                .collect();
            let encoded = encode_bson_doc(&indexed)?;
            out.extend_from_slice(&encoded);
        }
        BsonValue::Binary(subtype, bytes) => {
            out.push(0x05);
            write_cstring(out, key);
            let len = i32::try_from(bytes.len())
                .map_err(|_| DbError::Validation("BSON binary too long".to_owned()))?;
            out.extend_from_slice(&len.to_le_bytes());
            out.push(*subtype);
            out.extend_from_slice(bytes);
        }
        BsonValue::ObjectId(oid) => {
            out.push(0x07);
            write_cstring(out, key);
            out.extend_from_slice(oid);
        }
        BsonValue::Bool(b) => {
            out.push(0x08);
            write_cstring(out, key);
            out.push(u8::from(*b));
        }
        BsonValue::DateTime(ms) => {
            out.push(0x09);
            write_cstring(out, key);
            out.extend_from_slice(&ms.to_le_bytes());
        }
        BsonValue::Null => {
            out.push(0x0A);
            write_cstring(out, key);
        }
        BsonValue::Int32(n) => {
            out.push(0x10);
            write_cstring(out, key);
            out.extend_from_slice(&n.to_le_bytes());
        }
        BsonValue::Timestamp(ts) => {
            out.push(0x11);
            write_cstring(out, key);
            out.extend_from_slice(&ts.to_le_bytes());
        }
        BsonValue::Int64(n) => {
            out.push(0x12);
            write_cstring(out, key);
            out.extend_from_slice(&n.to_le_bytes());
        }
    }
    Ok(())
}

fn write_cstring(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(s.as_bytes());
    out.push(0x00);
}

pub(crate) fn decode_bson_doc(input: &[u8]) -> Result<(Vec<(String, BsonValue)>, usize), DbError> {
    if input.len() < 5 {
        return Err(DbError::ConnectionFailed(
            "truncated BSON document".to_owned(),
        ));
    }
    let len_i32 = i32::from_le_bytes([input[0], input[1], input[2], input[3]]);
    let doc_len = usize::try_from(len_i32).unwrap_or(0);
    if doc_len < 5 || doc_len > input.len() {
        return Err(DbError::ConnectionFailed(format!(
            "invalid BSON document length {len_i32}"
        )));
    }
    let slice = &input[..doc_len];
    if slice[doc_len - 1] != 0x00 {
        return Err(DbError::ConnectionFailed(
            "BSON document missing NUL terminator".to_owned(),
        ));
    }

    let mut pos = 4usize;
    let mut fields = Vec::new();
    while pos < doc_len - 1 {
        let tag = slice[pos];
        pos += 1;
        let (key, next_pos) = read_cstring(slice, pos)?;
        pos = next_pos;
        let (val, new_pos) = decode_bson_value(tag, slice, pos)?;
        pos = new_pos;
        fields.push((key, val));
    }
    Ok((fields, doc_len))
}

fn read_cstring(slice: &[u8], start: usize) -> Result<(String, usize), DbError> {
    let nul_rel = slice[start..]
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| DbError::ConnectionFailed("unterminated BSON cstring".to_owned()))?;
    let text = String::from_utf8_lossy(&slice[start..start + nul_rel]).into_owned();
    Ok((text, start + nul_rel + 1))
}

fn decode_bson_value(tag: u8, slice: &[u8], pos: usize) -> Result<(BsonValue, usize), DbError> {
    match tag {
        0x01 => {
            let bytes = take_fixed::<8>(slice, pos)?;
            Ok((BsonValue::Double(f64::from_le_bytes(bytes)), pos + 8))
        }
        0x02 | 0x0D | 0x0E => {
            let len_bytes = take_fixed::<4>(slice, pos)?;
            let len = usize::try_from(i32::from_le_bytes(len_bytes)).unwrap_or(0);
            if len == 0 || pos + 4 + len > slice.len() {
                return Err(DbError::ConnectionFailed(
                    "invalid BSON string length".to_owned(),
                ));
            }
            let text = String::from_utf8_lossy(&slice[pos + 4..pos + 4 + len - 1]).into_owned();
            Ok((BsonValue::String(text), pos + 4 + len))
        }
        0x03 => {
            let (doc, consumed) = decode_bson_doc(&slice[pos..])?;
            Ok((BsonValue::Document(doc), pos + consumed))
        }
        0x04 => {
            let (doc, consumed) = decode_bson_doc(&slice[pos..])?;
            let items = doc.into_iter().map(|(_, v)| v).collect();
            Ok((BsonValue::Array(items), pos + consumed))
        }
        0x05 => {
            let len_bytes = take_fixed::<4>(slice, pos)?;
            let len = usize::try_from(i32::from_le_bytes(len_bytes)).unwrap_or(0);
            if pos + 5 + len > slice.len() {
                return Err(DbError::ConnectionFailed(
                    "invalid BSON binary length".to_owned(),
                ));
            }
            let subtype = slice[pos + 4];
            let data = slice[pos + 5..pos + 5 + len].to_vec();
            Ok((BsonValue::Binary(subtype, data), pos + 5 + len))
        }
        0x07 => {
            let oid = take_fixed::<12>(slice, pos)?;
            Ok((BsonValue::ObjectId(oid), pos + 12))
        }
        0x08 => {
            let b = *slice
                .get(pos)
                .ok_or_else(|| DbError::ConnectionFailed("truncated BSON bool".to_owned()))?;
            Ok((BsonValue::Bool(b != 0), pos + 1))
        }
        0x09 => {
            let bytes = take_fixed::<8>(slice, pos)?;
            Ok((BsonValue::DateTime(i64::from_le_bytes(bytes)), pos + 8))
        }
        0x0A | 0x06 | 0xFF | 0x7F => Ok((BsonValue::Null, pos)),
        0x10 => {
            let bytes = take_fixed::<4>(slice, pos)?;
            Ok((BsonValue::Int32(i32::from_le_bytes(bytes)), pos + 4))
        }
        0x11 => {
            let bytes = take_fixed::<8>(slice, pos)?;
            Ok((BsonValue::Timestamp(u64::from_le_bytes(bytes)), pos + 8))
        }
        0x12 => {
            let bytes = take_fixed::<8>(slice, pos)?;
            Ok((BsonValue::Int64(i64::from_le_bytes(bytes)), pos + 8))
        }
        0x13 => {
            // Decimal128 (16 bytes) -> render hex fallback
            let bytes = take_fixed::<16>(slice, pos)?;
            Ok((BsonValue::Binary(0x13, bytes.to_vec()), pos + 16))
        }
        other => Err(DbError::ConnectionFailed(format!(
            "unsupported BSON element tag 0x{other:02x}"
        ))),
    }
}

fn take_fixed<const N: usize>(slice: &[u8], pos: usize) -> Result<[u8; N], DbError> {
    let end = pos + N;
    if end > slice.len() {
        return Err(DbError::ConnectionFailed(
            "truncated BSON scalar".to_owned(),
        ));
    }
    let mut out = [0u8; N];
    out.copy_from_slice(&slice[pos..end]);
    Ok(out)
}

fn bson_get<'a>(doc: &'a [(String, BsonValue)], key: &str) -> Option<&'a BsonValue> {
    doc.iter().find_map(|(k, v)| (k == key).then_some(v))
}

fn bson_get_string<'a>(doc: &'a [(String, BsonValue)], key: &str) -> Option<&'a str> {
    match bson_get(doc, key) {
        Some(BsonValue::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn bson_get_i64(doc: &[(String, BsonValue)], key: &str) -> Option<i64> {
    match bson_get(doc, key) {
        Some(BsonValue::Int64(v)) => Some(*v),
        Some(BsonValue::Int32(v)) => Some(i64::from(*v)),
        #[allow(
            clippy::cast_possible_truncation,
            reason = "MongoDB command replies frequently encode integer counts as BSON doubles"
        )]
        Some(BsonValue::Double(v)) if v.is_finite() => Some(*v as i64),
        _ => None,
    }
}

fn format_object_id(oid: &[u8; 12]) -> String {
    let mut s = String::with_capacity(24);
    for b in oid {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn bson_to_cell_value(val: &BsonValue) -> CellValue {
    match val {
        BsonValue::Null => CellValue::Null,
        BsonValue::Bool(b) => CellValue::Bool(*b),
        BsonValue::Int32(n) => CellValue::I64(i64::from(*n)),
        BsonValue::Int64(n) => CellValue::I64(*n),
        BsonValue::Double(v) => CellValue::F64(*v),
        BsonValue::String(s) => CellValue::Text(s.clone()),
        BsonValue::ObjectId(oid) => CellValue::Text(format_object_id(oid)),
        BsonValue::DateTime(ms) => CellValue::Timestamp(format!("{ms}ms")),
        BsonValue::Timestamp(ts) => CellValue::U64(*ts),
        BsonValue::Binary(_, bytes) => CellValue::Bytes(bytes.clone()),
        BsonValue::Document(doc) => CellValue::Json(bson_doc_to_json_string(doc)),
        BsonValue::Array(items) => {
            let arr = JsonValue::Array(items.iter().map(bson_to_json_value).collect());
            CellValue::Json(arr.to_string())
        }
    }
}

fn bson_to_json_value(val: &BsonValue) -> JsonValue {
    match val {
        BsonValue::Null => JsonValue::Null,
        BsonValue::Bool(b) => JsonValue::Bool(*b),
        BsonValue::Int32(n) => JsonValue::Number(JsonNumber::from(*n)),
        BsonValue::Int64(n) => JsonValue::Number(JsonNumber::from(*n)),
        BsonValue::Double(v) => JsonNumber::from_f64(*v).map_or(JsonValue::Null, JsonValue::Number),
        BsonValue::String(s) => JsonValue::String(s.clone()),
        BsonValue::ObjectId(oid) => JsonValue::String(format_object_id(oid)),
        BsonValue::DateTime(ms) => JsonValue::Number(JsonNumber::from(*ms)),
        BsonValue::Timestamp(ts) => JsonValue::Number(JsonNumber::from(*ts)),
        BsonValue::Binary(_, bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for b in bytes {
                let _ = write!(hex, "{b:02x}");
            }
            JsonValue::String(hex)
        }
        BsonValue::Document(doc) => {
            let mut map = JsonMap::new();
            for (k, v) in doc {
                map.insert(k.clone(), bson_to_json_value(v));
            }
            JsonValue::Object(map)
        }
        BsonValue::Array(items) => JsonValue::Array(items.iter().map(bson_to_json_value).collect()),
    }
}

fn bson_doc_to_json_string(doc: &[(String, BsonValue)]) -> String {
    let mut map = JsonMap::new();
    for (k, v) in doc {
        map.insert(k.clone(), bson_to_json_value(v));
    }
    JsonValue::Object(map).to_string()
}

fn json_map_to_bson_doc(map: &JsonMap<String, JsonValue>) -> Vec<(String, BsonValue)> {
    map.iter()
        .map(|(k, v)| (k.clone(), json_to_bson_value(v)))
        .collect()
}

fn json_to_bson_value(val: &JsonValue) -> BsonValue {
    match val {
        JsonValue::Null => BsonValue::Null,
        JsonValue::Bool(b) => BsonValue::Bool(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                if let Ok(i32_val) = i32::try_from(i) {
                    BsonValue::Int32(i32_val)
                } else {
                    BsonValue::Int64(i)
                }
            } else if let Some(f) = n.as_f64() {
                BsonValue::Double(f)
            } else {
                BsonValue::Null
            }
        }
        JsonValue::String(s) => BsonValue::String(s.clone()),
        JsonValue::Array(items) => BsonValue::Array(items.iter().map(json_to_bson_value).collect()),
        JsonValue::Object(map) => BsonValue::Document(json_map_to_bson_doc(map)),
    }
}
