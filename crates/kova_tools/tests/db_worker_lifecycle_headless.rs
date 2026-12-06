//! Headless integration tests for isolated `kova-db-worker` lazy loading, lifecycle,
//! active-transaction protection, post-hibernate RAM reclamation, and error matrix (`KOVA-111`).
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "integration tests assert worker lifecycle and OS process invariants directly"
)]

use std::path::{Path, PathBuf};
use std::process::Command;

use kova_config::{
    ConnectionProfile, ConnectionScope, DatabaseDialect, DbDriverLifecyclePolicy, EnvironmentTag,
    PasswordStorage, PoolConfig, SshTunnelConfig, SslConfig,
};
use kova_tools::db::{
    DatabaseEngine, DbError, DbWorkerState, HibernateOutcome, MemoryBudgetCheck, ProbeConfig,
    ProbePhase, QueryCancelHandle, TransactionMode, WORKER_PROTOCOL_VERSION,
    discover_project_databases_for_project, run_probe,
};
use tempfile::TempDir;

fn worker_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_kova-db-worker"))
}

fn sqlite_profile(id: &str, path: PathBuf) -> ConnectionProfile {
    ConnectionProfile {
        id: id.to_owned(),
        name: format!("SQLite {id}"),
        dialect: DatabaseDialect::Sqlite,
        scope: ConnectionScope::Global,
        environment: EnvironmentTag::Dev,
        read_only: false,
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

fn probe_helpers_for_pid(target_pid: u32, phase: ProbePhase) -> Option<u64> {
    let mut cfg = ProbeConfig::new(phase);
    cfg.binary_path = None;
    cfg.pid = None;
    cfg.inspect_process_maps = false;
    let report = run_probe(&cfg).expect("probe helper processes");
    report
        .helper_processes
        .into_iter()
        .find(|p| p.pid == target_pid)
        .map(|p| p.rss_bytes)
}

#[cfg(unix)]
fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let path = dir.join(name);
    std::fs::write(&path, body).expect("write script");
    let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).expect("chmod +x");
    path
}

#[tokio::test]
async fn pre_open_dormant_and_non_secret_ops_never_spawn_worker() {
    let engine = DatabaseEngine::in_memory_with_worker(
        DbDriverLifecyclePolicy::default(),
        Some(worker_bin()),
    )
    .expect("create engine");

    assert_eq!(engine.worker_state().await, DbWorkerState::Dormant);
    assert_eq!(engine.worker_pid().await, None);
    assert_eq!(engine.worker_status().await.expect("status"), None);
    assert_eq!(engine.pool_manager().active_pool_count().await, 0);
    assert_eq!(
        engine
            .check_worker_memory_budget()
            .await
            .expect("budget check"),
        MemoryBudgetCheck::Dormant
    );

    let tmp = TempDir::new().expect("tempdir");
    let profile = sqlite_profile("p1", tmp.path().join("app.db"));
    engine
        .upsert_profile(&profile, None)
        .await
        .expect("upsert profile");
    assert_eq!(engine.profiles().await.len(), 1);
    assert_eq!(engine.profiles_for_project(Some("proj-a")).await.len(), 1);
    let _discovered = discover_project_databases_for_project(tmp.path(), "proj-a");
    engine.evict_idle().await;
    engine.invalidate_profile("p1").await;

    // Still strictly Dormant — 0 helper processes spawned.
    assert_eq!(engine.worker_state().await, DbWorkerState::Dormant);
    assert_eq!(engine.worker_pid().await, None);
    assert_eq!(
        engine.on_panel_closed().await,
        HibernateOutcome::AlreadyDormant
    );
}

