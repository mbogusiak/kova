//! KOVA-112 controlled-clock integration tests for project & service hibernation:
//! - Explicit project lifecycle states (`Cold` -> `Active` -> `Idle` -> `Hibernating` -> `Hibernated` -> `Waking` -> `Active`),
//! - Protection of active `(ProjectId, worktree_id)` and foreground Run/Debug sessions,
//! - Single-flight wake for JVM (`jdt.ls`), TypeScript, Dart LSPs and DB sessions with zero buffer loss,
//!   restored diagnostics and DB connection state,
//! - Separate RAM accounting for JVM, TS, Dart, and DB,
//! - Non-implicit preservation and explicit suspend/resume policy for Herdr agents & PTY terminals,
//! - KOVA-038 (`JdtlsSessionManager` + `HibernationStore`) reuse and `sleeping_project_count`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "integration tests"
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kova_buffer::{Buffer, BufferId};
use kova_config::{DatabaseDialect, EffectiveConfig, KovaPaths, KovaSettings};
use kova_lsp_dap::lsp::{
    ClientRuntimeConfig, JdtlsClient, LanguageServerKind, read_lsp_frame, write_lsp_frame,
};
use kova_lsp_dap::manager::{
    HibernationStore, JdtlsLauncher, JdtlsSessionManager, LaunchFuture, LaunchedJdtls,
    LaunchedLanguageServer, ManagedProjectRegistration, MockProcessMemoryProbe, OpenBuffer,
    OpenBufferProvider, ProjectId, ProjectLifecycleCoordinator, ProjectLifecycleState,
    SessionManagerConfig, StandaloneLaunchFuture, StandaloneLspLauncher,
    StandaloneLspSessionManager,
};
use kova_tools::db::{
    DbBackendFuture, DbConnectionStateSnapshot, DbError, DbHibernationBackend, DbWakeResult,
    HibernateOutcome, ProjectDbHibernationManager, SavedSqlTab, TransactionMode,
};
use kova_tools::herdr::{
    ExplicitSuspendConfirmation, InteractiveSessionGuard, InteractiveSessionKind,
    InteractiveSessionPolicyConfig, InteractiveSessionState, InteractiveSuspendPolicy,
};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream};

const MIB: u64 = 1024 * 1024;

#[derive(Debug, Default)]
struct MockLspLog {
    messages: Mutex<Vec<Value>>,
}

impl MockLspLog {
    fn did_open_texts(&self) -> Vec<(String, String)> {
        self.messages
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["method"] == "textDocument/didOpen")
            .map(|m| {
                let uri = m["params"]["textDocument"]["uri"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let text = m["params"]["textDocument"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                (uri, text)
            })
            .collect()
    }
}

async fn serve_mock_lsp(stream: DuplexStream, log: Arc<MockLspLog>, diagnostics: Option<Value>) {
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    while let Ok(Some(frame)) = read_lsp_frame(&mut read).await {
        let message: Value = serde_json::from_slice(&frame).unwrap();
        log.messages.lock().unwrap().push(message.clone());
        let service_ready = json!({
            "jsonrpc": "2.0",
            "method": "language/status",
            "params": { "type": "ServiceReady", "message": "ServiceReady" }
        });
        let replies = match message["method"].as_str() {
            Some("initialize") => vec![json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": { "capabilities": { "textDocumentSync": 2 } }
            })],
            Some("initialized") => vec![service_ready],
            Some("shutdown") => {
                vec![json!({ "jsonrpc": "2.0", "id": message["id"], "result": null })]
            }
            Some("exit") => break,
            Some("textDocument/didOpen") => match &diagnostics {
                Some(diag) => vec![json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": {
                        "uri": message["params"]["textDocument"]["uri"],
                        "version": message["params"]["textDocument"]["version"],
                        "diagnostics": diag,
                    }
                })],
                None => Vec::new(),
            },
            _ => Vec::new(),
        };
        for reply in replies {
            let bytes = serde_json::to_vec(&reply).unwrap();
            if write_lsp_frame(&mut write, &bytes).await.is_err() {
                return;
            }
        }
    }
}

