//! End-to-end headless routing and SQL console command tests for KOVA-109:
//! - Selected DB Result & EXPLAIN delivery to the active worktree's live Herdr agent
//!   without requiring an `@db` mention
//! - Rejection of cross-project, wrong-worktree, shell-only, and blocked agent targets
//! - Secret redaction across SQL values, source config, and output before Herdr transmission
//! - Host-side `execute_console_sql_command` KOVA-107 PROD read-only enforcement and
//!   `WorktreeId` / `is_explain` propagation without spawning external DB workers.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "integration tests assert exact end-to-end host routing and SQL console contracts"
)]

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kova_app::agent_handoff::AgentHandoffError;
use kova_app::db_console::{
    deliver_db_result_handoff_via_manager, execute_console_sql_command,
    resolve_active_worktree_agent_for_db_result,
};
use kova_config::KovaPaths;
use kova_core::sql_console::TransactionMode;
use kova_core::{ActiveWorkspaceContext, ProjectId, WorktreeId};
use kova_tools::db::{
    ConnectionProfile, ConnectionScope, DEFAULT_PREVIEW_ROW_LIMIT, DatabaseDialect, DatabaseEngine,
    EnvironmentTag as ToolsEnvTag, PasswordStorage, PoolConfig, QueryCancelHandle, SshTunnelConfig,
    SslConfig, wrap_explain_sql,
};
use kova_tools::herdr::{
    AgentProviderKind, AgentProviderSpec, BlockedKind, CoreIdentity, EnvIsolationPolicy,
    HerdrError, HerdrSessionManager, HerdrTransport, JsonRpcRequest, JsonRpcResponse,
    QualifiedTerminalRef, REQUIRED_CORE_METHODS, SessionAvailability, SessionBinding, SessionId,
    SessionKind, SessionLifecycle, SessionSnapshot, StartSessionRequest, TransportFuture,
};
use kova_ui::{
    DataSourceConfig, DataSourceId, DatabaseCommand, DatabaseEvent, DatabaseResultsModel, DbEngine,
    DbResultAgentKind, DbValue, Editability, EnvironmentTag, GridColumnMeta, QueryConsoleId,
    QueryOutcome, ResultSetPage, build_db_result_agent_payload,
};
use serde_json::{Value, json};
use tempfile::TempDir;

struct RecordingTransport {
    responses: Mutex<VecDeque<Result<Value, HerdrError>>>,
    calls: Mutex<Vec<JsonRpcRequest>>,
}

impl std::fmt::Debug for RecordingTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingTransport").finish_non_exhaustive()
    }
}