#[tokio::test]
async fn lazy_spawn_reuse_active_tx_protection_and_post_hibernate_reclamation() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("lifecycle.db");
    let profile = sqlite_profile("lc-db", db_path);

    let engine = DatabaseEngine::in_memory_with_worker(
        DbDriverLifecyclePolicy::default(),
        Some(worker_bin()),
    )
    .expect("create engine");
    engine
        .upsert_profile(&profile, None)
        .await
        .expect("upsert profile");

    let cancel = QueryCancelHandle::new();

    // 1. First query lazily spawns `kova-db-worker`.
    engine
        .execute(
            "lc-db",
            "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL);",
            10,
            None,
            None,
            &cancel,
        )
        .await
        .expect("create table");

    assert_eq!(engine.worker_state().await, DbWorkerState::Active);
    let pid1 = engine.worker_pid().await.expect("active worker PID");

    let status = engine
        .worker_status()
        .await
        .expect("status")
        .expect("worker running");
    assert_eq!(status.pid, pid1);
    assert_eq!(status.active_pool_count, 1);
    assert_eq!(status.loaded_dialects, vec![DatabaseDialect::Sqlite]);

    // OS memory probe sees the live helper process with non-zero RSS.
    let active_rss = probe_helpers_for_pid(pid1, ProbePhase::ActiveDatabasePanel)
        .expect("active worker must be visible to OS probe");
    assert!(active_rss > 0, "active worker RSS should be > 0");
    assert!(matches!(
        engine
            .check_worker_memory_budget()
            .await
            .expect("budget check"),
        MemoryBudgetCheck::WithinBudget { rss_bytes, .. } if rss_bytes > 0
    ));

    // 2. Subsequent queries reuse the exact same worker PID.
    engine
        .execute(
            "lc-db",
            "INSERT INTO items (id, label) VALUES (1, 'first');",
            10,
            None,
            None,
            &cancel,
        )
        .await
        .expect("insert");
    assert_eq!(engine.worker_pid().await, Some(pid1));

    // 3. Active manual transaction defers panel-close hibernation.
    let mut session = engine
        .open_session("lc-db", TransactionMode::Manual, None, None, &cancel)
        .await
        .expect("open manual session");
    session
        .execute(
            "INSERT INTO items (id, label) VALUES (2, 'uncommitted');",
            10,
            &cancel,
        )
        .await
        .expect("insert in tx");
    assert!(session.in_transaction());

    assert_eq!(
        engine.on_panel_closed().await,
        HibernateOutcome::DeferredActiveTransaction {
            active_transactions: 1
        }
    );
    assert_eq!(engine.worker_state().await, DbWorkerState::Active);
    assert_eq!(engine.worker_pid().await, Some(pid1));

    session.commit(&cancel).await.expect("commit");
    session.close().await;

    // 4. Panel close now hibernates cleanly and OS reclaims 100% of worker RAM.
    assert_eq!(
        engine.on_panel_closed().await,
        HibernateOutcome::HibernatedCleanly
    );
    assert_eq!(engine.worker_state().await, DbWorkerState::Dormant);
    assert_eq!(engine.worker_pid().await, None);
    assert_eq!(
        probe_helpers_for_pid(pid1, ProbePhase::PostHibernate),
        None,
        "reaped worker PID {pid1} must no longer exist after hibernate"
    );
}

#[tokio::test]
async fn force_hibernate_reaps_worker_even_with_open_manual_transaction() {
    let tmp = TempDir::new().expect("tempdir");
    let profile = sqlite_profile("force-db", tmp.path().join("force.db"));
    let engine = DatabaseEngine::in_memory_with_worker(
        DbDriverLifecyclePolicy::default(),
        Some(worker_bin()),
    )
    .expect("create engine");
    engine
        .upsert_profile(&profile, None)
        .await
        .expect("upsert profile");

    let cancel = QueryCancelHandle::new();
    engine
        .execute(
            "force-db",
            "CREATE TABLE t (id INTEGER);",
            10,
            None,
            None,
            &cancel,
        )
        .await
        .expect("create table");

    let mut session = engine
        .open_session("force-db", TransactionMode::Manual, None, None, &cancel)
        .await
        .expect("open session");
    session
        .execute("INSERT INTO t VALUES (1);", 10, &cancel)
        .await
        .expect("insert");
    let pid = engine.worker_pid().await.expect("worker pid");

    assert_eq!(
        engine.force_hibernate().await,
        HibernateOutcome::HibernatedCleanly
    );
    assert_eq!(engine.worker_state().await, DbWorkerState::Dormant);
    assert_eq!(engine.worker_pid().await, None);
    assert_eq!(probe_helpers_for_pid(pid, ProbePhase::PostHibernate), None);
    drop(session);
}