#[derive(Debug)]
struct MockJvmLauncher {
    pid: u32,
    launches: AtomicUsize,
    delay: Duration,
    diagnostics: Option<Value>,
    logs: Mutex<Vec<Arc<MockLspLog>>>,
}

impl MockJvmLauncher {
    fn new(pid: u32, delay: Duration, diagnostics: Option<Value>) -> Arc<Self> {
        Arc::new(Self {
            pid,
            launches: AtomicUsize::new(0),
            delay,
            diagnostics,
            logs: Mutex::new(Vec::new()),
        })
    }

    fn launches(&self) -> usize {
        self.launches.load(Ordering::SeqCst)
    }

    fn latest_log(&self) -> Arc<MockLspLog> {
        Arc::clone(self.logs.lock().unwrap().last().unwrap())
    }
}

impl JdtlsLauncher for MockJvmLauncher {
    fn launch<'a>(
        &'a self,
        project_root: &'a Path,
        _effective_config: &'a EffectiveConfig,
    ) -> LaunchFuture<'a> {
        let root = project_root.to_path_buf();
        Box::pin(async move {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.launches.fetch_add(1, Ordering::SeqCst);
            let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
            let log = Arc::new(MockLspLog::default());
            self.logs.lock().unwrap().push(Arc::clone(&log));
            tokio::spawn(serve_mock_lsp(server_stream, log, self.diagnostics.clone()));
            let (r, w) = tokio::io::split(client_stream);
            let client =
                JdtlsClient::start_with_streams(r, w, ClientRuntimeConfig::new(&root)).await?;
            Ok(LaunchedJdtls {
                client,
                pid: Some(self.pid),
            })
        })
    }
}

#[derive(Debug)]
struct MockStandaloneLauncher {
    ts_pid: u32,
    dart_pid: u32,
    ts_launches: AtomicUsize,
    dart_launches: AtomicUsize,
    delay: Duration,
    diagnostics: Option<Value>,
    ts_logs: Mutex<Vec<Arc<MockLspLog>>>,
    dart_logs: Mutex<Vec<Arc<MockLspLog>>>,
}

impl MockStandaloneLauncher {
    fn new(ts_pid: u32, dart_pid: u32, delay: Duration, diagnostics: Option<Value>) -> Arc<Self> {
        Arc::new(Self {
            ts_pid,
            dart_pid,
            ts_launches: AtomicUsize::new(0),
            dart_launches: AtomicUsize::new(0),
            delay,
            diagnostics,
            ts_logs: Mutex::new(Vec::new()),
            dart_logs: Mutex::new(Vec::new()),
        })
    }

    fn ts_launches(&self) -> usize {
        self.ts_launches.load(Ordering::SeqCst)
    }

    fn dart_launches(&self) -> usize {
        self.dart_launches.load(Ordering::SeqCst)
    }

    fn latest_ts_log(&self) -> Arc<MockLspLog> {
        Arc::clone(self.ts_logs.lock().unwrap().last().unwrap())
    }

    fn latest_dart_log(&self) -> Arc<MockLspLog> {
        Arc::clone(self.dart_logs.lock().unwrap().last().unwrap())
    }
}

impl StandaloneLspLauncher for MockStandaloneLauncher {
    fn launch<'a>(
        &'a self,
        project_root: &'a Path,
        kind: LanguageServerKind,
    ) -> StandaloneLaunchFuture<'a> {
        let root = project_root.to_path_buf();
        Box::pin(async move {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            let (pid, log_store) = match kind {
                LanguageServerKind::TypeScript => {
                    self.ts_launches.fetch_add(1, Ordering::SeqCst);
                    (self.ts_pid, &self.ts_logs)
                }
                LanguageServerKind::Dart => {
                    self.dart_launches.fetch_add(1, Ordering::SeqCst);
                    (self.dart_pid, &self.dart_logs)
                }
            };
            let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
            let log = Arc::new(MockLspLog::default());
            log_store.lock().unwrap().push(Arc::clone(&log));
            tokio::spawn(serve_mock_lsp(server_stream, log, self.diagnostics.clone()));
            let (r, w) = tokio::io::split(client_stream);
            let client =
                JdtlsClient::start_with_streams(r, w, ClientRuntimeConfig::new(&root)).await?;
            Ok(LaunchedLanguageServer {
                client,
                pid: Some(pid),
            })
        })
    }
}

