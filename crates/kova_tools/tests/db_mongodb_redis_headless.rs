//! Headless fake-server integration tests for `MongoDB` and `Redis` adapters (`KOVA-108`).
//!
//! Covers:
//! - Engine-specific connect / health models over real TCP wire protocols (`OP_MSG` + BSON, `RESP2`)
//! - `MongoDB` database/collection discovery and bounded preview with truncation
//! - `Redis` keyspace/type/TTL discovery, key preview, and PROD destructive command blocking
//! - Lazy `kova-db-worker` loading (`0 B` pre-open RAM) and hibernation
//! - Non-secret auto-discovery (`docker-compose.yml` + Spring YAML) and discovery error redaction
//! - Secret redaction on authentication failures
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "integration tests assert adapter wire behavior and redaction invariants directly"
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use kova_config::{
    ConnectionProfile, ConnectionScope, DatabaseDialect, DbDriverLifecyclePolicy, EnvironmentTag,
    PasswordStorage, PoolConfig, SshTunnelConfig, SslConfig, SslMode,
};
use kova_tools::db::{
    CellValue, ConnectionSecrets, DatabaseEngine, DbError, DbWorkerState, HibernateOutcome,
    QueryCancelHandle, discover_project_databases_for_project,
};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufStream};
use tokio::net::{TcpListener, TcpStream};
use zeroize::Zeroizing;

fn worker_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_kova-db-worker"))
}

fn fast_policy() -> DbDriverLifecyclePolicy {
    DbDriverLifecyclePolicy {
        idle_hibernate_secs: 30,
        shutdown_grace_ms: 1_500,
        startup_timeout_ms: 10_000,
        hibernate_on_panel_close: true,
        max_helper_rss_mib: Some(512),
        ..DbDriverLifecyclePolicy::default()
    }
}

fn mongo_profile(id: &str, port: u16, env: EnvironmentTag, read_only: bool) -> ConnectionProfile {
    ConnectionProfile {
        id: id.to_owned(),
        name: format!("Mongo {id}"),
        dialect: DatabaseDialect::MongoDb,
        scope: ConnectionScope::Global,
        environment: env,
        read_only,
        host: Some("127.0.0.1".to_owned()),
        port: Some(port),
        database: Some("orders".to_owned()),
        username: Some("appuser".to_owned()),
        file_path: None,
        ssl: SslConfig {
            mode: SslMode::Disable,
            ..SslConfig::default()
        },
        ssh: SshTunnelConfig::default(),
        password_storage: PasswordStorage::SessionOnly,
        pool: PoolConfig {
            max_connections: 2,
            connect_timeout_secs: 5,
            idle_timeout_secs: 30,
            query_timeout_secs: 10,
        },
    }
}

fn redis_profile(id: &str, port: u16, env: EnvironmentTag, read_only: bool) -> ConnectionProfile {
    ConnectionProfile {
        id: id.to_owned(),
        name: format!("Redis {id}"),
        dialect: DatabaseDialect::Redis,
        scope: ConnectionScope::Global,
        environment: env,
        read_only,
        host: Some("127.0.0.1".to_owned()),
        port: Some(port),
        database: Some("0".to_owned()),
        username: None,
        file_path: None,
        ssl: SslConfig {
            mode: SslMode::Disable,
            ..SslConfig::default()
        },
        ssh: SshTunnelConfig::default(),
        password_storage: PasswordStorage::SessionOnly,
        pool: PoolConfig {
            max_connections: 2,
            connect_timeout_secs: 5,
            idle_timeout_secs: 30,
            query_timeout_secs: 10,
        },
    }
}

// ---------------------------------------------------------------------------
// Fake MongoDB OP_MSG + BSON wire server
// ---------------------------------------------------------------------------

struct FakeMongoServer {
    port: u16,
    mutating_commands_seen: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for FakeMongoServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_fake_mongo_server(expected_password: &'static str) -> FakeMongoServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mongo");
    let port = listener.local_addr().expect("addr").port();
    let mutating_seen = Arc::new(AtomicUsize::new(0));
    let mutating_bg = Arc::clone(&mutating_seen);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mutating_conn = Arc::clone(&mutating_bg);
            tokio::spawn(async move {
                handle_fake_mongo_client(stream, expected_password, mutating_conn).await;
            });
        }
    });

    FakeMongoServer {
        port,
        mutating_commands_seen: mutating_seen,
        handle,
    }
}