#[tokio::test]
async fn error_matrix_missing_binary_never_falls_back_to_in_process() {
    let tmp = TempDir::new().expect("tempdir");
    let missing = tmp.path().join("does-not-exist-kova-db-worker");
    let engine =
        DatabaseEngine::in_memory_with_worker(DbDriverLifecyclePolicy::default(), Some(missing))
            .expect("create engine");
    let profile = sqlite_profile("m-db", PathBuf::from(":memory:"));
    engine
        .upsert_profile(&profile, None)
        .await
        .expect("upsert profile");

    let cancel = QueryCancelHandle::new();
    let err = engine
        .execute("m-db", "SELECT 1", 10, None, None, &cancel)
        .await
        .expect_err("missing worker must fail without in-process fallback");
    assert!(
        matches!(err, DbError::WorkerUnavailable(_)),
        "expected WorkerUnavailable, got {err:?}"
    );
    assert_eq!(engine.worker_state().await, DbWorkerState::Unavailable);
}

#[cfg(unix)]
#[tokio::test]
async fn error_matrix_startup_timeout_incompatible_protocol_crash_and_hung_shutdown() {
    let tmp = TempDir::new().expect("tempdir");
    let profile = sqlite_profile("err-db", tmp.path().join("err.db"));
    let cancel = QueryCancelHandle::new();

    // 1. Startup timeout
    let hanging_script =
        write_executable_script(tmp.path(), "hang-worker.sh", "#!/bin/sh\nsleep 30\n");
    let fast_policy = DbDriverLifecyclePolicy {
        startup_timeout_ms: 500,
        ..DbDriverLifecyclePolicy::default()
    };
    let engine_timeout =
        DatabaseEngine::in_memory_with_worker(fast_policy.clone(), Some(hanging_script))
            .expect("engine");
    engine_timeout
        .upsert_profile(&profile, None)
        .await
        .expect("upsert");
    let err = engine_timeout
        .execute("err-db", "SELECT 1", 10, None, None, &cancel)
        .await
        .expect_err("hanging worker must time out");
    assert!(
        matches!(err, DbError::StartupTimeout(_)),
        "expected StartupTimeout, got {err:?}"
    );
    assert_eq!(engine_timeout.worker_state().await, DbWorkerState::Dormant);

    // 2. Incompatible protocol version
    let bad_proto_script = write_executable_script(
        tmp.path(),
        "bad-proto-worker.sh",
        r#"#!/usr/bin/env python3
import json, struct, sys
hdr = sys.stdin.buffer.read(4)
if len(hdr) == 4:
    n = struct.unpack(">I", hdr)[0]
    req = json.loads(sys.stdin.buffer.read(n))
    reply = {
        "request_id": req["request_id"],
        "result": {"Ok": {"kind": "hello", "protocol_version": 999, "pid": 1, "supported_dialects": []}}
    }
    raw = json.dumps(reply).encode("utf-8")
    sys.stdout.buffer.write(struct.pack(">I", len(raw)) + raw)
    sys.stdout.buffer.flush()
"#,
    );
    let engine_proto =
        DatabaseEngine::in_memory_with_worker(fast_policy.clone(), Some(bad_proto_script))
            .expect("engine");
    engine_proto
        .upsert_profile(&profile, None)
        .await
        .expect("upsert");
    let err = engine_proto
        .execute("err-db", "SELECT 1", 10, None, None, &cancel)
        .await
        .expect_err("mismatched protocol must fail");
    assert_eq!(
        err,
        DbError::IncompatibleWorker {
            expected: WORKER_PROTOCOL_VERSION,
            actual: 999
        }
    );
    assert_eq!(
        engine_proto.worker_state().await,
        DbWorkerState::Unavailable
    );

    // 3. Worker crash recovery (kill -9 -> WorkerCrashed -> Dormant -> clean reconnect)
    let engine_crash = DatabaseEngine::in_memory_with_worker(
        DbDriverLifecyclePolicy::default(),
        Some(worker_bin()),
    )
    .expect("engine");
    engine_crash
        .upsert_profile(&profile, None)
        .await
        .expect("upsert");
    engine_crash
        .execute("err-db", "SELECT 1", 10, None, None, &cancel)
        .await
        .expect("initial query");
    let pid1 = engine_crash.worker_pid().await.expect("pid1");

    let kill_status = Command::new("kill")
        .args(["-9", &pid1.to_string()])
        .status()
        .expect("kill -9");
    assert!(kill_status.success());

    // Wait briefly for reader task to observe EOF.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(engine_crash.worker_state().await, DbWorkerState::Dormant);

    // Next query transparently spawns a fresh worker and succeeds!
    let res = engine_crash
        .execute("err-db", "SELECT 42 AS answer", 10, None, None, &cancel)
        .await
        .expect("reconnect after crash");
    assert_eq!(res.rows.len(), 1);
    let pid2 = engine_crash.worker_pid().await.expect("pid2");
    assert_ne!(pid1, pid2);
    engine_crash.shutdown().await;

    // 4. Hung shutdown escalation (ignores Shutdown & SIGTERM -> escalated SIGKILL + reap)
    let hung_shutdown_script = write_executable_script(
        tmp.path(),
        "hung-shutdown-worker.sh",
        r#"#!/usr/bin/env python3
import json, signal, struct, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
while True:
    hdr = sys.stdin.buffer.read(4)
    if len(hdr) < 4:
        time.sleep(30)
    n = struct.unpack(">I", hdr)[0]
    req = json.loads(sys.stdin.buffer.read(n))
    op = req["payload"]["op"]
    if op == "hello":
        reply = {
            "request_id": req["request_id"],
            "result": {"Ok": {"kind": "hello", "protocol_version": 1, "pid": 1, "supported_dialects": ["sqlite"]}}
        }
        raw = json.dumps(reply).encode("utf-8")
        sys.stdout.buffer.write(struct.pack(">I", len(raw)) + raw)
        sys.stdout.buffer.flush()
    elif op == "status":
        reply = {
            "request_id": req["request_id"],
            "result": {"Ok": {"kind": "status", "pid": 1, "active_pool_count": 0, "active_session_count": 0, "active_transaction_count": 0, "loaded_dialects": []}}
        }
        raw = json.dumps(reply).encode("utf-8")
        sys.stdout.buffer.write(struct.pack(">I", len(raw)) + raw)
        sys.stdout.buffer.flush()
    elif op == "shutdown":
        time.sleep(30)
"#,
    );
    let hung_policy = DbDriverLifecyclePolicy {
        shutdown_grace_ms: 200,
        ..DbDriverLifecyclePolicy::default()
    };
    let engine_hung =
        DatabaseEngine::in_memory_with_worker(hung_policy, Some(hung_shutdown_script))
            .expect("engine");
    drop(
        engine_hung
            .worker_supervisor()
            .request(kova_tools::db::worker::WorkerRequest::Status, &cancel)
            .await
            .expect("status via fake worker"),
    );
    assert_eq!(
        engine_hung.force_hibernate().await,
        HibernateOutcome::HibernatedEscalated
    );
    assert_eq!(engine_hung.worker_state().await, DbWorkerState::Dormant);
}