#[derive(Debug)]
struct MockDbBackend {
    rss_by_project: Mutex<std::collections::HashMap<String, u64>>,
    active_by_project: Mutex<std::collections::HashMap<String, bool>>,
    wake_calls: AtomicUsize,
    delay: Duration,
    has_active_tx: AtomicBool,
}

impl MockDbBackend {
    fn new(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            rss_by_project: Mutex::new(std::collections::HashMap::new()),
            active_by_project: Mutex::new(std::collections::HashMap::new()),
            wake_calls: AtomicUsize::new(0),
            delay,
            has_active_tx: AtomicBool::new(false),
        })
    }

    fn set_rss(&self, project_id: &str, bytes: u64) {
        self.rss_by_project
            .lock()
            .unwrap()
            .insert(project_id.to_owned(), bytes);
    }

    fn wake_calls(&self) -> usize {
        self.wake_calls.load(Ordering::SeqCst)
    }
}

impl DbHibernationBackend for MockDbBackend {
    fn wake_project<'a>(
        &'a self,
        project_id: &'a str,
        snapshots: &'a [DbConnectionStateSnapshot],
    ) -> DbBackendFuture<'a, Result<DbWakeResult, DbError>> {
        let pid_key = project_id.to_owned();
        let restored = snapshots.to_vec();
        Box::pin(async move {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.wake_calls.fetch_add(1, Ordering::SeqCst);
            self.active_by_project.lock().unwrap().insert(pid_key, true);
            Ok(DbWakeResult {
                pid: Some(9001),
                restored_connections: restored,
            })
        })
    }

    fn hibernate_project<'a>(
        &'a self,
        project_id: &'a str,
        force: bool,
    ) -> DbBackendFuture<'a, HibernateOutcome> {
        let pid_key = project_id.to_owned();
        Box::pin(async move {
            if !force && self.has_active_tx.load(Ordering::SeqCst) {
                return HibernateOutcome::DeferredActiveTransaction {
                    active_transactions: 1,
                };
            }
            self.active_by_project
                .lock()
                .unwrap()
                .insert(pid_key, false);
            HibernateOutcome::HibernatedCleanly
        })
    }

    fn sample_rss_bytes<'a>(&'a self, project_id: &'a str) -> DbBackendFuture<'a, Option<u64>> {
        let pid_key = project_id.to_owned();
        Box::pin(async move {
            let is_active = self
                .active_by_project
                .lock()
                .unwrap()
                .get(&pid_key)
                .copied()
                .unwrap_or(false);
            if !is_active {
                return None;
            }
            self.rss_by_project.lock().unwrap().get(&pid_key).copied()
        })
    }
}

struct MutableBuffers {
    entries: Mutex<Vec<(PathBuf, String, Buffer)>>,
}

impl MutableBuffers {
    fn new(files: Vec<(PathBuf, &str, &str)>) -> Arc<Self> {
        let entries = files
            .into_iter()
            .enumerate()
            .map(|(i, (path, lang, text))| {
                let buf = Buffer::with_id(BufferId::new(i as u64 + 1), text);
                (path, lang.to_owned(), buf)
            })
            .collect();
        Arc::new(Self {
            entries: Mutex::new(entries),
        })
    }

    fn replace_text(&self, path: &Path, new_text: &str) {
        let mut guard = self.entries.lock().unwrap();
        for (p, _, buf) in guard.iter_mut() {
            if p == path {
                *buf = Buffer::with_id(buf.id(), new_text);
            }
        }
    }
}

impl OpenBufferProvider for MutableBuffers {
    fn open_buffers(&self) -> Vec<OpenBuffer> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .map(|(path, lang, buf)| OpenBuffer {
                path: path.clone(),
                language_id: lang.clone(),
                snapshot: buf.snapshot(),
            })
            .collect()
    }
}

