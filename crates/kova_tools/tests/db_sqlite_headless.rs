//! Headless integration tests for `kova_tools::db` backed by `SQLite` (`KOVA-066`).
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "integration tests assert invariants directly across multi-step scenarios"
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kova_config::{
    ConnectionProfile, DatabaseDialect, EnvironmentTag, KovaPaths, PasswordStorage, PoolConfig,
    SshTunnelConfig, SslConfig,
};
use kova_tools::db::{
    CellValue, ConnectionSecrets, DatabaseEngine, DbError, DbObjectKind, InMemorySecretStore,
    ParameterizedStatement, QueryCancelHandle, TransactionMode, generate_ddl_from_catalog,
};
use tempfile::TempDir;
use zeroize::Zeroizing;

fn sqlite_profile(id: &str, path: PathBuf, read_only: bool) -> ConnectionProfile {
    ConnectionProfile {
        id: id.to_owned(),
        name: format!("SQLite {id}"),
        dialect: DatabaseDialect::Sqlite,
        environment: EnvironmentTag::Dev,
        read_only,
        host: None,
        port: None,
        database: None,
        username: None,
        file_path: Some(path),
        ssl: SslConfig::default(),
        ssh: SshTunnelConfig::default(),
        password_storage: PasswordStorage::SessionOnly,
        pool: PoolConfig {
            max_connections: 4,
            connect_timeout_secs: 5,
            idle_timeout_secs: 60,
            query_timeout_secs: 10,
        },
    }
}

#[tokio::test]
async fn sqlite_memory_test_connection_execute_introspect_and_ddl() {
    let engine = DatabaseEngine::in_memory();
    let profile = sqlite_profile("mem-db", PathBuf::from(":memory:"), false);
    let cancel = QueryCancelHandle::new();

    let test_ok = engine
        .test_connection_for_profile(&profile, None, &cancel)
        .await
        .expect("test_connection must succeed on :memory:");
    assert_eq!(test_ok.dialect, DatabaseDialect::Sqlite);
    assert!(test_ok.server_version.is_some());

    engine
        .upsert_profile(&profile, None)
        .await
        .expect("upsert profile");

    let ddl_script = r"
        CREATE TABLE users (
            id INTEGER PRIMARY KEY,
            email TEXT NOT NULL DEFAULT 'anon@example.com',
            active INTEGER NOT NULL,
            score REAL,
            avatar BLOB
        );
        CREATE TABLE orders (
            id INTEGER PRIMARY KEY,
            user_id INTEGER NOT NULL,
            note TEXT,
            FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
        );
        CREATE UNIQUE INDEX idx_users_email ON users (email);
        CREATE VIEW active_users AS SELECT id, email FROM users WHERE active = 1;
    ";

    engine
        .execute("mem-db", ddl_script, 100, None, None, &cancel)
        .await
        .expect("create schema objects");

    engine
        .execute_params(
            "mem-db",
            &ParameterizedStatement {
                sql: "INSERT INTO users (id, email, active, score, avatar) VALUES (?, ?, ?, ?, ?)"
                    .to_owned(),
                params: vec![
                    CellValue::I64(1),
                    CellValue::Text("alice@kova.dev".to_owned()),
                    CellValue::Bool(true),
                    CellValue::F64(98.5),
                    CellValue::Bytes(vec![0xCA, 0xFE]),
                ],
            },
            10,
            None,
            None,
            &cancel,
        )
        .await
        .expect("insert alice");

    engine
        .execute_params(
            "mem-db",
            &ParameterizedStatement {
                sql: "INSERT INTO users (id, email, active, score, avatar) VALUES (?, ?, ?, ?, ?)"
                    .to_owned(),
                params: vec![
                    CellValue::I64(2),
                    CellValue::Text("bob@kova.dev".to_owned()),
                    CellValue::Bool(false),
                    CellValue::Null,
                    CellValue::Null,
                ],
            },
            10,
            None,
            None,
            &cancel,
        )
        .await
        .expect("insert bob");

    // Verify truncation at max_rows = 1.
    let truncated_res = engine
        .execute(
            "mem-db",
            "SELECT id, email, active, score, avatar FROM users ORDER BY id",
            1,
            None,
            None,
            &cancel,
        )
        .await
        .expect("query users truncated");
    assert!(truncated_res.truncated);
    assert_eq!(truncated_res.rows.len(), 1);
    assert_eq!(truncated_res.rows[0][0], CellValue::I64(1));
    assert_eq!(
        truncated_res.rows[0][1],
        CellValue::Text("alice@kova.dev".to_owned())
    );
    assert_eq!(truncated_res.rows[0][3], CellValue::F64(98.5));
    assert_eq!(truncated_res.rows[0][4], CellValue::Bytes(vec![0xCA, 0xFE]));
    assert_eq!(truncated_res.rows[0][4].to_export_string(), "0xcafe");

    // Introspect full catalog.
    let schemas = engine
        .list_schemas("mem-db", None, &cancel)
        .await
        .expect("list schemas");
    assert!(schemas.contains(&"main".to_owned()));

    let catalog = engine
        .introspect_catalog("mem-db", None, &cancel)
        .await
        .expect("introspect catalog");
    assert_eq!(catalog.dialect, DatabaseDialect::Sqlite);

    let main_schema = catalog
        .schemas
        .iter()
        .find(|s| s.name == "main")
        .expect("main schema");

    let orders_tbl = main_schema
        .tables
        .iter()
        .find(|t| t.name == "orders")
        .expect("orders table");
    assert_eq!(orders_tbl.primary_key, vec!["id"]);
    assert_eq!(orders_tbl.foreign_keys.len(), 1);
    assert_eq!(orders_tbl.foreign_keys[0].target_table, "users");
    assert_eq!(
        orders_tbl.foreign_keys[0].on_delete.as_deref(),
        Some("CASCADE")
    );
    let fk_col = orders_tbl
        .columns
        .iter()
        .find(|c| c.name == "user_id")
        .expect("user_id column");
    assert!(fk_col.foreign_key.is_some());

    assert!(main_schema.views.iter().any(|v| v.name == "active_users"));
    assert!(
        main_schema
            .indexes
            .iter()
            .any(|i| i.name == "idx_users_email" && i.is_unique)
    );

    // Enrich result columns from catalog for KOVA-069 Editability detection.
    let mut full_res = engine
        .execute(
            "mem-db",
            "SELECT id, email, active, score, avatar FROM users ORDER BY id",
            100,
            None,
            None,
            &cancel,
        )
        .await
        .expect("full query");
    assert!(!full_res.truncated);
    assert_eq!(full_res.rows.len(), 2);
    full_res.enrich_from_catalog(Some("main"), Some("users"), &catalog);
    assert!(full_res.columns[0].is_primary_key);
    assert!(!full_res.columns[1].is_primary_key);
    assert_eq!(full_res.columns[0].table_name.as_deref(), Some("users"));

    // Generate DDL for table, view, and index.
    let orders_ddl = generate_ddl_from_catalog(&catalog, "main", DbObjectKind::Table, "orders")
        .expect("generate orders DDL");
    assert!(orders_ddl.contains("CREATE TABLE \"orders\""));
    assert!(
        orders_ddl
            .contains("FOREIGN KEY (\"user_id\") REFERENCES \"users\" (\"id\") ON DELETE CASCADE")
    );

    let view_ddl = engine
        .generate_object_ddl(
            "mem-db",
            "main",
            DbObjectKind::View,
            "active_users",
            None,
            &cancel,
        )
        .await
        .expect("generate view DDL");
    assert!(view_ddl.contains("CREATE VIEW active_users"));

    let idx_ddl = engine
        .generate_object_ddl(
            "mem-db",
            "main",
            DbObjectKind::Index,
            "idx_users_email",
            None,
            &cancel,
        )
        .await
        .expect("generate index DDL");
    assert!(idx_ddl.contains("CREATE UNIQUE INDEX \"idx_users_email\" ON \"users\" (\"email\")"));
}