#[tokio::test]
async fn policy_controls_panel_close_skip_and_idle_not_idle() {
    let tmp = TempDir::new().expect("tempdir");
    let profile = sqlite_profile("pol-db", tmp.path().join("pol.db"));
    let policy = DbDriverLifecyclePolicy {
        hibernate_on_panel_close: false,
        idle_hibernate_secs: 300,
        ..DbDriverLifecyclePolicy::default()
    };
    let engine = DatabaseEngine::in_memory_with_worker(policy, Some(worker_bin())).expect("engine");
    engine.upsert_profile(&profile, None).await.expect("upsert");

    let cancel = QueryCancelHandle::new();
    engine
        .execute("pol-db", "SELECT 1", 10, None, None, &cancel)
        .await
        .expect("select 1");
    let pid = engine.worker_pid().await.expect("active pid");

    assert_eq!(
        engine.on_panel_closed().await,
        HibernateOutcome::SkippedByPolicy
    );
    assert_eq!(engine.worker_pid().await, Some(pid));

    assert_eq!(engine.hibernate_if_idle().await, HibernateOutcome::NotIdle);
    assert_eq!(engine.worker_pid().await, Some(pid));

    assert_eq!(
        engine.force_hibernate().await,
        HibernateOutcome::HibernatedCleanly
    );
    assert_eq!(engine.worker_state().await, DbWorkerState::Dormant);
    assert_eq!(
        engine.hibernate_if_idle().await,
        HibernateOutcome::AlreadyDormant
    );
}