async fn handle_fake_mongo_client(
    mut stream: TcpStream,
    expected_password: &str,
    mutating_seen: Arc<AtomicUsize>,
) {
    loop {
        let mut header = [0u8; 16];
        if stream.read_exact(&mut header).await.is_err() {
            break;
        }
        let msg_len = i32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let req_id = i32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let Ok(body_len) = usize::try_from(msg_len - 16) else {
            break;
        };
        let mut body = vec![0u8; body_len];
        if stream.read_exact(&mut body).await.is_err() {
            break;
        }
        if body.len() < 6 {
            break;
        }
        let cmd_doc = &body[5..];
        let cmd_text = String::from_utf8_lossy(cmd_doc);

        let reply_bson = if cmd_text.contains("hello\0") {
            bson_doc(&[
                ("ok", BsonVal::Double(1.0)),
                ("isWritablePrimary", BsonVal::Bool(true)),
            ])
        } else if cmd_text.contains("buildInfo\0") {
            bson_doc(&[
                ("ok", BsonVal::Double(1.0)),
                ("version", BsonVal::Str("7.0.12-fake")),
            ])
        } else if cmd_text.contains("saslStart\0") {
            let expected_payload = format!("\0appuser\0{expected_password}");
            if cmd_doc
                .windows(expected_payload.len())
                .any(|w| w == expected_payload.as_bytes())
            {
                bson_doc(&[("ok", BsonVal::Double(1.0)), ("done", BsonVal::Bool(true))])
            } else {
                // Intentionally echo part of payload to verify client redacts secrets!
                let leaked = format!(
                    "Authentication failed for payload containing {}",
                    extract_sasl_password(cmd_doc).unwrap_or_default()
                );
                bson_doc(&[
                    ("ok", BsonVal::Double(0.0)),
                    ("code", BsonVal::Int32(18)),
                    ("errmsg", BsonVal::Str(&leaked)),
                ])
            }
        } else if cmd_text.contains("ping\0") {
            bson_doc(&[("ok", BsonVal::Double(1.0))])
        } else if cmd_text.contains("listDatabases\0") {
            let dbs = vec![
                bson_doc(&[
                    ("name", BsonVal::Str("admin")),
                    ("sizeOnDisk", BsonVal::Int64(4096)),
                    ("empty", BsonVal::Bool(false)),
                ]),
                bson_doc(&[
                    ("name", BsonVal::Str("orders")),
                    ("sizeOnDisk", BsonVal::Int64(65536)),
                    ("empty", BsonVal::Bool(false)),
                ]),
            ];
            bson_doc(&[
                ("ok", BsonVal::Double(1.0)),
                ("databases", BsonVal::DocArray(dbs)),
            ])
        } else if cmd_text.contains("listCollections\0") {
            let colls = vec![
                bson_doc(&[
                    ("name", BsonVal::Str("invoices")),
                    ("type", BsonVal::Str("collection")),
                ]),
                bson_doc(&[
                    ("name", BsonVal::Str("customers")),
                    ("type", BsonVal::Str("collection")),
                ]),
            ];
            let cursor = bson_doc(&[
                ("id", BsonVal::Int64(0)),
                ("firstBatch", BsonVal::DocArray(colls)),
            ]);
            bson_doc(&[
                ("ok", BsonVal::Double(1.0)),
                ("cursor", BsonVal::RawDoc(cursor)),
            ])
        } else if cmd_text.contains("listIndexes\0") {
            let idx_key = bson_doc(&[("_id", BsonVal::Int32(1))]);
            let idxs = vec![bson_doc(&[
                ("name", BsonVal::Str("_id_")),
                ("key", BsonVal::RawDoc(idx_key)),
            ])];
            let cursor = bson_doc(&[
                ("id", BsonVal::Int64(0)),
                ("firstBatch", BsonVal::DocArray(idxs)),
            ]);
            bson_doc(&[
                ("ok", BsonVal::Double(1.0)),
                ("cursor", BsonVal::RawDoc(cursor)),
            ])
        } else if cmd_text.contains("find\0") {
            let docs = vec![
                bson_doc(&[
                    ("_id", BsonVal::Str("ord-1")),
                    ("status", BsonVal::Str("paid")),
                    ("total", BsonVal::Int32(120)),
                ]),
                bson_doc(&[
                    ("_id", BsonVal::Str("ord-2")),
                    ("status", BsonVal::Str("open")),
                    ("total", BsonVal::Int32(45)),
                ]),
                bson_doc(&[
                    ("_id", BsonVal::Str("ord-3")),
                    ("status", BsonVal::Str("open")),
                    ("total", BsonVal::Int32(99)),
                ]),
                bson_doc(&[
                    ("_id", BsonVal::Str("ord-4")),
                    ("status", BsonVal::Str("shipped")),
                    ("total", BsonVal::Int32(300)),
                ]),
            ];
            let cursor = bson_doc(&[
                ("id", BsonVal::Int64(0)),
                ("firstBatch", BsonVal::DocArray(docs)),
            ]);
            bson_doc(&[
                ("ok", BsonVal::Double(1.0)),
                ("cursor", BsonVal::RawDoc(cursor)),
            ])
        } else {
            mutating_seen.fetch_add(1, Ordering::Relaxed);
            bson_doc(&[("ok", BsonVal::Double(1.0)), ("n", BsonVal::Int32(1))])
        };

        let frame = wrap_op_msg_reply(req_id, &reply_bson);
        if stream.write_all(&frame).await.is_err() {
            break;
        }
    }
}