fn test_paths(tmp: &tempfile::TempDir) -> KovaPaths {
    KovaPaths::from_roots(
        tmp.path().join("config"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
    )
    .unwrap()
}

fn effective_with_idle_minutes(minutes: u32) -> EffectiveConfig {
    let mut settings = KovaSettings::default();
    settings.jvm.auto_hibernate_minutes = minutes;
    EffectiveConfig::merge(&settings, None)
}

fn sample_db_snapshot(profile: &str, sql: &str) -> DbConnectionStateSnapshot {
    DbConnectionStateSnapshot {
        profile_id: profile.to_owned(),
        dialect: DatabaseDialect::Postgres,
        active_schema: Some("public".to_owned()),
        read_only: false,
        tx_mode: TransactionMode::Auto,
        open_console_tabs: vec![SavedSqlTab {
            tab_id: "tab-1".to_owned(),
            title: "Console.sql".to_owned(),
            sql_text: sql.to_owned(),
            profile_id: Some(profile.to_owned()),
        }],
    }
}

#[tokio::test(start_paused = true)]
async fn controlled_clock_hibernates_inactive_projects_and_protects_active_and_foreground_run_debug()
 {
    let tmp = tempfile::tempdir().unwrap();
    let paths = test_paths(&tmp);
    let root_active = tmp.path().join("proj-active");
    let root_fg_run = tmp.path().join("proj-fg-run");
    let root_bg_idle = tmp.path().join("proj-bg-idle");
    std::fs::create_dir_all(&root_active).unwrap();
    std::fs::create_dir_all(&root_fg_run).unwrap();
    std::fs::create_dir_all(&root_bg_idle).unwrap();

    let probe = Arc::new(MockProcessMemoryProbe::new());
    let probe_dyn: Arc<dyn kova_lsp_dap::manager::ProcessMemoryProbe> = probe.clone();
    let jdtls = JdtlsSessionManager::new(
        paths.clone(),
        SessionManagerConfig::default(),
        Arc::clone(&probe_dyn),
    );
    let standalone = StandaloneLspSessionManager::new(probe_dyn);
    let db_backend = MockDbBackend::new(Duration::ZERO);
    let db_dyn: Arc<dyn DbHibernationBackend> = db_backend.clone();
    let db = ProjectDbHibernationManager::new(db_dyn);
    let interactive = InteractiveSessionGuard::default();

    let coordinator = ProjectLifecycleCoordinator::new(jdtls, standalone, db, interactive);
    let eff = effective_with_idle_minutes(15);

    let diag = Some(json!([{
        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 5 } },
        "severity": 1,
        "message": "unresolved symbol"
    }]));

    // Register 3 projects in KOVA-038 JdtlsSessionManager + standalone LSP + DB + coordinator.
    let pid_active = coordinator
        .jdtls()
        .register_project(
            root_active.clone(),
            eff.clone(),
            MockJvmLauncher::new(1001, Duration::ZERO, None),
        )
        .unwrap();
    let pid_fg = coordinator
        .jdtls()
        .register_project(
            root_fg_run.clone(),
            eff.clone(),
            MockJvmLauncher::new(1002, Duration::ZERO, None),
        )
        .unwrap();
    let pid_idle = coordinator
        .jdtls()
        .register_project(
            root_bg_idle.clone(),
            eff,
            MockJvmLauncher::new(1003, Duration::ZERO, diag.clone()),
        )
        .unwrap();

    let bg_buffers = MutableBuffers::new(vec![
        (root_bg_idle.join("App.java"), "java", "class App {}"),
        (root_bg_idle.join("index.ts"), "typescript", "const x = 1;"),
        (root_bg_idle.join("main.dart"), "dart", "void main() {}"),
    ]);
    let bg_provider: Arc<dyn OpenBufferProvider> = bg_buffers.clone();
    coordinator
        .jdtls()
        .set_buffer_provider(&pid_idle, Some(Arc::clone(&bg_provider)))
        .unwrap();

    let standalone_bg = MockStandaloneLauncher::new(2003, 3003, Duration::ZERO, diag);
    let standalone_bg_dyn: Arc<dyn StandaloneLspLauncher> = standalone_bg;
    coordinator.standalone_lsp().register_server(
        pid_idle.clone(),
        root_bg_idle.clone(),
        LanguageServerKind::TypeScript,
        Arc::clone(&standalone_bg_dyn),
    );
    coordinator.standalone_lsp().register_server(
        pid_idle.clone(),
        root_bg_idle.clone(),
        LanguageServerKind::Dart,
        standalone_bg_dyn,
    );
    coordinator
        .standalone_lsp()
        .set_buffer_provider(
            &pid_idle,
            LanguageServerKind::TypeScript,
            Arc::clone(&bg_provider),
        )
        .unwrap();
    coordinator
        .standalone_lsp()
        .set_buffer_provider(&pid_idle, LanguageServerKind::Dart, bg_provider)
        .unwrap();

    for (pid, root) in [
        (&pid_active, &root_active),
        (&pid_fg, &root_fg_run),
        (&pid_idle, &root_bg_idle),
    ] {
        coordinator.db().register_project(
            pid.as_str(),
            vec![sample_db_snapshot("pg-main", "SELECT 1;")],
        );
        coordinator.register_project(ManagedProjectRegistration {
            project_id: pid.clone(),
            project_root: root.clone(),
            auto_hibernate_idle: Some(Duration::from_secs(15 * 60)),
            has_jvm_lsp: true,
            has_db: true,
        });
    }

    // Configure distinct RSS per process/service.
    probe.set_rss(1001, 400 * MIB);
    probe.set_rss(1002, 350 * MIB);
    probe.set_rss(1003, 512 * MIB);
    probe.set_rss(2003, 128 * MIB);
    probe.set_rss(3003, 96 * MIB);
    db_backend.set_rss(pid_active.as_str(), 40 * MIB);
    db_backend.set_rss(pid_fg.as_str(), 44 * MIB);
    db_backend.set_rss(pid_idle.as_str(), 48 * MIB);

    // Register active Herdr agent and PTY terminal on the background project.
    coordinator.interactive().register_session(
        pid_idle.as_str(),
        "herdr-agent-1",
        InteractiveSessionKind::HerdrAgent,
    );
    coordinator.interactive().register_session(
        pid_idle.as_str(),
        "pty-shell-1",
        InteractiveSessionKind::PtyTerminal,
    );

    // Wake all 3 projects; set active project/worktree and foreground Run/Debug.
    coordinator.wake_project(&pid_active).await.unwrap();
    coordinator.wake_project(&pid_fg).await.unwrap();
    coordinator.wake_project(&pid_idle).await.unwrap();

    coordinator.set_active_project_worktree(&pid_active, "wt-main");
    coordinator.begin_foreground_run_debug(&pid_fg);
    assert_eq!(coordinator.sleeping_project_count(), 0);

    // Advance 5 virtual minutes: background project transitions Active -> Idle, none hibernated.
    tokio::time::advance(Duration::from_secs(5 * 60)).await;
    let tick1 = coordinator.run_watchdog_tick().await.unwrap();
    assert_eq!(tick1.hibernated_projects, Vec::<ProjectId>::new());
    assert_eq!(tick1.sleeping_project_count, 0);
    assert_eq!(
        coordinator.state(&pid_idle).unwrap(),
        ProjectLifecycleState::Idle
    );
    assert_eq!(
        coordinator.state(&pid_active).unwrap(),
        ProjectLifecycleState::Active
    );
    assert_eq!(
        coordinator.state(&pid_fg).unwrap(),
        ProjectLifecycleState::Active
    );

    // Verify separate RAM accounting while awake.
    let bg_ram = coordinator.project_ram_accounting(&pid_idle);
    assert_eq!(bg_ram.jvm_lsp_rss_bytes, 512 * MIB);
    assert_eq!(bg_ram.ts_lsp_rss_bytes, 128 * MIB);
    assert_eq!(bg_ram.dart_lsp_rss_bytes, 96 * MIB);
    assert_eq!(bg_ram.db_worker_rss_bytes, 48 * MIB);
    assert_eq!(bg_ram.total_rss_bytes(), (512 + 128 + 96 + 48) * MIB);

    // Advance another 11 virtual minutes (total 16 min >= 15 min idle threshold).
    tokio::time::advance(Duration::from_secs(11 * 60)).await;
    let tick2 = coordinator.run_watchdog_tick().await.unwrap();
    assert_eq!(tick2.hibernated_projects, vec![pid_idle.clone()]);
    assert_eq!(tick2.sleeping_project_count, 1);
    assert_eq!(coordinator.sleeping_project_count(), 1);
    assert!(coordinator.state(&pid_idle).unwrap().is_hibernated());

    // Active project/worktree and foreground Run/Debug remain awake and protected!
    assert_eq!(
        coordinator.state(&pid_active).unwrap(),
        ProjectLifecycleState::Active
    );
    assert_eq!(
        coordinator.state(&pid_fg).unwrap(),
        ProjectLifecycleState::Active
    );
    assert!(coordinator.jdtls().phase(&pid_fg).unwrap().is_ready());

    // KOVA-038 reuse: hibernated_state.json written to workspace cache outside project root.
    let persisted = HibernationStore::load_hibernated_state(&paths, &root_bg_idle).unwrap();
    assert!(persisted.is_some());

    // RAM of hibernated project dropped to 0 across all 4 buckets.
    let bg_ram_after = coordinator.project_ram_accounting(&pid_idle);
    assert_eq!(bg_ram_after.total_rss_bytes(), 0);
    assert_eq!(
        bg_ram_after.last_freed_rss_bytes,
        (512 + 128 + 96 + 48) * MIB
    );

    // Active Herdr agent & PTY terminal were NEVER implicitly killed or paused!
    assert_eq!(
        coordinator
            .interactive()
            .running_session_count(pid_idle.as_str()),
        2
    );
    assert_eq!(
        coordinator
            .interactive()
            .suspended_session_count(pid_idle.as_str()),
        0
    );

    // End foreground Run/Debug on proj_fg; after another 16 virtual minutes it hibernates too.
    coordinator.end_foreground_run_debug(&pid_fg);
    tokio::time::advance(Duration::from_secs(16 * 60)).await;
    let tick3 = coordinator.run_watchdog_tick().await.unwrap();
    assert_eq!(tick3.hibernated_projects, vec![pid_fg.clone()]);
    assert_eq!(tick3.sleeping_project_count, 2);
    assert_eq!(coordinator.sleeping_project_count(), 2);
    assert_eq!(
        coordinator.state(&pid_active).unwrap(),
        ProjectLifecycleState::Active
    );
}