impl RecordingTransport {
    fn with_handshake() -> Arc<Self> {
        let mut responses = VecDeque::new();
        responses.push_back(Ok(json!({
            "version": "0.1.23",
            "generation": 1,
            "core_id": "core-kova-109-test"
        })));
        let methods: Vec<Value> = REQUIRED_CORE_METHODS
            .iter()
            .map(|name| json!({ "name": name }))
            .collect();
        responses.push_back(Ok(json!({ "methods": methods })));
        Arc::new(Self {
            responses: Mutex::new(responses),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn push_ok(&self, value: Value) {
        self.responses.lock().unwrap().push_back(Ok(value));
    }

    fn recorded_calls(&self) -> Vec<JsonRpcRequest> {
        self.calls.lock().unwrap().clone()
    }
}

impl HerdrTransport for RecordingTransport {
    fn call(
        &self,
        request: JsonRpcRequest,
    ) -> TransportFuture<'_, Result<JsonRpcResponse, HerdrError>> {
        self.calls.lock().unwrap().push(request.clone());
        let next = self.responses.lock().unwrap().pop_front();
        Box::pin(async move {
            match next {
                Some(Ok(val)) => Ok(JsonRpcResponse::ok(request.id, val)),
                Some(Err(err)) => Err(err),
                None => Err(HerdrError::CoreUnavailable {
                    reason: "no scripted response".to_owned(),
                }),
            }
        })
    }
}

fn sqlite_profile(
    id: &str,
    name: &str,
    path: PathBuf,
    environment: ToolsEnvTag,
    read_only: bool,
) -> ConnectionProfile {
    ConnectionProfile {
        id: id.to_owned(),
        name: name.to_owned(),
        dialect: DatabaseDialect::Sqlite,
        scope: ConnectionScope::Global,
        environment,
        read_only,
        host: None,
        port: None,
        database: None,
        username: None,
        file_path: Some(path),
        ssl: SslConfig::default(),
        ssh: SshTunnelConfig::default(),
        password_storage: PasswordStorage::default(),
        pool: PoolConfig::default(),
    }
}

fn claude_kind() -> SessionKind {
    SessionKind::Agent(AgentProviderSpec {
        provider: AgentProviderKind::Claude,
        template: Some("claude".to_owned()),
        argv: vec!["claude".to_owned()],
        initial_task: None,
        verified_template: true,
    })
}

fn make_snapshot(
    project_id: ProjectId,
    worktree_id: WorktreeId,
    worktree_root: &Path,
    session_id: &str,
    kind: SessionKind,
    lifecycle: SessionLifecycle,
) -> SessionSnapshot {
    SessionSnapshot {
        binding: SessionBinding {
            session_id: SessionId::new(session_id),
            project_id,
            worktree_id,
            worktree_root: worktree_root.to_path_buf(),
            expected_cwd: worktree_root.to_path_buf(),
            kind,
            name: Some(session_id.to_owned()),
            terminal: QualifiedTerminalRef {
                core: CoreIdentity {
                    machine: None,
                    core_id: "core-kova-109-test".to_owned(),
                    generation: 1,
                },
                address: format!("t-{session_id}"),
            },
            spawn_pending: false,
            first_message_unconfirmed: false,
        },
        lifecycle,
        availability: SessionAvailability::Live,
        output_len: 0,
        pending_draft: None,
    }
}

#[tokio::test]
async fn db_result_and_explain_route_strictly_to_active_worktree_agent_with_redaction() {
    let dir = TempDir::new().expect("temp dir");
    let wt_a_dir = dir.path().join("wt_a");
    let wt_b_dir = dir.path().join("wt_b");
    let other_proj_dir = dir.path().join("other_proj");
    fs::create_dir_all(&wt_a_dir).unwrap();
    fs::create_dir_all(&wt_b_dir).unwrap();
    fs::create_dir_all(&other_proj_dir).unwrap();
    let wt_a_canon = fs::canonicalize(&wt_a_dir).unwrap();
    let wt_b_canon = fs::canonicalize(&wt_b_dir).unwrap();
    let other_canon = fs::canonicalize(&other_proj_dir).unwrap();

    let paths = KovaPaths::from_roots(
        dir.path().join("cfg"),
        dir.path().join("data"),
        dir.path().join("cache"),
    )
    .unwrap();
    let project_id = ProjectId::from_root(&wt_a_dir, &paths).unwrap();
    let other_project_id = ProjectId::from_root(&other_proj_dir, &paths).unwrap();
    let wt_a_id = WorktreeId::from_root(&wt_a_dir, &paths).unwrap();
    let wt_b_id = WorktreeId::from_root(&wt_b_dir, &paths).unwrap();

    let ctx_a = ActiveWorkspaceContext {
        project_id: project_id.clone(),
        project_root: wt_a_canon.clone(),
        worktree_id: wt_a_id.clone(),
        worktree_root: wt_a_canon.clone(),
    };
    let ctx_b = ActiveWorkspaceContext {
        project_id: project_id.clone(),
        project_root: wt_a_canon.clone(),
        worktree_id: wt_b_id.clone(),
        worktree_root: wt_b_canon.clone(),
    };
    let ctx_other_proj = ActiveWorkspaceContext {
        project_id: other_project_id,
        project_root: other_canon.clone(),
        worktree_id: wt_a_id.clone(),
        worktree_root: other_canon,
    };

    // Build a PROD profile with an embedded secret in its display name to test source redaction.
    let prod = sqlite_profile(
        "prod-sqlite",
        "Prod postgresql://admin:ProdConfigSecretPw@pg.internal:5432/orders",
        dir.path().join("kova109.sqlite"),
        ToolsEnvTag::Prod,
        false,
    );
    let prod_ui_cfg = DataSourceConfig::from_connection_profile(&prod);

    // 1. Build a DB Results tab with 100-row preview cap and secret-bearing SQL & cells.
    let select_sql = "SELECT id, email, password, notes FROM accounts WHERE password != 'WhereSecretValue' ORDER BY id";
    let mut results_a = DatabaseResultsModel::new();
    results_a.apply_event(DatabaseEvent::QueryStarted {
        query_id: 10,
        console_id: Some(QueryConsoleId(1)),
        worktree_id: Some(ctx_a.worktree_id.clone()),
        tab_title: "Query #10".to_owned(),
        source_id: prod_ui_cfg.id.clone(),
        source_name: prod_ui_cfg.name.clone(),
        engine: DbEngine::Sqlite,
        environment: EnvironmentTag::Prod,
        sql: select_sql.to_owned(),
        editable_target: None,
        is_explain: false,
    });
    results_a.apply_event(DatabaseEvent::QuerySucceeded {
        query_id: 10,
        page: ResultSetPage {
            columns: vec![
                GridColumnMeta {
                    name: "id".to_owned(),
                    data_type: "INTEGER".to_owned(),
                    nullable: false,
                    is_primary_key: true,
                    is_foreign_key: false,
                    is_numeric: true,
                },
                GridColumnMeta {
                    name: "email".to_owned(),
                    data_type: "TEXT".to_owned(),
                    nullable: false,
                    is_primary_key: false,
                    is_foreign_key: false,
                    is_numeric: false,
                },
                GridColumnMeta {
                    name: "password".to_owned(),
                    data_type: "TEXT".to_owned(),
                    nullable: false,
                    is_primary_key: false,
                    is_foreign_key: false,
                    is_numeric: false,
                },
                GridColumnMeta {
                    name: "notes".to_owned(),
                    data_type: "TEXT".to_owned(),
                    nullable: true,
                    is_primary_key: false,
                    is_foreign_key: false,
                    is_numeric: false,
                },
            ],
            rows: vec![
                vec![
                    DbValue::Int(1),
                    DbValue::Text("user1@kova.dev".to_owned()),
                    DbValue::Text("RowSecretPass1".to_owned()),
                    DbValue::Text("Bearer sk_live_RowToken1".to_owned()),
                ],
                vec![
                    DbValue::Int(2),
                    DbValue::Text("user2@kova.dev".to_owned()),
                    DbValue::Text("RowSecretPass2".to_owned()),
                    DbValue::Text("unselected row".to_owned()),
                ],
            ],
            total_rows: Some(150),
            total_is_estimate: false,
            has_more: true,
            page: 1,
            page_size: DEFAULT_PREVIEW_ROW_LIMIT,
            execution_ms: 14,
            fetch_ms: 2,
            editability: Editability::ReadOnly {
                reason: "PROD data source enforces read-only policy (KOVA-107).".to_owned(),
            },
            source_sql: select_sql.to_owned(),
        },
    });
    // Select only row 0 across columns 0..=3 so handoff packages the selected result.
    {
        let grid = results_a.active_grid_mut().expect("active grid");
        grid.selection.select_cell(0, 0, false);
        grid.selection.select_cell(0, 3, true);
    }
    let tab_select = results_a.active_tab().expect("select result tab");
    assert_eq!(tab_select.worktree_id.as_ref(), Some(&ctx_a.worktree_id));
    assert!(!tab_select.is_explain);

    // 2. Build an EXPLAIN QUERY PLAN tab with a secret in the filter predicate.
    let explain_sql = wrap_explain_sql(
        "SELECT id, email FROM accounts WHERE api_key = 'ExplainFilterSecret'",
        DatabaseDialect::Sqlite,
    );
    let mut results_explain = DatabaseResultsModel::new();
    results_explain.apply_event(DatabaseEvent::QueryStarted {
        query_id: 12,
        console_id: Some(QueryConsoleId(1)),
        worktree_id: Some(ctx_a.worktree_id.clone()),
        tab_title: "EXPLAIN #12".to_owned(),
        source_id: prod_ui_cfg.id.clone(),
        source_name: prod_ui_cfg.name.clone(),
        engine: DbEngine::Sqlite,
        environment: EnvironmentTag::Prod,
        sql: explain_sql.clone(),
        editable_target: None,
        is_explain: true,
    });
    results_explain.apply_event(DatabaseEvent::QuerySucceeded {
        query_id: 12,
        page: ResultSetPage {
            columns: vec![GridColumnMeta {
                name: "detail".to_owned(),
                data_type: "TEXT".to_owned(),
                nullable: false,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            }],
            rows: vec![vec![DbValue::Text(
                "SEARCH accounts USING INDEX idx_api_key (api_key='ExplainFilterSecret')"
                    .to_owned(),
            )]],
            total_rows: Some(1),
            total_is_estimate: false,
            has_more: false,
            page: 1,
            page_size: DEFAULT_PREVIEW_ROW_LIMIT,
            execution_ms: 3,
            fetch_ms: 1,
            editability: Editability::ReadOnly {
                reason: "EXPLAIN output is read-only.".to_owned(),
            },
            source_sql: explain_sql,
        },
    });
    let tab_explain = results_explain.active_tab().expect("explain tab");
    assert!(tab_explain.is_explain);
    assert!(matches!(tab_explain.outcome, QueryOutcome::Rows(_)));

    // 3. Route both selected DB Result and EXPLAIN payloads to active worktree's Herdr agent!
    let transport = RecordingTransport::with_handshake();
    let policy = EnvIsolationPolicy::from_sentinel_probe("KOVA_TEST_SENTINEL", &BTreeMap::new());
    let mut manager = HerdrSessionManager::new(Arc::clone(&transport), policy);
    drop(manager.handshake().await);

    transport.push_ok(json!({ "address": "t-agent-a", "name": "Claude A" }));
    let agent_a = manager
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_a_id.clone(),
            worktree_root: wt_a_canon.clone(),
            cwd: Some(wt_a_canon.clone()),
            kind: claude_kind(),
            name: Some("Claude A".to_owned()),
            argv: Vec::new(),
            env_overrides: BTreeMap::new(),
        })
        .await
        .expect("agent a");

