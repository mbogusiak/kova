//! Integration tests for the SQL Query Console (`KOVA-068`):
//!
//! - Virtual console URI detection (`kova-console://...`, `.sql`, `.ddl`, `.psql`, `.hql`)
//! - `DatabaseExplorerModel` → `SqlSchemaCatalog` conversion & alias dot completion
//! - Gutter `▶` `EntryPointKind::SqlStatement` mapping & `RunEntryPointRequested`
//! - Keymap dispatch (`cmd+enter` / `ctrl+enter` gated by `sql_console_active`, `cmd+alt+e` / `ctrl+alt+e`)
//! - `QueryConsoleState` lifecycle, `QueryHistoryStore` / `QueryHistoryOverlay` navigation, and
//!   `EditorState::replace_byte_span` for history `Replace & Run`.

#![allow(
    clippy::expect_used,
    reason = "integration test harness aborts on invalid test fixtures"
)]

use std::path::{Path, PathBuf};
use std::time::Instant;

use kova_core::completion::CompletionTriggerKind;
use kova_core::navigation::SourceLanguageKind;
use kova_core::sql_console::{
    QueryConsoleId, QueryConsoleState, QueryHistoryStore, QueryOutcome, SqlDialect,
    TransactionMode, resolve_execution_target, resolve_sql_completion, statement_at_cursor,
};
use kova_core::{FocusContext, Platform};
use kova_syntax::{EntryPointKind, GutterIconRole, detect_language};
use kova_theme::SyntaxLanguage;
use kova_ui::database::console::{
    HistoryKeyOutcome, QueryHistoryOverlay, build_sql_catalog, console_tab_title,
    console_virtual_path, sql_entry_points,
};
use kova_ui::database::{
    ColumnMeta, ConnectionStatus, DataSourceConfig, DataSourceId, DataSourceSummary, DatabaseEvent,
    DatabaseExplorerModel, DbEngine, EnvironmentTag, ForeignKeyRef, FunctionMeta, LoadState,
    PasswordStorage, SchemaMeta, SchemaObjects, SecretRef, SshTunnelConfig, SslConfig, TableMeta,
    ViewMeta,
};
use kova_ui::dock::{PaneId, TabId};
use kova_ui::editor::state::EditorState;
use kova_ui::editor::syntax::RunEntryPointRequested;
use kova_ui::keymap::{
    DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction, shortcut_stroke,
};

fn ks(source: &str) -> gpui::Keystroke {
    gpui::Keystroke::parse(source).expect("valid keystroke")
}

fn sample_explorer() -> DatabaseExplorerModel {
    let mut explorer = DatabaseExplorerModel::new();
    let src_id = DataSourceId("pg-orders".to_owned());
    explorer.set_sources(vec![DataSourceSummary {
        config: DataSourceConfig {
            id: src_id.clone(),
            name: "prod-orders-pg".to_owned(),
            engine: DbEngine::PostgreSql,
            scope: kova_ui::database::ConnectionScope::Global,
            host: Some("127.0.0.1".to_owned()),
            port: Some(5432),
            database: Some("orders".to_owned()),
            file_path: None,
            username: Some("postgres".to_owned()),
            environment: EnvironmentTag::Prod,
            read_only: false,
            ssl: SslConfig::default(),
            ssh: SshTunnelConfig::default(),
            password_storage: PasswordStorage::Prompt,
            secret_ref: SecretRef::Prompt,
        },
        status: ConnectionStatus::Connected {
            server_version: Some("16.4".to_owned()),
        },
    }]);
    explorer.apply_event(DatabaseEvent::SchemasLoaded {
        source_id: src_id,
        schemas: vec![SchemaMeta {
            name: "public".to_owned(),
            objects_state: LoadState::Loaded(SchemaObjects {
                tables: vec![TableMeta {
                    schema: "public".to_owned(),
                    name: "orders".to_owned(),
                    estimated_rows: Some(42),
                    columns_state: LoadState::Loaded(vec![
                        ColumnMeta {
                            name: "id".to_owned(),
                            data_type: "uuid".to_owned(),
                            nullable: false,
                            default_expr: None,
                            is_primary_key: true,
                            foreign_key: None,
                            ordinal_position: 1,
                        },
                        ColumnMeta {
                            name: "customer_id".to_owned(),
                            data_type: "uuid".to_owned(),
                            nullable: false,
                            default_expr: None,
                            is_primary_key: false,
                            foreign_key: Some(ForeignKeyRef {
                                constraint_name: None,
                                target_schema: "public".to_owned(),
                                target_table: "customers".to_owned(),
                                target_column: "id".to_owned(),
                                on_delete: None,
                                on_update: None,
                            }),
                            ordinal_position: 2,
                        },
                    ]),
                }],
                views: vec![ViewMeta {
                    schema: "public".to_owned(),
                    name: "recent_orders".to_owned(),
                    columns_state: LoadState::Loaded(Vec::new()),
                }],
                indexes: Vec::new(),
                sequences: Vec::new(),
                functions: vec![FunctionMeta {
                    schema: "public".to_owned(),
                    name: "order_total".to_owned(),
                    args_signature: "uuid".to_owned(),
                    return_type: "numeric".to_owned(),
                    is_procedure: false,
                }],
            }),
        }],
    });
    explorer
}