#[tokio::test]
async fn sqlite_file_transactions_rollback_commit_and_read_only_enforcement() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("app.sqlite3");
    let paths = KovaPaths::from_roots(
        dir.path().join("cfg"),
        dir.path().join("data"),
        dir.path().join("cache"),
    )
    .expect("kova paths");

    let secret_store = Arc::new(InMemorySecretStore::new());
    let engine = DatabaseEngine::with_secret_store(paths.databases_file(), secret_store)
        .expect("engine from path");

    let mut writable_profile = sqlite_profile("file-rw", db_path.clone(), false);
    writable_profile.password_storage = PasswordStorage::Keychain;
    let dummy_secrets = ConnectionSecrets {
        db_password: Some(Zeroizing::new("unused-for-sqlite".to_owned())),
        ..ConnectionSecrets::default()
    };
    engine
        .upsert_profile(&writable_profile, Some(&dummy_secrets))
        .await
        .expect("persist rw profile");
    assert!(paths.databases_file().exists());

    let cancel = QueryCancelHandle::new();
    engine
        .execute(
            "file-rw",
            "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL);",
            100,
            None,
            None,
            &cancel,
        )
        .await
        .expect("create table");

    // Manual transaction: rollback discards writes.
    let mut session = engine
        .open_session("file-rw", TransactionMode::Manual, None, None, &cancel)
        .await
        .expect("open manual session");
    session
        .execute(
            "INSERT INTO items (id, label) VALUES (1, 'temp')",
            10,
            &cancel,
        )
        .await
        .expect("insert in tx");
    assert!(session.in_transaction());
    session.rollback().await.expect("rollback");
    assert!(!session.in_transaction());

    let after_rb = session
        .execute("SELECT COUNT(*) FROM items", 10, &cancel)
        .await
        .expect("count after rollback");
    assert_eq!(after_rb.rows[0][0], CellValue::I64(0));
    session.rollback().await.expect("rollback auto-begun tx");

    // Manual transaction: commit persists writes.
    session
        .execute(
            "INSERT INTO items (id, label) VALUES (1, 'kept')",
            10,
            &cancel,
        )
        .await
        .expect("insert kept");
    session.commit(&cancel).await.expect("commit");
    session.close().await;

    // Atomic batch in Auto mode rolls back completely on failure.
    let mut auto_session = engine
        .open_session("file-rw", TransactionMode::Auto, None, None, &cancel)
        .await
        .expect("open auto session");
    let bad_batch = vec![
        ParameterizedStatement {
            sql: "INSERT INTO items (id, label) VALUES (?, ?)".to_owned(),
            params: vec![CellValue::I64(2), CellValue::Text("second".to_owned())],
        },
        ParameterizedStatement {
            // Duplicate PK 1 triggers constraint failure and rolls back id=2 as well.
            sql: "INSERT INTO items (id, label) VALUES (?, ?)".to_owned(),
            params: vec![CellValue::I64(1), CellValue::Text("dup".to_owned())],
        },
    ];
    let batch_err = auto_session
        .execute_batch_in_transaction(&bad_batch, &cancel)
        .await
        .expect_err("duplicate PK must fail batch");
    assert!(matches!(batch_err, DbError::QueryFailed { .. }));

    let count_after_failed_batch = auto_session
        .execute("SELECT COUNT(*) FROM items", 10, &cancel)
        .await
        .expect("count after failed batch");
    assert_eq!(count_after_failed_batch.rows[0][0], CellValue::I64(1));
    auto_session.close().await;

    // Read-only profile allows SELECT and blocks mutating statements.
    let readonly_profile = sqlite_profile("file-ro", db_path, true);
    engine
        .upsert_profile(&readonly_profile, None)
        .await
        .expect("upsert ro profile");

    let ro_rows = engine
        .execute(
            "file-ro",
            "SELECT label FROM items WHERE id = 1",
            10,
            None,
            None,
            &cancel,
        )
        .await
        .expect("read-only SELECT succeeds");
    assert_eq!(ro_rows.rows[0][0], CellValue::Text("kept".to_owned()));

    for forbidden in [
        "INSERT INTO items (id, label) VALUES (9, 'bad')",
        "SELECT 1; DELETE FROM items;",
        "PRAGMA journal_mode = WAL",
    ] {
        let err = engine
            .execute("file-ro", forbidden, 10, None, None, &cancel)
            .await
            .expect_err("read-only profile must block mutations");
        assert!(
            matches!(err, DbError::ReadOnlyViolation(_)),
            "expected ReadOnlyViolation for `{forbidden}`, got {err:?}"
        );
    }

    // Pool lifecycle checks.
    engine.evict_idle().await;
    assert!(engine.remove_profile("file-ro").await.expect("remove ro"));
    engine.shutdown().await;
    assert_eq!(engine.pool_manager().active_pool_count().await, 0);
}

