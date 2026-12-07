//! Integration and boundary tests for KOVA-109:
//! - SQL console tabs retain connection, query, dirty/cursor state, and `WorktreeId`
//! - `⌘Enter` / `Ctrl+Enter` executes on the selected source
//! - Existing KOVA-069 DB Results grid reused with filters, elapsed time, CSV/JSON export,
//!   EXPLAIN output, 100-row preview cap, and KOVA-107 write policy enforcement
//! - Explicit "Send to Agent" action for DB Results and EXPLAIN without `@db` mention
//! - Secret redaction across SQL values, source config, and result/EXPLAIN output before preview/send
//! - Two-worktree isolation for queries, sources, and DB results.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "integration tests assert deterministic KOVA-109 contracts"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use kova_config::KovaPaths;
use kova_core::sql_console::{
    QueryConsoleId, QueryConsoleState, SqlDialect, resolve_execution_target,
};
use kova_core::{
    ActiveWorkspaceContext, CursorScrollState, EditorTabKind, FocusContext, Platform,
    WorkspaceContexts, WorktreeId,
};
use kova_tools::db::{
    CellValue, DatabaseDialect, QueryResultSet, ResultColumn, ensure_read_only_sql, is_explain_sql,
    wrap_explain_sql,
};
use kova_ui::database::console::{console_tab_title, console_virtual_path};
use kova_ui::database::export::{
    ExportFormat, ExportOptions, ExportScope, export_csv, export_json,
};
use kova_ui::database::{
    ConnectionScope, DEFAULT_PREVIEW_ROW_LIMIT, DataSourceConfig, DataSourceId, DatabaseEvent,
    DatabaseResultsModel, DbEngine, DbResultAgentKind, DbValue, Editability, EnvironmentTag,
    GridColumnMeta, PasswordStorage, QueryOutcome, ResultSetPage, SecretRef, SshTunnelConfig,
    SslConfig, build_db_result_agent_payload, redact_sql_values,
};
use kova_ui::dock::{TabGroupModel, WorktreeEditorManager};
use kova_ui::keymap::{
    DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction, shortcut_stroke,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kova-109-ui-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

fn setup_two_worktrees() -> (TestDir, ActiveWorkspaceContext, ActiveWorkspaceContext) {
    let temp = TestDir::new();
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .expect("KovaPaths");

    let wt_a_root = temp.path().join("orders-main");
    let wt_b_root = temp.path().join("orders-feat");
    std::fs::create_dir_all(&wt_a_root).expect("wt a dir");
    std::fs::create_dir_all(&wt_b_root).expect("wt b dir");

    let mut contexts = WorkspaceContexts::default();
    let project_id = contexts
        .open_project(&wt_a_root, &paths)
        .expect("open project");
    let wt_a_id = contexts.projects[&project_id]
        .worktrees
        .keys()
        .next()
        .expect("main worktree")
        .clone();
    let wt_b_id = contexts
        .register_worktree(&project_id, &wt_b_root, &paths)
        .expect("register wt b");

    let active_a = contexts
        .activate(&paths, &project_id, &wt_a_id)
        .expect("activate A")
        .clone();
    let active_b = contexts
        .activate(&paths, &project_id, &wt_b_id)
        .expect("activate B")
        .clone();

    (temp, active_a, active_b)
}

fn sample_source(id: &str, name: &str, engine: DbEngine, env: EnvironmentTag) -> DataSourceConfig {
    DataSourceConfig {
        id: DataSourceId(id.to_owned()),
        name: name.to_owned(),
        engine,
        scope: ConnectionScope::Global,
        host: Some("127.0.0.1".to_owned()),
        port: engine.default_port(),
        database: Some(format!("{id}_db")),
        file_path: if engine.is_file_based() {
            Some(PathBuf::from(format!("/tmp/{id}.sqlite")))
        } else {
            None
        },
        username: Some("kova_user".to_owned()),
        environment: env,
        read_only: env == EnvironmentTag::Prod,
        ssl: SslConfig::default(),
        ssh: SshTunnelConfig::default(),
        password_storage: PasswordStorage::Keychain,
        secret_ref: SecretRef::Keychain(DataSourceId(id.to_owned())),
    }
}

fn sample_page(rows: Vec<Vec<DbValue>>, execution_ms: u64, sql: &str) -> ResultSetPage {
    ResultSetPage {
        columns: vec![
            GridColumnMeta {
                name: "id".to_owned(),
                data_type: "int8".to_owned(),
                nullable: false,
                is_primary_key: true,
                is_foreign_key: false,
                is_numeric: true,
            },
            GridColumnMeta {
                name: "status".to_owned(),
                data_type: "text".to_owned(),
                nullable: false,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            },
        ],
        rows,
        total_rows: None,
        total_is_estimate: false,
        has_more: false,
        page: 1,
        page_size: DEFAULT_PREVIEW_ROW_LIMIT,
        execution_ms,
        fetch_ms: 2,
        editability: Editability::ReadOnly {
            reason: "ad-hoc".to_owned(),
        },
        source_sql: sql.to_owned(),
    }
}

#[test]
fn two_worktrees_isolate_sql_tabs_connection_query_dirty_cursor_and_results() {
    let (_temp, active_a, active_b) = setup_two_worktrees();

    let mut editors = WorktreeEditorManager::new();
    let mut consoles: BTreeMap<WorktreeId, QueryConsoleState> = BTreeMap::new();
    let mut results: BTreeMap<WorktreeId, DatabaseResultsModel> = BTreeMap::new();

    // Worktree A: open SQL console on source A, edit query (dirty), set cursor, receive result A.
    let src_a = DataSourceId("local-pg".to_owned());
    let path_a = console_virtual_path(&src_a, 1);
    editors.activate_worktree(&active_a);
    let _tab_a = editors
        .open_sql_tab(&path_a, console_tab_title("local-pg", 1))
        .expect("open SQL console A");
    assert!(editors.set_content_snapshot(
        &path_a,
        "SELECT id, status FROM orders_a -- dirty A",
        true,
    ));
    assert!(editors.set_cursor_scroll(&path_a, CursorScrollState::new(19, 48, 0)));
    let console_a = QueryConsoleState::new(
        QueryConsoleId(1),
        Some(src_a.0.clone()),
        Some("local-pg".to_owned()),
        Some("public".to_owned()),
        SqlDialect::PostgreSql,
    )
    .with_worktree_id(Some(active_a.worktree_id.clone()));
    consoles.insert(active_a.worktree_id.clone(), console_a);

    let mut res_a = DatabaseResultsModel::new();
    res_a.apply_event(DatabaseEvent::QueryStarted {
        query_id: 101,
        console_id: Some(QueryConsoleId(1)),
        worktree_id: Some(active_a.worktree_id.clone()),
        tab_title: "Query #101".to_owned(),
        source_id: src_a.clone(),
        source_name: "local-pg".to_owned(),
        engine: DbEngine::PostgreSql,
        environment: EnvironmentTag::Dev,
        sql: "SELECT id, status FROM orders_a".to_owned(),
        editable_target: None,
        is_explain: false,
    });
    res_a.apply_event(DatabaseEvent::QuerySucceeded {
        query_id: 101,
        page: sample_page(
            vec![vec![DbValue::Int(1), DbValue::Text("wt_a_only".to_owned())]],
            12,
            "SELECT id, status FROM orders_a",
        ),
    });
    results.insert(active_a.worktree_id.clone(), res_a);

    // Switch to Worktree B: open SQL console on source B with distinct query & results.
    let src_b = DataSourceId("staging-sqlite".to_owned());
    let path_b = console_virtual_path(&src_b, 2);
    editors.activate_worktree(&active_b);
    assert_eq!(
        editors
            .active_state()
            .expect("wt B state")
            .active_tabs()
            .map(TabGroupModel::tab_count),
        Some(0),
        "Worktree A SQL tab must not leak into Worktree B"
    );
    let _tab_b = editors
        .open_sql_tab(&path_b, console_tab_title("staging-sqlite", 2))
        .expect("open SQL console B");
    assert!(editors.set_content_snapshot(&path_b, "SELECT id, status FROM orders_b", false));
    assert!(editors.set_cursor_scroll(&path_b, CursorScrollState::new(7, 0, 0)));
    let console_b = QueryConsoleState::new(
        QueryConsoleId(2),
        Some(src_b.0.clone()),
        Some("staging-sqlite".to_owned()),
        Some("main".to_owned()),
        SqlDialect::Sqlite,
    )
    .with_worktree_id(Some(active_b.worktree_id.clone()));
    consoles.insert(active_b.worktree_id.clone(), console_b);

    let mut res_b = DatabaseResultsModel::new();
    res_b.apply_event(DatabaseEvent::QueryStarted {
        query_id: 202,
        console_id: Some(QueryConsoleId(2)),
        worktree_id: Some(active_b.worktree_id.clone()),
        tab_title: "Query #202".to_owned(),
        source_id: src_b.clone(),
        source_name: "staging-sqlite".to_owned(),
        engine: DbEngine::Sqlite,
        environment: EnvironmentTag::Staging,
        sql: "SELECT id, status FROM orders_b".to_owned(),
        editable_target: None,
        is_explain: false,
    });
    res_b.apply_event(DatabaseEvent::QuerySucceeded {
        query_id: 202,
        page: sample_page(
            vec![vec![DbValue::Int(2), DbValue::Text("wt_b_only".to_owned())]],
            9,
            "SELECT id, status FROM orders_b",
        ),
    });
    results.insert(active_b.worktree_id.clone(), res_b);

    // Switch back to Worktree A -> connection, query, dirty flag, cursor, WorktreeId, and results restored.
    editors.activate_worktree(&active_a);
    let state_a = editors.active_state().expect("restored state A");
    let restored_tab = state_a
        .active_tabs()
        .expect("wt A tabs")
        .active_tab()
        .expect("active SQL tab A");
    assert_eq!(restored_tab.kind, EditorTabKind::SqlConsole);
    assert!(
        restored_tab.is_dirty,
        "SQL tab dirty state must persist across switch"
    );
    let doc_a = state_a.documents.get(&path_a).expect("restored SQL doc A");
    assert_eq!(
        doc_a.content_snapshot.as_deref(),
        Some("SELECT id, status FROM orders_a -- dirty A")
    );
    assert_eq!(doc_a.cursor_scroll.cursor_line, 19);
    assert_eq!(doc_a.cursor_scroll.cursor_column, 48);

    let restored_console_a = &consoles[&active_a.worktree_id];
    assert_eq!(restored_console_a.source_id.as_deref(), Some("local-pg"));
    assert_eq!(
        restored_console_a.worktree_id.as_ref(),
        Some(&active_a.worktree_id)
    );
    assert_ne!(
        consoles[&active_a.worktree_id].source_id,
        consoles[&active_b.worktree_id].source_id
    );

    let restored_res_a = &results[&active_a.worktree_id];
    assert_eq!(restored_res_a.active_tab().expect("tab A").query_id, 101);
    assert_eq!(
        restored_res_a
            .active_tab()
            .expect("tab A")
            .worktree_id
            .as_ref(),
        Some(&active_a.worktree_id)
    );
    assert!(!restored_res_a.has_tab(202));
    assert!(!results[&active_b.worktree_id].has_tab(101));
}

#[test]
fn cmd_enter_executes_sql_at_caret_and_grid_supports_filter_elapsed_export_100_row_cap_and_write_policy()
 {
    // 1. ⌘Enter dispatches DatabaseExecuteQuery when a SQL console tab is active.
    let mut layer = KeyDispatchLayer::new(Platform::MacOs);
    let cmd_enter =
        shortcut_stroke(&gpui::Keystroke::parse("cmd-enter").expect("cmd-enter")).expect("stroke");
    let outcome = layer.dispatch(
        cmd_enter,
        DispatchContext {
            leaf: FocusContext::EditorText,
            vim_enabled: false,
            editor_read_only: false,
            sql_console_active: true,
            diff_viewer_active: false,
        },
        Instant::now(),
    );
    assert_eq!(
        outcome,
        DispatchOutcome::Action(ShellAction::DatabaseExecuteQuery)
    );

    let sql_doc = "SELECT 1;\nSELECT id, status FROM orders WHERE status = 'open';";
    let caret = sql_doc.find("orders").expect("orders");
    let target = resolve_execution_target(sql_doc, caret, None).expect("statement target");
    let kova_core::sql_console::SqlExecutionTarget::Statement(stmt) = target else {
        panic!("expected statement target");
    };
    assert!(sql_doc[stmt.exec_range].contains("FROM orders"));

    // 2. Preview is strictly limited to 100 rows (`DEFAULT_PREVIEW_ROW_LIMIT`).
    let raw_rows: Vec<Vec<CellValue>> = (1..=150)
        .map(|i| {
            vec![
                CellValue::I64(i),
                CellValue::Text(if i % 2 == 0 { "open" } else { "closed" }.to_owned()),
            ]
        })
        .collect();
    let raw_set = QueryResultSet {
        columns: vec![
            ResultColumn {
                name: "id".to_owned(),
                type_name: "int8".to_owned(),
                nullable: false,
                is_primary_key: true,
                table_name: Some("orders".to_owned()),
            },
            ResultColumn {
                name: "status".to_owned(),
                type_name: "text".to_owned(),
                nullable: false,
                is_primary_key: false,
                table_name: Some("orders".to_owned()),
            },
        ],
        rows: raw_rows,
        rows_affected: None,
        execution_time_ms: 37,
        truncated: false,
        warnings: Vec::new(),
    };
    let page = ResultSetPage::from_query_result_set(
        raw_set,
        1,
        DEFAULT_PREVIEW_ROW_LIMIT,
        4,
        "SELECT id, status FROM orders".to_owned(),
        Editability::ReadOnly {
            reason: "preview".to_owned(),
        },
    );
    assert_eq!(page.rows.len(), 100);
    assert!(
        page.has_more,
        "truncating 150 rows to 100 must set has_more"
    );
    assert_eq!(page.execution_ms, 37);

    // 3. Reuses existing KOVA-069 grid with filters, elapsed time, and CSV/JSON export.
    let mut model = DatabaseResultsModel::new();
    model.apply_event(DatabaseEvent::QueryStarted {
        query_id: 1,
        console_id: Some(QueryConsoleId(1)),
        worktree_id: None,
        tab_title: "Query #1".to_owned(),
        source_id: DataSourceId("dev-pg".to_owned()),
        source_name: "dev-pg".to_owned(),
        engine: DbEngine::PostgreSql,
        environment: EnvironmentTag::Dev,
        sql: "SELECT id, status FROM orders".to_owned(),
        editable_target: None,
        is_explain: false,
    });
    model.apply_event(DatabaseEvent::QuerySucceeded { query_id: 1, page });

    let grid = model.active_grid_mut().expect("active grid");
    grid.filter.input = kova_ui::controls::TextInputState::new("status:open");
    grid.rebuild_view_indices();
    assert_eq!(grid.visible_rows.len(), 50);

    let (cols, filtered_rows) = grid.export_scope_rows(ExportScope::FilteredRows);
    let refs: Vec<&[DbValue]> = filtered_rows.iter().map(Vec::as_slice).collect();
    let csv = export_csv(
        &cols,
        &refs,
        &ExportOptions {
            format: ExportFormat::Csv,
            scope: ExportScope::FilteredRows,
            ..ExportOptions::default()
        },
    );
    let json = export_json(&cols, &refs, false);
    assert!(csv.starts_with("id,status\r\n"));
    assert!(csv.contains(",open\r\n"));
    assert!(!csv.contains(",closed\r\n"));
    assert!(json.contains("\"status\":\"open\""));

    // 4. KOVA-107 write policy enforced: PROD/read-only blocks writes, allows SELECT & EXPLAIN.
    let prod = sample_source(
        "prod-pg",
        "Prod Orders",
        DbEngine::PostgreSql,
        EnvironmentTag::Prod,
    );
    assert!(prod.effective_read_only());
    assert!(ensure_read_only_sql(prod.effective_read_only(), "SELECT * FROM orders").is_ok());
    let explain_sql = wrap_explain_sql("SELECT * FROM orders", DatabaseDialect::Postgres);
    assert!(is_explain_sql(&explain_sql));
    assert!(ensure_read_only_sql(prod.effective_read_only(), &explain_sql).is_ok());
    assert!(ensure_read_only_sql(prod.effective_read_only(), "DELETE FROM orders").is_err());
    assert!(
        ensure_read_only_sql(prod.effective_read_only(), "UPDATE orders SET status = 'x'").is_err()
    );
}

#[test]
fn send_to_agent_packages_selected_result_and_explain_without_at_db_and_redacts_all_secrets() {
    let (_temp, active_a, _active_b) = setup_two_worktrees();

    // Source config with accidental secret in display name to verify source config redaction.
    let mut prod_cfg = sample_source(
        "prod-pg",
        "Prod postgresql://admin:SuperSecretConnPw@pg.internal:5432/orders",
        DbEngine::PostgreSql,
        EnvironmentTag::Prod,
    );
    prod_cfg.host = Some("pg.internal".to_owned());

    // SQL containing secrets in WHERE comparison, INSERT VALUES, and Bearer token.
    let secret_sql = "INSERT INTO users (email, password, api_key) VALUES ('alice@example.com', 'Hunter2InsertSecret', 'sk_live_InsertKey999999'); \
                      SELECT id, email, password_hash, notes FROM users WHERE \"api_key\" = 'TopSecretWhereKey123'";
    let (clean_sql, sql_redactions) = redact_sql_values(secret_sql);
    assert!(sql_redactions >= 3);
    assert!(!clean_sql.contains("Hunter2InsertSecret"));
    assert!(!clean_sql.contains("sk_live_InsertKey999999"));
    assert!(!clean_sql.contains("TopSecretWhereKey123"));
    assert!(clean_sql.contains("alice@example.com"));

    // Build a DB Results tab with secret-named columns and embedded bearer token in output.
    let mut results = DatabaseResultsModel::new();
    results.apply_event(DatabaseEvent::QueryStarted {
        query_id: 55,
        console_id: Some(QueryConsoleId(1)),
        worktree_id: Some(active_a.worktree_id.clone()),
        tab_title: "Query #55".to_owned(),
        source_id: prod_cfg.id.clone(),
        source_name: prod_cfg.name.clone(),
        engine: DbEngine::PostgreSql,
        environment: EnvironmentTag::Prod,
        sql: secret_sql.to_owned(),
        editable_target: None,
        is_explain: false,
    });
    results.apply_event(DatabaseEvent::QuerySucceeded {
        query_id: 55,
        page: ResultSetPage {
            columns: vec![
                GridColumnMeta {
                    name: "id".to_owned(),
                    data_type: "int8".to_owned(),
                    nullable: false,
                    is_primary_key: true,
                    is_foreign_key: false,
                    is_numeric: true,
                },
                GridColumnMeta {
                    name: "password_hash".to_owned(),
                    data_type: "text".to_owned(),
                    nullable: false,
                    is_primary_key: false,
                    is_foreign_key: false,
                    is_numeric: false,
                },
                GridColumnMeta {
                    name: "notes".to_owned(),
                    data_type: "text".to_owned(),
                    nullable: true,
                    is_primary_key: false,
                    is_foreign_key: false,
                    is_numeric: false,
                },
            ],
            rows: vec![
                vec![
                    DbValue::Int(1),
                    DbValue::Text("bcrypt$RealHashValue1".to_owned()),
                    DbValue::Text(
                        "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.SigSecret123"
                            .to_owned(),
                    ),
                ],
                vec![
                    DbValue::Int(2),
                    DbValue::Text("bcrypt$RealHashValue2".to_owned()),
                    DbValue::Text("normal row".to_owned()),
                ],
            ],
            total_rows: Some(2),
            total_is_estimate: false,
            has_more: false,
            page: 1,
            page_size: DEFAULT_PREVIEW_ROW_LIMIT,
            execution_ms: 18,
            fetch_ms: 1,
            editability: Editability::ReadOnly {
                reason: "PROD".to_owned(),
            },
            source_sql: secret_sql.to_owned(),
        },
    });

    // Select only row 0 across columns 0..=2 and verify only the selected row is packaged.
    {
        let grid = results.active_grid_mut().expect("active grid");
        grid.selection.select_cell(0, 0, false);
        grid.selection.select_cell(0, 2, true);
    }
    let selected_tab = results.active_tab().expect("active result tab");
    let selected_payload = build_db_result_agent_payload(
        active_a.project_id.clone(),
        active_a.worktree_id.clone(),
        selected_tab,
        Some(&prod_cfg),
    );
    assert_eq!(selected_payload.included_row_count, 1);
    assert!(!selected_payload.formatted_prompt.contains("normal row"));
    assert!(
        !selected_payload
            .formatted_prompt
            .contains("bcrypt$RealHashValue1")
    );

    // Reset selection to single cell so full filtered rows are packaged.
    {
        let grid = results.active_grid_mut().expect("active grid");
        grid.selection.select_cell(0, 0, false);
    }

    let tab = results.active_tab().expect("active result tab");
    let payload = build_db_result_agent_payload(
        active_a.project_id.clone(),
        active_a.worktree_id.clone(),
        tab,
        Some(&prod_cfg),
    );
    assert_eq!(payload.kind, DbResultAgentKind::QueryResult);
    assert_eq!(payload.worktree_id, active_a.worktree_id);
    assert_eq!(payload.elapsed_ms, 18);
    assert!(!payload.formatted_prompt.contains("@db"));
    assert!(!payload.formatted_prompt.contains("SuperSecretConnPw"));
    assert!(!payload.formatted_prompt.contains("Hunter2InsertSecret"));
    assert!(!payload.formatted_prompt.contains("sk_live_InsertKey999999"));
    assert!(!payload.formatted_prompt.contains("TopSecretWhereKey123"));
    assert!(!payload.formatted_prompt.contains("bcrypt$RealHashValue1"));
    assert!(!payload.formatted_prompt.contains("SigSecret123"));
    assert!(payload.formatted_prompt.contains("[REDACTED]"));
    assert!(payload.redaction_count >= 5);

    // Custom Debug never leaks raw SQL or prompt text.
    let dbg = format!("{payload:?}");
    assert!(!dbg.contains("alice@example.com"));
    assert!(!dbg.contains("SuperSecretConnPw"));

    // EXPLAIN output packaging & redaction.
    let explain_sql = wrap_explain_sql(
        "SELECT * FROM users WHERE password = 'ExplainPasswordSecret'",
        DatabaseDialect::Sqlite,
    );
    assert!(explain_sql.starts_with("EXPLAIN QUERY PLAN "));

    results.apply_event(DatabaseEvent::QueryStarted {
        query_id: 56,
        console_id: Some(QueryConsoleId(1)),
        worktree_id: Some(active_a.worktree_id.clone()),
        tab_title: "EXPLAIN #56".to_owned(),
        source_id: prod_cfg.id.clone(),
        source_name: prod_cfg.name.clone(),
        engine: DbEngine::Sqlite,
        environment: EnvironmentTag::Prod,
        sql: explain_sql.clone(),
        editable_target: None,
        is_explain: true,
    });
    results.apply_event(DatabaseEvent::QuerySucceeded {
        query_id: 56,
        page: ResultSetPage {
            columns: vec![GridColumnMeta {
                name: "QUERY PLAN".to_owned(),
                data_type: "text".to_owned(),
                nullable: false,
                is_primary_key: false,
                is_foreign_key: false,
                is_numeric: false,
            }],
            rows: vec![vec![DbValue::Text(
                "SEARCH users USING INDEX idx_pwd (password='ExplainPasswordSecret' AND \"api_key\" = 'ExplainQuotedSecret')"
                    .to_owned(),
            )]],
            total_rows: Some(1),
            total_is_estimate: false,
            has_more: false,
            page: 1,
            page_size: DEFAULT_PREVIEW_ROW_LIMIT,
            execution_ms: 4,
            fetch_ms: 1,
            editability: Editability::ReadOnly {
                reason: "EXPLAIN".to_owned(),
            },
            source_sql: explain_sql,
        },
    });
    let explain_tab = results.active_tab().expect("active explain tab");
    assert!(explain_tab.is_explain);
    assert!(matches!(explain_tab.outcome, QueryOutcome::Rows(_)));

    let explain_payload = build_db_result_agent_payload(
        active_a.project_id,
        active_a.worktree_id,
        explain_tab,
        Some(&prod_cfg),
    );
    assert_eq!(explain_payload.kind, DbResultAgentKind::ExplainPlan);
    assert!(!explain_payload.formatted_prompt.contains("@db"));
    assert!(
        explain_payload
            .formatted_prompt
            .contains("Query Plan (EXPLAIN)")
    );
    assert!(
        explain_payload
            .formatted_prompt
            .contains("SEARCH users USING INDEX")
    );
    assert!(
        !explain_payload
            .formatted_prompt
            .contains("ExplainPasswordSecret")
    );
    assert!(
        !explain_payload
            .formatted_prompt
            .contains("ExplainQuotedSecret")
    );
    assert!(
        !explain_payload
            .formatted_prompt
            .contains("SuperSecretConnPw")
    );
}

#[test]
fn payload_respects_project_and_worktree_identity() {
    let (_temp, active_a, _active_b) = setup_two_worktrees();
    let pid_a = active_a.project_id;
    let wt_a = active_a.worktree_id;
    let mut results = DatabaseResultsModel::new();
    results.apply_event(DatabaseEvent::QueryStarted {
        query_id: 1,
        console_id: None,
        worktree_id: Some(wt_a.clone()),
        tab_title: "Query #1".to_owned(),
        source_id: DataSourceId("local".to_owned()),
        source_name: "local".to_owned(),
        engine: DbEngine::Sqlite,
        environment: EnvironmentTag::Dev,
        sql: "SELECT 1".to_owned(),
        editable_target: None,
        is_explain: false,
    });
    let tab = results.active_tab().expect("tab");
    let payload = build_db_result_agent_payload(pid_a.clone(), wt_a.clone(), tab, None);
    assert_eq!(payload.project_id, pid_a);
    assert_eq!(payload.worktree_id, wt_a);
}