fn extract_sasl_password(raw: &[u8]) -> Option<String> {
    let needle = b"\0appuser\0";
    let start = raw.windows(needle.len()).position(|w| w == needle)? + needle.len();
    let end = raw[start..]
        .iter()
        .position(|&b| b == 0)
        .map_or(raw.len(), |rel| start + rel);
    Some(String::from_utf8_lossy(&raw[start..end]).into_owned())
}

enum BsonVal<'a> {
    Double(f64),
    Str(&'a str),
    Bool(bool),
    Int32(i32),
    Int64(i64),
    RawDoc(Vec<u8>),
    DocArray(Vec<Vec<u8>>),
}

fn bson_doc(fields: &[(&str, BsonVal<'_>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (k, v) in fields {
        match v {
            BsonVal::Double(d) => {
                body.push(0x01);
                body.extend_from_slice(k.as_bytes());
                body.push(0);
                body.extend_from_slice(&d.to_le_bytes());
            }
            BsonVal::Str(s) => {
                body.push(0x02);
                body.extend_from_slice(k.as_bytes());
                body.push(0);
                let len = i32::try_from(s.len() + 1).expect("len");
                body.extend_from_slice(&len.to_le_bytes());
                body.extend_from_slice(s.as_bytes());
                body.push(0);
            }
            BsonVal::Bool(b) => {
                body.push(0x08);
                body.extend_from_slice(k.as_bytes());
                body.push(0);
                body.push(u8::from(*b));
            }
            BsonVal::Int32(n) => {
                body.push(0x10);
                body.extend_from_slice(k.as_bytes());
                body.push(0);
                body.extend_from_slice(&n.to_le_bytes());
            }
            BsonVal::Int64(n) => {
                body.push(0x12);
                body.extend_from_slice(k.as_bytes());
                body.push(0);
                body.extend_from_slice(&n.to_le_bytes());
            }
            BsonVal::RawDoc(raw) => {
                body.push(0x03);
                body.extend_from_slice(k.as_bytes());
                body.push(0);
                body.extend_from_slice(raw);
            }
            BsonVal::DocArray(docs) => {
                body.push(0x04);
                body.extend_from_slice(k.as_bytes());
                body.push(0);
                let mut arr_body = Vec::new();
                for (i, d) in docs.iter().enumerate() {
                    arr_body.push(0x03);
                    arr_body.extend_from_slice(i.to_string().as_bytes());
                    arr_body.push(0);
                    arr_body.extend_from_slice(d);
                }
                arr_body.push(0);
                let arr_len = i32::try_from(4 + arr_body.len()).expect("len");
                body.extend_from_slice(&arr_len.to_le_bytes());
                body.extend_from_slice(&arr_body);
            }
        }
    }
    body.push(0);
    let total = i32::try_from(4 + body.len()).expect("len");
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn wrap_op_msg_reply(response_to: i32, bson_body: &[u8]) -> Vec<u8> {
    let total = i32::try_from(16 + 4 + 1 + bson_body.len()).expect("len");
    let mut out = Vec::with_capacity(usize::try_from(total).expect("usize"));
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&1i32.to_le_bytes());
    out.extend_from_slice(&response_to.to_le_bytes());
    out.extend_from_slice(&2013i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.push(0u8);
    out.extend_from_slice(bson_body);
    out
}

// ---------------------------------------------------------------------------
// Fake Redis RESP2 wire server
// ---------------------------------------------------------------------------

struct FakeRedisServer {
    port: u16,
    destructive_commands_seen: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for FakeRedisServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_fake_redis_server(expected_password: &'static str) -> FakeRedisServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind redis");
    let port = listener.local_addr().expect("addr").port();
    let destructive = Arc::new(AtomicUsize::new(0));
    let destructive_bg = Arc::clone(&destructive);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let destructive_conn = Arc::clone(&destructive_bg);
            tokio::spawn(async move {
                handle_fake_redis_client(stream, expected_password, destructive_conn).await;
            });
        }
    });

    FakeRedisServer {
        port,
        destructive_commands_seen: destructive,
        handle,
    }
}