#[test]
fn virtual_console_uris_and_sql_extensions_resolve_sql_language() {
    let source_id = DataSourceId("pg-orders".to_owned());
    let uri = console_virtual_path(&source_id, 1);
    assert_eq!(uri, PathBuf::from("kova-console://pg-orders/1.sql"));
    assert_eq!(SourceLanguageKind::from_path(&uri), SourceLanguageKind::Sql);
    assert_eq!(detect_language(&uri), Some(SyntaxLanguage::Sql));
    assert_eq!(
        console_tab_title("prod-orders-pg", 1),
        "console [prod-orders-pg]"
    );
    assert_eq!(
        console_tab_title("local-sqlite", 2),
        "console_2 [local-sqlite]"
    );

    for ext in ["query.sql", "V1__init.ddl", "func.psql", "etl.hql"] {
        let p = Path::new(ext);
        assert_eq!(SourceLanguageKind::from_path(p), SourceLanguageKind::Sql);
        assert_eq!(detect_language(p), Some(SyntaxLanguage::Sql));
    }
}

#[test]
fn explorer_catalog_powers_sql_completion_and_gutter_entry_points() {
    let explorer = sample_explorer();
    let src_id = DataSourceId("pg-orders".to_owned());
    let catalog = build_sql_catalog(&explorer, &src_id, Some("public"));

    let sql = "-- fetch customer\nSELECT o.cu FROM orders o;\nSELECT 1;";
    let cursor = sql.find("o.cu").expect("prefix") + "o.cu".len();
    let completion = resolve_sql_completion(sql, cursor, &catalog, CompletionTriggerKind::Invoked)
        .expect("SQL completion result");
    assert_eq!(completion.prefix, "cu");
    assert!(
        completion
            .proposals
            .iter()
            .any(|p| p.label == "customer_id" && p.return_type.as_deref() == Some("uuid [FK]"))
    );

    let entry_points = sql_entry_points(sql);
    assert_eq!(entry_points.len(), 2);
    assert_eq!(entry_points[0].kind, EntryPointKind::SqlStatement);
    assert_eq!(entry_points[0].icon_role, GutterIconRole::Run);
    assert_eq!(entry_points[0].line, 1);
    assert_eq!(entry_points[1].line, 2);

    let req = RunEntryPointRequested::from_entry_point(
        &entry_points[0],
        Some(console_virtual_path(&src_id, 1)),
    );
    assert!(req.log_line().contains("SQL statement:"));
}

#[test]
fn keymap_gates_execute_query_on_sql_console_active_and_routes_history() {
    let now = Instant::now();
    for (platform, run_key, history_key) in [
        (Platform::MacOs, "cmd-enter", "cmd-alt-e"),
        (Platform::Linux, "ctrl-enter", "ctrl-alt-e"),
    ] {
        let mut layer = KeyDispatchLayer::new(platform);
        let sql_ctx = DispatchContext {
            leaf: FocusContext::EditorText,
            vim_enabled: false,
            editor_read_only: false,
            sql_console_active: true,
            diff_viewer_active: false,
        };
        let java_ctx = DispatchContext {
            leaf: FocusContext::EditorText,
            vim_enabled: false,
            editor_read_only: false,
            sql_console_active: false,
            diff_viewer_active: false,
        };

        assert_eq!(
            layer.dispatch(shortcut_stroke(&ks(run_key)).expect("stroke"), sql_ctx, now),
            DispatchOutcome::Action(ShellAction::DatabaseExecuteQuery)
        );
        assert_eq!(
            layer.dispatch(
                shortcut_stroke(&ks(run_key)).expect("stroke"),
                java_ctx,
                now
            ),
            DispatchOutcome::Unhandled
        );
        assert_eq!(
            layer.dispatch(
                shortcut_stroke(&ks(history_key)).expect("stroke"),
                java_ctx,
                now
            ),
            DispatchOutcome::Action(ShellAction::DatabaseShowHistory)
        );
    }
}

#[test]
fn replace_and_run_history_flow_replaces_statement_at_caret_cleanly() {
    let mut state = EditorState::from_text("SELECT 1;\nSELECT * FROM old_tbl;\nSELECT 3;");
    let caret = state
        .snapshot()
        .text()
        .find("old_tbl")
        .expect("second statement");
    state.set_caret(caret);

    let text = state.snapshot().text();
    let stmt = statement_at_cursor(&text, state.primary_head()).expect("statement at caret");
    assert!(state.replace_byte_span(stmt.exec_range, "SELECT * FROM orders"));
    assert_eq!(
        state.snapshot().text(),
        "SELECT 1;\nSELECT * FROM orders;\nSELECT 3;"
    );

    let target = resolve_execution_target(&state.snapshot().text(), state.primary_head(), None);
    assert!(target.is_some());

    let mut console = QueryConsoleState::new(
        QueryConsoleId(1),
        Some("pg-orders".to_owned()),
        Some("prod-orders-pg".to_owned()),
        Some("public".to_owned()),
        SqlDialect::PostgreSql,
    );
    assert_eq!(console.toggle_tx_mode(), TransactionMode::Manual);
    console.apply_started(7);
    assert!(console.apply_finished(7, 12, Some(3)));
    assert!(console.in_transaction);
    assert_eq!(console.status_label(None), "✓ 3 rows · 12 ms");

    let mut store = QueryHistoryStore::new();
    let hist_id = store.record(
        "pg-orders",
        "prod-orders-pg",
        Some("public".to_owned()),
        "SELECT * FROM orders",
        1_000,
        12,
        QueryOutcome::Succeeded { row_count: Some(3) },
    );
    let mut overlay = QueryHistoryOverlay::new();
    overlay.open_for(PaneId(1), TabId(1), Some("pg-orders".to_owned()), &store);
    assert_eq!(
        overlay.handle_key(&ks("enter"), &store),
        HistoryKeyOutcome::PasteSelected(hist_id)
    );
}