#[tokio::test]
async fn sqlite_query_cancel_handle_interrupts_running_query() {
    let engine = DatabaseEngine::in_memory();
    let profile = sqlite_profile("cancel-db", PathBuf::from(":memory:"), false);
    engine
        .upsert_profile(&profile, None)
        .await
        .expect("upsert profile");

    // Pre-cancelled handle aborts immediately.
    let pre_cancel = QueryCancelHandle::new();
    pre_cancel.cancel();
    let err = engine
        .execute("cancel-db", "SELECT 1", 10, None, None, &pre_cancel)
        .await
        .expect_err("pre-cancelled query must fail");
    assert!(matches!(err, DbError::Cancelled));

    // In-flight cancellation interrupts sqlite3 via InterruptHandle.
    let live_cancel = QueryCancelHandle::new();
    let killer = live_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        killer.cancel();
    });

    let heavy_sql = "\
        WITH RECURSIVE cnt(x) AS ( \
            SELECT 1 \
            UNION ALL \
            SELECT x + 1 FROM cnt WHERE x < 50000000 \
        ) \
        SELECT SUM(x) FROM cnt";

    let res = engine
        .execute("cancel-db", heavy_sql, 10, None, None, &live_cancel)
        .await
        .expect_err("heavy recursive query must be interrupted");
    assert!(
        matches!(res, DbError::Cancelled),
        "expected DbError::Cancelled, got {res:?}"
    );
}