async fn handle_fake_redis_client(
    stream: TcpStream,
    expected_password: &str,
    destructive_seen: Arc<AtomicUsize>,
) {
    let mut io = BufStream::new(stream);
    let mut selected_db = 0u16;

    while let Some(args) = read_resp_array(&mut io).await {
        let Some(cmd) = args.first().map(|s| s.to_ascii_uppercase()) else {
            break;
        };
        let reply = match cmd.as_str() {
            "AUTH" => {
                let supplied = args.last().map_or("", String::as_str);
                if supplied == expected_password {
                    b"+OK\r\n".to_vec()
                } else {
                    // Deliberately echo supplied password to verify client redaction!
                    format!("-WRONGPASS invalid password `{supplied}`\r\n").into_bytes()
                }
            }
            "PING" => b"+PONG\r\n".to_vec(),
            "SELECT" => {
                selected_db = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                b"+OK\r\n".to_vec()
            }
            "INFO" => {
                let section = args.get(1).map(|s| s.to_ascii_lowercase());
                let body = match section.as_deref() {
                    Some("keyspace") => {
                        "# Keyspace\r\ndb0:keys=3,expires=2,avg_ttl=60000\r\ndb1:keys=1,expires=0,avg_ttl=0\r\n"
                    }
                    _ => "# Server\r\nredis_version:7.2.4-fake\r\n",
                };
                format!("${}\r\n{body}\r\n", body.len()).into_bytes()
            }
            "SCAN" => {
                if selected_db == 0 {
                    b"*2\r\n$1\r\n0\r\n*3\r\n$10\r\nsession:42\r\n$13\r\nfeature:flags\r\n$10\r\nqueue:jobs\r\n"
                        .to_vec()
                } else {
                    b"*2\r\n$1\r\n0\r\n*1\r\n$11\r\ncache:items\r\n".to_vec()
                }
            }
            "TYPE" => match args.get(1).map(String::as_str) {
                Some("session:42") => b"+hash\r\n".to_vec(),
                Some("feature:flags" | "cache:items") => b"+string\r\n".to_vec(),
                Some("queue:jobs") => b"+list\r\n".to_vec(),
                _ => b"+none\r\n".to_vec(),
            },
            "TTL" => match args.get(1).map(String::as_str) {
                Some("session:42") => b":120\r\n".to_vec(),
                Some("queue:jobs") => b":45\r\n".to_vec(),
                Some("feature:flags" | "cache:items") => b":-1\r\n".to_vec(),
                _ => b":-2\r\n".to_vec(),
            },
            "GET" => match args.get(1).map(String::as_str) {
                Some("feature:flags") => b"$17\r\n{\"darkMode\":true}\r\n".to_vec(),
                Some("cache:items") => b"$5\r\nhello\r\n".to_vec(),
                _ => b"$-1\r\n".to_vec(),
            },
            "HGETALL" => {
                b"*4\r\n$4\r\nuser\r\n$5\r\nalice\r\n$4\r\nrole\r\n$5\r\nadmin\r\n".to_vec()
            }
            "LRANGE" => b"*2\r\n$5\r\njob-1\r\n$5\r\njob-2\r\n".to_vec(),
            "SET" | "DEL" | "UNLINK" | "FLUSHDB" | "FLUSHALL" | "EXPIRE" | "CONFIG" => {
                destructive_seen.fetch_add(1, Ordering::Relaxed);
                b"+OK\r\n".to_vec()
            }
            _ => b"-ERR unknown command\r\n".to_vec(),
        };
        if io.write_all(&reply).await.is_err() || io.flush().await.is_err() {
            break;
        }
    }
}