#[tokio::test(start_paused = true)]
async fn single_flight_wake_restores_unsaved_buffers_diagnostics_and_db_state() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = test_paths(&tmp);
    let root = tmp.path().join("proj-polyglot");
    std::fs::create_dir_all(&root).unwrap();

    let probe = Arc::new(MockProcessMemoryProbe::new());
    let probe_dyn: Arc<dyn kova_lsp_dap::manager::ProcessMemoryProbe> = probe;
    let jdtls = JdtlsSessionManager::new(
        paths,
        SessionManagerConfig::default(),
        Arc::clone(&probe_dyn),
    );
    let standalone = StandaloneLspSessionManager::new(probe_dyn);
    let db_backend = MockDbBackend::new(Duration::from_millis(50));
    let db_dyn: Arc<dyn DbHibernationBackend> = db_backend.clone();
    let db = ProjectDbHibernationManager::new(db_dyn);
    let coordinator =
        ProjectLifecycleCoordinator::new(jdtls, standalone, db, InteractiveSessionGuard::default());

    let diag = Some(json!([{
        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
        "severity": 1,
        "message": "type mismatch"
    }]));

    let jvm_launcher = MockJvmLauncher::new(5001, Duration::from_millis(50), diag.clone());
    let jvm_launcher_dyn: Arc<dyn JdtlsLauncher> = jvm_launcher.clone();
    let standalone_launcher =
        MockStandaloneLauncher::new(5002, 5003, Duration::from_millis(50), diag);
    let standalone_launcher_dyn: Arc<dyn StandaloneLspLauncher> = standalone_launcher.clone();

    let pid = coordinator
        .jdtls()
        .register_project(
            root.clone(),
            effective_with_idle_minutes(15),
            jvm_launcher_dyn,
        )
        .unwrap();

    let java_file = root.join("Order.java");
    let ts_file = root.join("order.ts");
    let dart_file = root.join("order.dart");
    let buffers = MutableBuffers::new(vec![
        (java_file.clone(), "java", "class Order { int v = 1; }"),
        (ts_file.clone(), "typescript", "export const v = 1;"),
        (dart_file.clone(), "dart", "const v = 1;"),
    ]);
    let provider: Arc<dyn OpenBufferProvider> = buffers.clone();

    coordinator
        .jdtls()
        .set_buffer_provider(&pid, Some(Arc::clone(&provider)))
        .unwrap();
    coordinator.standalone_lsp().register_server(
        pid.clone(),
        root.clone(),
        LanguageServerKind::TypeScript,
        Arc::clone(&standalone_launcher_dyn),
    );
    coordinator.standalone_lsp().register_server(
        pid.clone(),
        root.clone(),
        LanguageServerKind::Dart,
        standalone_launcher_dyn,
    );
    coordinator
        .standalone_lsp()
        .set_buffer_provider(&pid, LanguageServerKind::TypeScript, Arc::clone(&provider))
        .unwrap();
    coordinator
        .standalone_lsp()
        .set_buffer_provider(&pid, LanguageServerKind::Dart, provider)
        .unwrap();

    let db_snap = sample_db_snapshot("pg-prod-ro", "SELECT id, total FROM orders LIMIT 10;");
    coordinator
        .db()
        .register_project(pid.as_str(), vec![db_snap.clone()]);
    coordinator.register_project(ManagedProjectRegistration {
        project_id: pid.clone(),
        project_root: root,
        auto_hibernate_idle: Some(Duration::from_secs(15 * 60)),
        has_jvm_lsp: true,
        has_db: true,
    });

    // Initial wake + hibernate.
    coordinator.wake_project(&pid).await.unwrap();
    assert_eq!(jvm_launcher.launches(), 1);
    assert_eq!(standalone_launcher.ts_launches(), 1);
    assert_eq!(standalone_launcher.dart_launches(), 1);
    assert_eq!(db_backend.wake_calls(), 1);

    coordinator
        .hibernate_project(&pid, None, false)
        .await
        .unwrap();
    assert_eq!(coordinator.sleeping_project_count(), 1);

    // Edit buffers in memory while hibernated — zero buffer loss requirement.
    buffers.replace_text(&java_file, "class Order { int v = 2; /* unsaved */ }");
    buffers.replace_text(&ts_file, "export const v = 2; // unsaved");
    buffers.replace_text(&dart_file, "const v = 2; // unsaved");

    // 4 concurrent callers wake the same project -> single-flight launches each service once!
    let (w1, w2, w3, w4) = tokio::join!(
        coordinator.wake_project(&pid),
        coordinator.wake_project(&pid),
        coordinator.wake_project(&pid),
        coordinator.wake_project(&pid),
    );
    let report = w1.unwrap();
    assert!(w2.is_ok() && w3.is_ok() && w4.is_ok());

    assert_eq!(jvm_launcher.launches(), 2);
    assert_eq!(standalone_launcher.ts_launches(), 2);
    assert_eq!(standalone_launcher.dart_launches(), 2);
    assert_eq!(db_backend.wake_calls(), 2);
    assert_eq!(coordinator.sleeping_project_count(), 0);
    assert_eq!(
        coordinator.state(&pid).unwrap(),
        ProjectLifecycleState::Active
    );

    // Verify unsaved buffer content was replayed to JVM, TS, and Dart LSPs.
    let jvm_opened = jvm_launcher.latest_log().did_open_texts();
    assert!(
        jvm_opened
            .iter()
            .any(|(_, t)| t == "class Order { int v = 2; /* unsaved */ }"),
        "JVM didOpen replay missing unsaved edit: {jvm_opened:?}"
    );
    let ts_opened = standalone_launcher.latest_ts_log().did_open_texts();
    assert!(
        ts_opened
            .iter()
            .any(|(_, t)| t == "export const v = 2; // unsaved"),
        "TS didOpen replay missing unsaved edit: {ts_opened:?}"
    );
    let dart_opened = standalone_launcher.latest_dart_log().did_open_texts();
    assert!(
        dart_opened
            .iter()
            .any(|(_, t)| t == "const v = 2; // unsaved"),
        "Dart didOpen replay missing unsaved edit: {dart_opened:?}"
    );

    // Verify DB connection state + unsaved SQL tab restored.
    let db_wake = report.db_wake.unwrap();
    assert_eq!(db_wake.restored_connections, vec![db_snap]);
}