    transport.push_ok(json!({ "address": "t-agent-b", "name": "Claude B" }));
    let _agent_b = manager
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_b_id.clone(),
            worktree_root: wt_b_canon.clone(),
            cwd: Some(wt_b_canon.clone()),
            kind: claude_kind(),
            name: Some("Claude B".to_owned()),
            argv: Vec::new(),
            env_overrides: BTreeMap::new(),
        })
        .await
        .expect("agent b");

    let live_get_a = json!({
        "terminal": {
            "address": "t-agent-a",
            "cwd": wt_a_canon,
            "status": { "state": "idle" },
            "finished": false
        }
    });

    let result_payload = build_db_result_agent_payload(
        ctx_a.project_id.clone(),
        ctx_a.worktree_id.clone(),
        tab_select,
        Some(&prod_ui_cfg),
    );
    let explain_payload = build_db_result_agent_payload(
        ctx_a.project_id.clone(),
        ctx_a.worktree_id.clone(),
        tab_explain,
        Some(&prod_ui_cfg),
    );

    // Deliver selected DB Result to Worktree A agent (succeeds, redacted, no @db mention).
    transport.push_ok(live_get_a.clone());
    transport.push_ok(json!({ "delivered": true }));
    let res_delivery =
        deliver_db_result_handoff_via_manager(&mut manager, Some(&ctx_a), &result_payload)
            .await
            .expect("deliver DB result to active worktree A");
    assert_eq!(res_delivery.session_id, agent_a.binding.session_id);
    assert_eq!(res_delivery.kind, DbResultAgentKind::QueryResult);
    assert_eq!(result_payload.included_row_count, 1);
    assert!(!res_delivery.sent_prompt.contains("@db"));
    assert!(!res_delivery.sent_prompt.contains("unselected row"));
    assert!(!res_delivery.sent_prompt.contains("ProdConfigSecretPw"));
    assert!(!res_delivery.sent_prompt.contains("WhereSecretValue"));
    assert!(!res_delivery.sent_prompt.contains("RowSecretPass1"));
    assert!(!res_delivery.sent_prompt.contains("sk_live_RowToken1"));
    assert!(res_delivery.sent_prompt.contains("[REDACTED]"));

    // Deliver EXPLAIN to Worktree A agent (succeeds, redacted, no @db mention).
    transport.push_ok(live_get_a);
    transport.push_ok(json!({ "delivered": true }));
    let exp_delivery =
        deliver_db_result_handoff_via_manager(&mut manager, Some(&ctx_a), &explain_payload)
            .await
            .expect("deliver EXPLAIN to active worktree A");
    assert_eq!(exp_delivery.session_id, agent_a.binding.session_id);
    assert_eq!(exp_delivery.kind, DbResultAgentKind::ExplainPlan);
    assert!(!exp_delivery.sent_prompt.contains("@db"));
    assert!(!exp_delivery.sent_prompt.contains("ProdConfigSecretPw"));
    assert!(!exp_delivery.sent_prompt.contains("ExplainFilterSecret"));
    assert!(exp_delivery.sent_prompt.contains("Query Plan (EXPLAIN)"));

    // Verify Herdr received terminal.send targeting ONLY t-agent-a (never t-agent-b) without force.
    let send_calls: Vec<_> = transport
        .recorded_calls()
        .into_iter()
        .filter(|c| c.method == "terminal.send")
        .collect();
    assert_eq!(send_calls.len(), 2);
    for call in &send_calls {
        let target_addr = call
            .params
            .get("target")
            .or_else(|| call.params.get("address"))
            .and_then(Value::as_str);
        assert_eq!(target_addr, Some("t-agent-a"));
        assert!(call.params.get("force").is_none());
    }

    // Wrong worktree context (active is B, payload targets A) -> rejected!
    let wrong_wt =
        deliver_db_result_handoff_via_manager(&mut manager, Some(&ctx_b), &result_payload)
            .await
            .expect_err("wrong worktree must be rejected");
    assert!(matches!(
        wrong_wt,
        AgentHandoffError::WrongWorktreeContext { .. }
    ));

    // Cross-project delivery -> rejected!
    let cross_proj =
        deliver_db_result_handoff_via_manager(&mut manager, Some(&ctx_other_proj), &result_payload)
            .await
            .expect_err("cross-project must be rejected");
    assert!(matches!(
        cross_proj,
        AgentHandoffError::CrossProjectDeliveryBlocked { .. }
    ));

    // Shell-only worktree -> rejected with NoActiveAgentInWorktree!
    let mut shell_only_map = BTreeMap::new();
    shell_only_map.insert(
        (ctx_a.project_id.clone(), ctx_a.worktree_id.clone()),
        vec![make_snapshot(
            ctx_a.project_id.clone(),
            ctx_a.worktree_id.clone(),
            &wt_a_canon,
            "shell-only-1",
            SessionKind::Shell,
            SessionLifecycle::Working,
        )],
    );
    let no_agent =
        resolve_active_worktree_agent_for_db_result(Some(&ctx_a), &shell_only_map, &result_payload)
            .expect_err("shell-only worktree must be rejected");
    assert!(matches!(
        no_agent,
        AgentHandoffError::NoActiveAgentInWorktree { .. }
    ));

    // Blocked agent -> rejected with AgentBlockedForHuman!
    let mut blocked_map = BTreeMap::new();
    blocked_map.insert(
        (ctx_a.project_id.clone(), ctx_a.worktree_id.clone()),
        vec![make_snapshot(
            ctx_a.project_id.clone(),
            ctx_a.worktree_id.clone(),
            &wt_a_canon,
            "agent-blocked",
            claude_kind(),
            SessionLifecycle::Blocked {
                kind: Some(BlockedKind::Permission),
                summary: Some("Approve migration?".to_owned()),
            },
        )],
    );
    let blocked_err =
        resolve_active_worktree_agent_for_db_result(Some(&ctx_a), &blocked_map, &result_payload)
            .expect_err("blocked agent must be rejected");
    assert!(matches!(
        blocked_err,
        AgentHandoffError::AgentBlockedForHuman { .. }
    ));
}