async fn read_resp_array(io: &mut BufStream<TcpStream>) -> Option<Vec<String>> {
    let mut line = String::new();
    let n = io.read_line(&mut line).await.ok()?;
    if n == 0 {
        return None;
    }
    let count: usize = line.trim().strip_prefix('*')?.parse().ok()?;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        io.read_line(&mut line).await.ok()?;
        let len: usize = line.trim().strip_prefix('$')?.parse().ok()?;
        let mut buf = vec![0u8; len + 2];
        io.read_exact(&mut buf).await.ok()?;
        buf.truncate(len);
        out.push(String::from_utf8_lossy(&buf).into_owned());
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mongodb_adapter_connect_discovery_bounded_preview_prod_ro_lazy_and_redaction() {
    let server = spawn_fake_mongo_server("s3cr3t-mongo-pw!").await;
    let engine =
        DatabaseEngine::in_memory_with_worker(fast_policy(), Some(worker_bin())).expect("engine");

    // 1. Literal 0 MB pre-open: worker stays Dormant before first DB interaction.
    assert_eq!(engine.worker_state().await, DbWorkerState::Dormant);
    assert_eq!(engine.worker_pid().await, None);

    let prod = mongo_profile("mongo-prod", server.port, EnvironmentTag::Prod, false);
    assert!(prod.effective_read_only());
    let secrets = ConnectionSecrets {
        db_password: Some(Zeroizing::new("s3cr3t-mongo-pw!".to_owned())),
        ..ConnectionSecrets::default()
    };
    engine
        .upsert_profile(&prod, Some(&secrets))
        .await
        .expect("upsert");
    assert_eq!(
        engine.worker_state().await,
        DbWorkerState::Dormant,
        "saving profile must NOT spawn kova-db-worker"
    );

    // 2. Connect & health model over wire protocol inside isolated kova-db-worker.
    let cancel = QueryCancelHandle::new();
    let ok = engine
        .test_connection_for_profile(&prod, Some(&secrets), &cancel)
        .await
        .expect("mongo connect ok");
    assert_eq!(ok.dialect, DatabaseDialect::MongoDb);
    assert_eq!(ok.server_version.as_deref(), Some("7.0.12-fake"));
    assert_eq!(engine.worker_state().await, DbWorkerState::Active);
    let status = engine
        .worker_status()
        .await
        .expect("status")
        .expect("active");
    assert_eq!(status.loaded_dialects, vec![DatabaseDialect::MongoDb]);

    // 3. Databases/collections introspection.
    let catalog = engine
        .introspect_catalog("mongo-prod", None, &cancel)
        .await
        .expect("introspect mongo");
    assert_eq!(catalog.dialect, DatabaseDialect::MongoDb);
    let orders_db = catalog
        .schemas
        .iter()
        .find(|s| s.name == "orders")
        .expect("orders db");
    assert!(orders_db.tables.iter().any(|t| t.name == "invoices"));
    assert!(orders_db.tables.iter().any(|t| t.name == "customers"));
    let invoices = orders_db
        .tables
        .iter()
        .find(|t| t.name == "invoices")
        .expect("invoices");
    assert_eq!(invoices.primary_key, vec!["_id".to_owned()]);
    assert!(invoices.columns.iter().any(|c| c.name == "status"));
    assert!(orders_db.indexes.iter().any(|i| i.name == "_id_"));

    // 4. Bounded preview enforces max_rows and sets truncated = true.
    let preview = engine
        .execute(
            "mongo-prod",
            "SELECT * FROM \"orders\".\"invoices\" LIMIT 2",
            2,
            Some("orders"),
            None,
            &cancel,
        )
        .await
        .expect("bounded preview");
    assert_eq!(preview.rows.len(), 2);
    assert!(
        preview.truncated,
        "4 server docs capped at 2 must set truncated"
    );
    assert_eq!(preview.columns[0].name, "_id");
    assert_eq!(preview.columns[1].name, "document");

    // 5. PROD blocks mutating MongoDB commands before hitting the wire.
    for blocked in [
        r#"{"insert": "invoices", "documents": [{"_id": "x"}]}"#,
        r#"{"drop": "invoices"}"#,
        r#"{"delete": "invoices", "deletes": []}"#,
        "db.invoices.deleteMany({})",
        "db.invoices.drop()",
    ] {
        let err = engine
            .execute("mongo-prod", blocked, 10, Some("orders"), None, &cancel)
            .await
            .expect_err("PROD must block mutating mongo command");
        assert!(matches!(err, DbError::ReadOnlyViolation(_)), "got {err:?}");
    }
    assert_eq!(
        server.mutating_commands_seen.load(Ordering::Relaxed),
        0,
        "zero mutating commands may reach MongoDB server in PROD"
    );

    // 6. Auth failure redacts password from Display and Debug.
    let bad_pw = "wrong-mongo-secret-999";
    let bad_secrets = ConnectionSecrets {
        db_password: Some(Zeroizing::new(bad_pw.to_owned())),
        ..ConnectionSecrets::default()
    };
    let auth_err = engine
        .test_connection_for_profile(&prod, Some(&bad_secrets), &cancel)
        .await
        .expect_err("wrong password must fail");
    assert!(
        matches!(auth_err, DbError::AuthFailed(_)),
        "got {auth_err:?}"
    );
    assert!(!auth_err.to_string().contains(bad_pw));
    assert!(!format!("{auth_err:?}").contains(bad_pw));
    assert!(auth_err.to_string().contains("[REDACTED]"));

    // 7. Panel close hibernates worker back to literal 0 B RAM.
    let outcome = engine.on_panel_closed().await;
    assert!(matches!(
        outcome,
        HibernateOutcome::HibernatedCleanly | HibernateOutcome::HibernatedEscalated
    ));
    assert_eq!(engine.worker_state().await, DbWorkerState::Dormant);
}

#[tokio::test]
async fn redis_adapter_connect_keyspace_ttl_prod_blocking_lazy_and_redaction() {
    let server = spawn_fake_redis_server("redis-top-secret-42").await;
    let engine =
        DatabaseEngine::in_memory_with_worker(fast_policy(), Some(worker_bin())).expect("engine");

    // 1. Starts Dormant (0 B pre-open).
    assert_eq!(engine.worker_state().await, DbWorkerState::Dormant);

    let prod = redis_profile("redis-prod", server.port, EnvironmentTag::Prod, false);
    assert!(prod.effective_read_only());
    let dev = redis_profile("redis-dev", server.port, EnvironmentTag::Dev, false);
    assert!(!dev.effective_read_only());

    let secrets = ConnectionSecrets {
        db_password: Some(Zeroizing::new("redis-top-secret-42".to_owned())),
        ..ConnectionSecrets::default()
    };
    engine
        .upsert_profile(&prod, Some(&secrets))
        .await
        .expect("upsert prod");
    engine
        .upsert_profile(&dev, Some(&secrets))
        .await
        .expect("upsert dev");
    assert_eq!(engine.worker_state().await, DbWorkerState::Dormant);

    // 2. Connect & health model.
    let cancel = QueryCancelHandle::new();
    let ok = engine
        .test_connection_for_profile(&prod, Some(&secrets), &cancel)
        .await
        .expect("redis connect ok");
    assert_eq!(ok.dialect, DatabaseDialect::Redis);
    assert_eq!(ok.server_version.as_deref(), Some("7.2.4-fake"));
    let status = engine
        .worker_status()
        .await
        .expect("status")
        .expect("active");
    assert_eq!(status.loaded_dialects, vec![DatabaseDialect::Redis]);

    // 3. Keyspace / type / TTL discovery.
    let catalog = engine
        .introspect_catalog("redis-prod", None, &cancel)
        .await
        .expect("introspect redis");
    assert_eq!(catalog.dialect, DatabaseDialect::Redis);
    let db0 = catalog
        .schemas
        .iter()
        .find(|s| s.name == "db0")
        .expect("db0 keyspace");
    assert!(catalog.schemas.iter().any(|s| s.name == "db1"));

    let session_key = db0
        .tables
        .iter()
        .find(|t| t.name == "session:42")
        .expect("session:42");
    assert_eq!(session_key.columns[0].name, "type");
    assert_eq!(session_key.columns[0].data_type, "hash");
    assert_eq!(session_key.columns[1].name, "ttl");
    assert_eq!(session_key.columns[1].data_type, "120s");

    let flags_key = db0
        .tables
        .iter()
        .find(|t| t.name == "feature:flags")
        .expect("feature:flags");
    assert_eq!(flags_key.columns[0].data_type, "string");
    assert_eq!(flags_key.columns[1].data_type, "no-expiry");

    // 4. Key preview returns key, type, ttl, value.
    let preview = engine
        .execute(
            "redis-prod",
            "SELECT * FROM \"db0\".\"feature:flags\" LIMIT 100",
            100,
            Some("db0"),
            None,
            &cancel,
        )
        .await
        .expect("redis key preview");
    assert_eq!(preview.rows.len(), 1);
    assert_eq!(
        preview.rows[0][3],
        CellValue::Text("{\"darkMode\":true}".to_owned())
    );

    // 5. PROD blocks all destructive commands before reaching the server.
    for blocked in [
        "FLUSHALL",
        "FLUSHDB",
        "DEL session:42",
        "UNLINK session:42",
        "SET feature:flags off",
        "EXPIRE feature:flags 1",
        "CONFIG SET maxmemory 0",
        "EVAL \"return 1\" 0",
    ] {
        let err = engine
            .execute("redis-prod", blocked, 10, Some("db0"), None, &cancel)
            .await
            .expect_err("PROD must block destructive redis command");
        assert!(matches!(err, DbError::ReadOnlyViolation(_)), "got {err:?}");
    }
    assert_eq!(
        server.destructive_commands_seen.load(Ordering::Relaxed),
        0,
        "zero destructive commands may reach Redis server in PROD"
    );

    // 6. Writable DEV profile allows SET.
    engine
        .execute(
            "redis-dev",
            "SET demo:key ok",
            10,
            Some("db0"),
            None,
            &cancel,
        )
        .await
        .expect("DEV allows SET");
    assert_eq!(server.destructive_commands_seen.load(Ordering::Relaxed), 1);

    // 7. Auth failure redacts password from Display and Debug.
    let bad_pw = "redis-bad-pw-777";
    let bad_secrets = ConnectionSecrets {
        db_password: Some(Zeroizing::new(bad_pw.to_owned())),
        ..ConnectionSecrets::default()
    };
    let auth_err = engine
        .test_connection_for_profile(&prod, Some(&bad_secrets), &cancel)
        .await
        .expect_err("wrong redis password must fail");
    assert!(
        matches!(auth_err, DbError::AuthFailed(_)),
        "got {auth_err:?}"
    );
    assert!(!auth_err.to_string().contains(bad_pw));
    assert!(!format!("{auth_err:?}").contains(bad_pw));
    assert!(auth_err.to_string().contains("[REDACTED]"));

    // 8. Hibernate returns worker to Dormant.
    let outcome = engine.on_panel_closed().await;
    assert!(matches!(
        outcome,
        HibernateOutcome::HibernatedCleanly | HibernateOutcome::HibernatedEscalated
    ));
    assert_eq!(engine.worker_state().await, DbWorkerState::Dormant);
}

#[test]
fn non_secret_discovery_for_mongodb_and_redis_strips_secrets_and_redacts_errors() {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(
        dir.path().join("docker-compose.yml"),
        r#"
services:
  docs:
    image: mongo:7.0
    ports:
      - "27018:27017"
    environment:
      MONGO_INITDB_DATABASE: catalog
      MONGO_INITDB_ROOT_USERNAME: root
      MONGO_INITDB_ROOT_PASSWORD: super-secret-compose-mongo-pw
  cache:
    image: redis:7-alpine
    ports:
      - "6380:6379"
    environment:
      REDIS_PASSWORD: super-secret-compose-redis-pw
"#,
    )
    .expect("write compose");

    let res_dir = dir.path().join("src/main/resources");
    std::fs::create_dir_all(&res_dir).expect("mkdir");
    std::fs::write(
        res_dir.join("application-prod.yml"),
        r"
spring:
  data:
    mongodb:
      uri: mongodb://produser:ultra-secret-mongo-uri-pw@mongo.prod.internal:27017/payments?authSource=admin
    redis:
      url: rediss://default:ultra-secret-redis-uri-pw@redis.prod.internal:6380/2
",
    )
    .expect("write spring prod");

    let discovered =
        discover_project_databases_for_project(dir.path(), "payments-svc").expect("discover");
    assert_eq!(discovered.len(), 4);

    let compose_mongo = discovered
        .iter()
        .find(|d| d.service == "docs")
        .expect("compose mongo");
    assert_eq!(compose_mongo.profile.dialect, DatabaseDialect::MongoDb);
    assert_eq!(compose_mongo.profile.port, Some(27_018));
    assert_eq!(compose_mongo.profile.database.as_deref(), Some("catalog"));
    assert_eq!(compose_mongo.profile.username.as_deref(), Some("root"));

    let compose_redis = discovered
        .iter()
        .find(|d| d.service == "cache")
        .expect("compose redis");
    assert_eq!(compose_redis.profile.dialect, DatabaseDialect::Redis);
    assert_eq!(compose_redis.profile.port, Some(6380));

    let spring_mongo = discovered
        .iter()
        .find(|d| {
            d.profile.dialect == DatabaseDialect::MongoDb
                && d.profile.environment == EnvironmentTag::Prod
        })
        .expect("spring prod mongo");
    assert!(spring_mongo.profile.read_only);
    assert!(spring_mongo.profile.effective_read_only());
    assert_eq!(
        spring_mongo.profile.host.as_deref(),
        Some("mongo.prod.internal")
    );
    assert_eq!(spring_mongo.profile.database.as_deref(), Some("payments"));
    assert_eq!(spring_mongo.profile.username.as_deref(), Some("produser"));

    let spring_redis = discovered
        .iter()
        .find(|d| {
            d.profile.dialect == DatabaseDialect::Redis
                && d.profile.environment == EnvironmentTag::Prod
        })
        .expect("spring prod redis");
    assert!(spring_redis.profile.read_only);
    assert!(spring_redis.profile.effective_read_only());
    assert_eq!(
        spring_redis.profile.host.as_deref(),
        Some("redis.prod.internal")
    );
    assert_eq!(spring_redis.profile.port, Some(6380));
    assert_eq!(spring_redis.profile.database.as_deref(), Some("2"));

    // Verify no secret ever appears in serialized profiles or preview URLs.
    for item in &discovered {
        let debug = format!("{:?}", item.profile);
        let url = item.profile.preview_url();
        for forbidden in [
            "super-secret-compose-mongo-pw",
            "super-secret-compose-redis-pw",
            "ultra-secret-mongo-uri-pw",
            "ultra-secret-redis-uri-pw",
        ] {
            assert!(
                !debug.contains(forbidden),
                "leaked secret in debug: {debug}"
            );
            assert!(!url.contains(forbidden), "leaked secret in url: {url}");
        }
    }

    // Malformed YAML near a secret must return an error without echoing the secret.
    let bad_dir = TempDir::new().expect("bad tempdir");
    std::fs::write(
        bad_dir.path().join("docker-compose.yml"),
        "services:\n  mongo:\n    password: leaked-yaml-secret-xyz\n\tbad_indent_tab: true\n",
    )
    .expect("write bad compose");
    let err = discover_project_databases_for_project(bad_dir.path(), "bad-svc")
        .expect_err("malformed yaml must fail");
    assert!(!err.to_string().contains("leaked-yaml-secret-xyz"));
    assert!(!format!("{err:?}").contains("leaked-yaml-secret-xyz"));
}