#[tokio::test(start_paused = true)]
async fn explicit_herdr_and_pty_suspend_resume_policy_preserves_sessions_and_never_kills() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = test_paths(&tmp);
    let root = tmp.path().join("proj-interactive");
    std::fs::create_dir_all(&root).unwrap();

    let probe: Arc<dyn kova_lsp_dap::manager::ProcessMemoryProbe> =
        Arc::new(MockProcessMemoryProbe::new());
    let jdtls =
        JdtlsSessionManager::new(paths, SessionManagerConfig::default(), Arc::clone(&probe));
    let standalone = StandaloneLspSessionManager::new(probe);
    let db = ProjectDbHibernationManager::new(MockDbBackend::new(Duration::ZERO));
    let interactive = InteractiveSessionGuard::new(InteractiveSessionPolicyConfig {
        herdr_agent: InteractiveSuspendPolicy::ExplicitSuspendOnly,
        herdr_shell: InteractiveSuspendPolicy::NeverImplicit,
        pty_terminal: InteractiveSuspendPolicy::AllowIdleSuspend,
    });

    let coordinator = ProjectLifecycleCoordinator::new(jdtls, standalone, db, interactive);
    let pid = ProjectId::new("proj-interactive");
    coordinator.register_project(ManagedProjectRegistration {
        project_id: pid.clone(),
        project_root: root,
        auto_hibernate_idle: Some(Duration::from_secs(60)),
        has_jvm_lsp: false,
        has_db: false,
    });

    coordinator.interactive().register_session(
        pid.as_str(),
        "agent-claude",
        InteractiveSessionKind::HerdrAgent,
    );
    coordinator.interactive().register_session(
        pid.as_str(),
        "pty-build",
        InteractiveSessionKind::PtyTerminal,
    );
    coordinator.interactive().update_buffers(
        "agent-claude",
        "implementing feature...",
        "next prompt",
    );
    coordinator
        .interactive()
        .update_buffers("pty-build", "$ gradle build\nBUILD SUCCESSFUL", "");
    coordinator.interactive().set_idle("pty-build", true);

    // Automatic hibernation (no explicit confirmation):
    // - Herdr agent stays Running (ExplicitSuspendOnly)
    // - Idle PTY suspends cleanly (AllowIdleSuspend), never killed
    let auto_report = coordinator
        .hibernate_project(&pid, None, false)
        .await
        .unwrap();
    assert_eq!(auto_report.interactive_outcome.killed_count, 0);
    assert_eq!(
        auto_report.interactive_outcome.preserved_running,
        vec!["agent-claude".to_owned()]
    );
    assert_eq!(
        auto_report.interactive_outcome.suspended,
        vec!["pty-build".to_owned()]
    );

    // Explicit user-confirmed suspend pauses Herdr agent without killing it.
    let confirm = ExplicitSuspendConfirmation::new(["agent-claude"], "manual project sleep");
    let explicit_report = coordinator
        .hibernate_project(&pid, Some(&confirm), false)
        .await
        .unwrap();
    assert_eq!(explicit_report.interactive_outcome.killed_count, 0);
    assert_eq!(
        explicit_report.interactive_outcome.suspended,
        vec!["agent-claude".to_owned()]
    );

    // Wake resumes both suspended sessions with preserved buffers intact.
    let wake_report = coordinator.wake_project(&pid).await.unwrap();
    assert_eq!(
        wake_report.resumed_interactive_sessions,
        vec!["agent-claude".to_owned(), "pty-build".to_owned()]
    );
    let agent = coordinator.interactive().session("agent-claude").unwrap();
    assert_eq!(agent.state, InteractiveSessionState::Running);
    assert_eq!(agent.preserved_output, "implementing feature...");
    assert_eq!(agent.preserved_draft, "next prompt");
}