#[tokio::test]
async fn execute_console_sql_command_enforces_prod_read_only_and_preserves_worktree_metadata() {
    let dir = TempDir::new().expect("temp dir");
    let wt_dir = dir.path().join("wt_prod");
    fs::create_dir_all(&wt_dir).unwrap();
    let paths = KovaPaths::from_roots(
        dir.path().join("cfg"),
        dir.path().join("data"),
        dir.path().join("cache"),
    )
    .unwrap();
    let wt_id = WorktreeId::from_root(&wt_dir, &paths).unwrap();

    let engine = DatabaseEngine::in_memory();
    let prod = sqlite_profile(
        "prod-sqlite",
        "Prod SQLite",
        dir.path().join("prod.sqlite"),
        ToolsEnvTag::Prod,
        false, // PROD forces effective_read_only() == true per KOVA-107.
    );
    engine
        .upsert_profile(&prod, None)
        .await
        .expect("upsert prod profile");

    let cancel = QueryCancelHandle::new();
    let delete_cmd = DatabaseCommand::ExecuteSql {
        console_id: QueryConsoleId(1),
        execution_id: 11,
        worktree_id: Some(wt_id.clone()),
        source_id: DataSourceId("prod-sqlite".to_owned()),
        schema: None,
        sql: "DELETE FROM accounts WHERE id = 1".to_owned(),
        transaction_mode: TransactionMode::Auto,
        max_rows: DEFAULT_PREVIEW_ROW_LIMIT,
        is_explain: false,
    };

    let events = execute_console_sql_command(&engine, &delete_cmd, &cancel).await;
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        DatabaseEvent::QueryStarted {
            query_id: 11,
            worktree_id,
            is_explain: false,
            ..
        } if worktree_id.as_ref() == Some(&wt_id)
    ));
    assert!(matches!(
        &events[1],
        DatabaseEvent::QueryFailed {
            query_id: 11,
            error,
            ..
        } if error.message.to_ascii_lowercase().contains("read-only")
    ));
}
