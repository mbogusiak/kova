//! Async database command dispatcher bridging `WorkspaceShell` (`DatabaseCommand` / `DatabaseEvent`)
//! to the isolated `kova_tools::db::DatabaseEngine` (`kova-db-worker`).
//!
//! Keeps driver RAM at `0 B` at startup: `DatabaseEngine` starts in `Dormant` state,
//! initial profile loading only reads `databases.toml`, and `kova-db-worker` is spawned
//! lazily on the first connection test, connect, introspection, or query execution.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use kova_config::{
    ConnectionProfile, EnvironmentTag as ConfigEnvironmentTag,
    PasswordStorage as ConfigPasswordStorage, PoolConfig, SshAuthMethod as ConfigSshAuthMethod,
    SshTunnelConfig as ConfigSshTunnelConfig, SslConfig as ConfigSslConfig,
    SslMode as ConfigSslMode,
};
use kova_tools::db::{
    ColumnInfo, ConnectionSecrets, DatabaseEngine, DatabaseSession, DbError,
    DbObjectKind as ToolsDbObjectKind, FunctionKind, QueryCancelHandle, SchemaInfo,
    ensure_read_only_sql, is_explain_sql,
};
use kova_ui::database::{DdlAgentPayload, TransactionMode, to_tools_tx_mode};
use kova_ui::{
    ColumnMeta, ConnectionStatus, ConnectionTestError, ConnectionTestSuccess, DataSourceConfig,
    DataSourceId, DataSourceSecrets, DataSourceSummary, DatabaseCommand, DatabaseCommandSink,
    DatabaseEvent, DbEngine, DbObjectKind, DmlCommitSuccess, Editability, EditableTableRef,
    EnvironmentTag, ExportFormat, ExportOptions, ForeignKeyRef, FunctionMeta, IndexMeta, LoadState,
    ParameterizedStatement, PasswordStorage, QueryConsoleId, RefreshScope, ResultSetPage,
    SchemaMeta, SchemaObjects, SequenceMeta, SortSpec, SqlErrorInfo, SshAuthMethod, SslMode,
    TableMeta, ViewMeta, export_rows, write_export_to_path,
};
use tokio::runtime::Handle;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::AppEvent;
use crate::db_console;

const EXPORT_MAX_ROWS: usize = 50_000;
const INITIAL_HOST_QUERY_ID: u64 = 1_000_000_000;

struct DatabaseRuntimeState {
    engine: Arc<DatabaseEngine>,
    events: mpsc::UnboundedSender<AppEvent>,
    test_cancels: Mutex<HashMap<u64, QueryCancelHandle>>,
    query_cancels: Mutex<HashMap<u64, QueryCancelHandle>>,
    console_sessions: AsyncMutex<HashMap<QueryConsoleId, (DataSourceId, DatabaseSession)>>,
    next_query_id: AtomicU64,
}

impl DatabaseRuntimeState {
    fn new(engine: Arc<DatabaseEngine>, events: mpsc::UnboundedSender<AppEvent>) -> Self {
        Self {
            engine,
            events,
            test_cancels: Mutex::new(HashMap::new()),
            query_cancels: Mutex::new(HashMap::new()),
            console_sessions: AsyncMutex::new(HashMap::new()),
            next_query_id: AtomicU64::new(INITIAL_HOST_QUERY_ID),
        }
    }

    fn emit(&self, event: DatabaseEvent) {
        drop(self.events.send(AppEvent::Database(event)));
    }

    fn alloc_query_id(&self) -> u64 {
        self.next_query_id.fetch_add(1, Ordering::Relaxed)
    }

    fn register_test_cancel(&self, request_id: u64, handle: QueryCancelHandle) {
        if let Ok(mut guard) = self.test_cancels.lock() {
            guard.insert(request_id, handle);
        }
    }

    fn take_test_cancel(&self, request_id: u64) -> Option<QueryCancelHandle> {
        self.test_cancels
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&request_id))
    }

    fn register_query_cancel(&self, query_id: u64, handle: QueryCancelHandle) {
        if let Ok(mut guard) = self.query_cancels.lock() {
            guard.insert(query_id, handle);
        }
    }

    fn take_query_cancel(&self, query_id: u64) -> Option<QueryCancelHandle> {
        self.query_cancels
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&query_id))
    }

    async fn emit_saved_sources(&self) {
        let profiles = self.engine.profiles().await;
        let summaries = profiles
            .iter()
            .map(|profile| DataSourceSummary {
                config: DataSourceConfig::from_connection_profile(profile),
                status: ConnectionStatus::Disconnected,
            })
            .collect();
        self.emit(DatabaseEvent::DataSourcesLoaded(summaries));
    }
}

/// Builds a [`DatabaseCommandSink`] connected to `engine` and immediately seeds the shell
/// with saved profiles from `databases.toml` (without spawning `kova-db-worker`).
#[must_use]
pub fn database_command_sink(
    engine: Arc<DatabaseEngine>,
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
) -> DatabaseCommandSink {
    let state = Arc::new(DatabaseRuntimeState::new(engine, events));

    let seed_state = Arc::clone(&state);
    runtime.spawn(async move {
        seed_state.emit_saved_sources().await;
    });

    Arc::new(move |command| {
        let state = Arc::clone(&state);
        runtime.spawn(async move {
            handle_command(state, command).await;
        });
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "central match table dispatching all DatabaseCommand variants"
)]
async fn handle_command(state: Arc<DatabaseRuntimeState>, command: DatabaseCommand) {
    match command {
        DatabaseCommand::TestConnection {
            request_id,
            config,
            secrets,
        } => handle_test_connection(&state, request_id, &config, &secrets).await,
        DatabaseCommand::CancelTestConnection { request_id } => {
            if let Some(cancel) = state.take_test_cancel(request_id) {
                cancel.cancel();
            }
        }
        DatabaseCommand::SaveDataSource {
            config,
            secrets,
            is_edit,
        } => handle_save_data_source(&state, &config, &secrets, is_edit).await,
        DatabaseCommand::RemoveDataSource(source_id) => {
            handle_remove_data_source(&state, &source_id).await;
        }
        DatabaseCommand::Connect(source_id) => {
            connect_and_load_schemas(&state, &source_id).await;
        }
        DatabaseCommand::Disconnect(source_id) => {
            state.engine.invalidate_profile(source_id.as_str()).await;
            state.emit(DatabaseEvent::ConnectionStatusChanged {
                source_id,
                status: ConnectionStatus::Disconnected,
            });
        }
        DatabaseCommand::Refresh { source_id, scope } => {
            handle_refresh(&state, &source_id, &scope).await;
        }
        DatabaseCommand::JumpToData {
            source_id,
            schema,
            table,
            limit,
        } => handle_jump_to_data(&state, &source_id, schema.as_deref(), &table, limit).await,
        DatabaseCommand::ExecuteSql { .. } => handle_execute_sql(&state, &command).await,
        DatabaseCommand::CancelQuery { query_id } => {
            if let Some(cancel) = state.take_query_cancel(query_id) {
                cancel.cancel();
            }
        }
        DatabaseCommand::FetchPage {
            query_id,
            source_id,
            base_sql,
            page,
            page_size,
            sort,
            server_filter,
        } => {
            handle_fetch_page(
                &state,
                query_id,
                &source_id,
                &base_sql,
                page,
                page_size,
                &sort,
                server_filter.as_deref(),
            )
            .await;
        }
        DatabaseCommand::SubmitChanges {
            batch_id,
            query_id,
            source_id,
            statements,
        } => handle_submit_changes(&state, batch_id, query_id, &source_id, &statements).await,
        DatabaseCommand::GenerateDdl {
            source_id,
            object_kind,
            schema,
            name,
        } => handle_generate_ddl(&state, &source_id, object_kind, schema.as_deref(), &name).await,
        DatabaseCommand::SendDdlToAgent {
            source_id,
            object_kind,
            schema,
            name,
            project_id,
            worktree_id,
        } => {
            handle_send_ddl_to_agent(
                &state,
                &source_id,
                object_kind,
                schema.as_deref(),
                &name,
                project_id,
                worktree_id,
            )
            .await;
        }
        DatabaseCommand::SelectProjectDataSource {
            project_id,
            source_id,
        } => {
            drop(
                state
                    .engine
                    .set_selected_profile_for_project(
                        project_id.as_str(),
                        source_id.as_ref().map(DataSourceId::as_str),
                    )
                    .await,
            );
        }
        DatabaseCommand::SetTransactionMode {
            console_id,
            source_id,
            mode,
        } => handle_set_transaction_mode(&state, console_id, &source_id, mode).await,
        DatabaseCommand::CommitTransaction {
            console_id,
            source_id,
        } => handle_commit_transaction(&state, console_id, &source_id).await,
        DatabaseCommand::RollbackTransaction {
            console_id,
            source_id,
        } => handle_rollback_transaction(&state, console_id, &source_id).await,
        DatabaseCommand::ExportToFile {
            query_id,
            source_id,
            base_sql,
            sort,
            server_filter,
            format,
            path,
        } => {
            handle_export_to_file(
                &state,
                query_id,
                &source_id,
                &base_sql,
                &sort,
                server_filter.as_deref(),
                format,
                &path,
            )
            .await;
        }
        DatabaseCommand::OpenQueryConsole { .. } => {}
    }
}

async fn handle_test_connection(
    state: &DatabaseRuntimeState,
    request_id: u64,
    config: &DataSourceConfig,
    secrets: &DataSourceSecrets,
) {
    let profile = to_connection_profile(config);
    let tool_secrets = to_connection_secrets(secrets);
    let secrets_override = (!secrets.is_empty()).then_some(&tool_secrets);
    let cancel = QueryCancelHandle::new();
    state.register_test_cancel(request_id, cancel.clone());

    let result = state
        .engine
        .test_connection_for_profile(&profile, secrets_override, &cancel)
        .await;
    drop(state.take_test_cancel(request_id));

    let outcome = match result {
        Ok(ok) => Ok(ConnectionTestSuccess {
            server_version: ok.server_version,
            latency_ms: ok.latency_ms,
        }),
        Err(err) => Err(db_error_to_test_error(&err)),
    };
    state.emit(DatabaseEvent::TestConnectionResult {
        request_id,
        outcome,
    });
}

async fn handle_save_data_source(
    state: &DatabaseRuntimeState,
    config: &DataSourceConfig,
    secrets: &DataSourceSecrets,
    is_edit: bool,
) {
    let profile = to_connection_profile(config);
    let tool_secrets = to_connection_secrets(secrets);
    // Preserve existing stored credentials when editing without re-entering a password.
    let secrets_arg = if is_edit && secrets.is_empty() {
        None
    } else {
        Some(&tool_secrets)
    };

    if let Err(err) = state.engine.upsert_profile(&profile, secrets_arg).await {
        state.emit(DatabaseEvent::ConnectionStatusChanged {
            source_id: config.id.clone(),
            status: ConnectionStatus::Error(err.to_string()),
        });
        return;
    }

    connect_and_load_schemas(state, &config.id).await;
}

async fn handle_remove_data_source(state: &DatabaseRuntimeState, source_id: &DataSourceId) {
    drop(state.engine.remove_profile(source_id.as_str()).await);
    state.emit_saved_sources().await;
}

async fn connect_and_load_schemas(state: &DatabaseRuntimeState, source_id: &DataSourceId) {
    state.emit(DatabaseEvent::ConnectionStatusChanged {
        source_id: source_id.clone(),
        status: ConnectionStatus::Connecting,
    });

    let Some(profile) = state.engine.profile(source_id.as_str()).await else {
        state.emit(DatabaseEvent::ConnectionStatusChanged {
            source_id: source_id.clone(),
            status: ConnectionStatus::Error(format!(
                "Data source `{}` is not saved",
                source_id.as_str()
            )),
        });
        return;
    };

    let cancel = QueryCancelHandle::new();
    let server_version = match state
        .engine
        .test_connection_for_profile(&profile, None, &cancel)
        .await
    {
        Ok(ok) => ok.server_version,
        Err(err) => {
            state.emit(DatabaseEvent::ConnectionStatusChanged {
                source_id: source_id.clone(),
                status: ConnectionStatus::Error(err.to_string()),
            });
            return;
        }
    };

    match state
        .engine
        .list_schemas(source_id.as_str(), None, &cancel)
        .await
    {
        Ok(names) => {
            state.emit(DatabaseEvent::ConnectionStatusChanged {
                source_id: source_id.clone(),
                status: ConnectionStatus::Connected { server_version },
            });
            let schemas = names
                .into_iter()
                .map(|name| SchemaMeta {
                    name,
                    objects_state: LoadState::NotLoaded,
                })
                .collect();
            state.emit(DatabaseEvent::SchemasLoaded {
                source_id: source_id.clone(),
                schemas,
            });
        }
        Err(err) => {
            state.emit(DatabaseEvent::ConnectionStatusChanged {
                source_id: source_id.clone(),
                status: ConnectionStatus::Error(err.to_string()),
            });
        }
    }
}

async fn handle_refresh(
    state: &DatabaseRuntimeState,
    source_id: &DataSourceId,
    scope: &RefreshScope,
) {
    let cancel = QueryCancelHandle::new();
    match scope {
        RefreshScope::Source => connect_and_load_schemas(state, source_id).await,
        RefreshScope::Schema(schema) => {
            match state
                .engine
                .introspect_schema(source_id.as_str(), schema, None, &cancel)
                .await
            {
                Ok(info) => {
                    state.emit(DatabaseEvent::SchemaObjectsLoaded {
                        source_id: source_id.clone(),
                        schema: schema.clone(),
                        objects: to_schema_objects(info),
                    });
                }
                Err(err) => {
                    state.emit(DatabaseEvent::ConnectionStatusChanged {
                        source_id: source_id.clone(),
                        status: ConnectionStatus::Error(err.to_string()),
                    });
                }
            }
        }
        RefreshScope::Table { schema, table } => {
            match state
                .engine
                .introspect_table_columns(source_id.as_str(), schema, table, None, &cancel)
                .await
            {
                Ok((columns, _, _)) => {
                    state.emit(DatabaseEvent::TableColumnsLoaded {
                        source_id: source_id.clone(),
                        schema: schema.clone(),
                        table: table.clone(),
                        columns: columns.into_iter().map(to_column_meta).collect(),
                    });
                }
                Err(err) => {
                    state.emit(DatabaseEvent::ConnectionStatusChanged {
                        source_id: source_id.clone(),
                        status: ConnectionStatus::Error(err.to_string()),
                    });
                }
            }
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "coordinates PK lookup, QueryStarted emission, execution, and result mapping for JumpToData"
)]
async fn handle_jump_to_data(
    state: &DatabaseRuntimeState,
    source_id: &DataSourceId,
    schema: Option<&str>,
    table: &str,
    limit: usize,
) {
    let query_id = state.alloc_query_id();
    let effective_limit = limit.max(1);
    let Some(profile) = state.engine.profile(source_id.as_str()).await else {
        let err = DbError::query(format!("Data source `{}` not found", source_id.0));
        state.emit(DatabaseEvent::QueryFailed {
            query_id,
            console_id: None,
            error: SqlErrorInfo::from_db_error(&err, format!("SELECT * FROM {table}"), 0),
        });
        return;
    };

    let ui_engine = DbEngine::from_dialect(profile.dialect);
    let ui_env = EnvironmentTag::from(profile.environment);
    let source_name = if profile.name.trim().is_empty() {
        profile.id.clone()
    } else {
        profile.name.clone()
    };
    let qualified = ui_engine.format_qualified_name(schema, table);
    let sql = format!("SELECT * FROM {qualified} LIMIT {effective_limit}");
    let tab_title = match schema.filter(|s| !s.is_empty()) {
        Some(s) => format!("{s}.{table}"),
        None => table.to_owned(),
    };

    let cancel = QueryCancelHandle::new();
    state.register_query_cancel(query_id, cancel.clone());

    let pk_columns = if let Some(schema_name) = schema
        .filter(|s| !s.is_empty())
        .or_else(|| ui_engine.default_schema())
    {
        state
            .engine
            .introspect_table_columns(source_id.as_str(), schema_name, table, None, &cancel)
            .await
            .map_or_else(|_| Vec::new(), |(_, pk, _)| pk)
    } else {
        Vec::new()
    };

    let editable_target =
        (!profile.effective_read_only() && !pk_columns.is_empty()).then(|| EditableTableRef {
            schema: schema.map(str::to_owned),
            table: table.to_owned(),
            pk_columns,
        });

    state.emit(DatabaseEvent::QueryStarted {
        query_id,
        console_id: None,
        worktree_id: None,
        tab_title,
        source_id: source_id.clone(),
        source_name,
        engine: ui_engine,
        environment: ui_env,
        sql: sql.clone(),
        editable_target: editable_target.clone(),
        is_explain: false,
    });

    let started = Instant::now();
    let result = state
        .engine
        .execute(
            source_id.as_str(),
            &sql,
            effective_limit,
            schema,
            None,
            &cancel,
        )
        .await;
    drop(state.take_query_cancel(query_id));

    match result {
        Ok(rows) => {
            let fetch_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let editability = if profile.effective_read_only() {
                Editability::ReadOnly {
                    reason: "Data source is configured as read-only.".to_owned(),
                }
            } else if let Some(target_table) = editable_target {
                Editability::Editable { target_table }
            } else {
                Editability::ReadOnly {
                    reason: "Table has no primary key for safe inline editing.".to_owned(),
                }
            };
            let page = ResultSetPage::from_query_result_set(
                rows,
                1,
                effective_limit,
                fetch_ms,
                sql,
                editability,
            );
            state.emit(DatabaseEvent::QuerySucceeded { query_id, page });
        }
        Err(DbError::Cancelled) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            state.emit(DatabaseEvent::QueryCancelled {
                query_id,
                execution_ms: elapsed_ms,
            });
        }
        Err(err) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            state.emit(DatabaseEvent::QueryFailed {
                query_id,
                console_id: None,
                error: SqlErrorInfo::from_db_error(&err, sql, elapsed_ms),
            });
        }
    }
}

async fn handle_execute_sql(state: &DatabaseRuntimeState, command: &DatabaseCommand) {
    let DatabaseCommand::ExecuteSql {
        console_id,
        execution_id,
        worktree_id,
        source_id,
        schema,
        sql,
        transaction_mode,
        max_rows,
        is_explain,
    } = command
    else {
        return;
    };

    let cancel = QueryCancelHandle::new();
    state.register_query_cancel(*execution_id, cancel.clone());

    if *transaction_mode == TransactionMode::Manual {
        execute_manual_tx_sql(
            state,
            *console_id,
            *execution_id,
            worktree_id.clone(),
            source_id,
            schema.as_deref(),
            sql,
            *max_rows,
            *is_explain,
            &cancel,
        )
        .await;
    } else {
        let events = db_console::execute_console_sql_command(&state.engine, command, &cancel).await;
        for event in events {
            state.emit(event);
        }
    }
    drop(state.take_query_cancel(*execution_id));
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "executes one console query inside a pinned manual-transaction session"
)]
async fn execute_manual_tx_sql(
    state: &DatabaseRuntimeState,
    console_id: QueryConsoleId,
    execution_id: u64,
    worktree_id: Option<kova_core::WorktreeId>,
    source_id: &DataSourceId,
    schema: Option<&str>,
    sql: &str,
    max_rows: usize,
    is_explain: bool,
    cancel: &QueryCancelHandle,
) {
    let Some(profile) = state.engine.profile(source_id.as_str()).await else {
        let err = DbError::query(format!("Data source `{}` not found", source_id.0));
        state.emit(DatabaseEvent::QueryFailed {
            query_id: execution_id,
            console_id: Some(console_id),
            error: SqlErrorInfo::from_db_error(&err, sql.to_owned(), 0),
        });
        return;
    };

    let ui_engine = DbEngine::from_dialect(profile.dialect);
    let ui_env = EnvironmentTag::from(profile.environment);
    let source_name = if profile.name.trim().is_empty() {
        profile.id.clone()
    } else {
        profile.name.clone()
    };
    let effective_explain = is_explain || is_explain_sql(sql);
    let effective_limit = max_rows.max(1);
    state.emit(DatabaseEvent::QueryStarted {
        query_id: execution_id,
        console_id: Some(console_id),
        worktree_id,
        tab_title: if effective_explain {
            format!("EXPLAIN #{execution_id}")
        } else {
            format!("Query #{execution_id}")
        },
        source_id: source_id.clone(),
        source_name,
        engine: ui_engine,
        environment: ui_env,
        sql: sql.to_owned(),
        editable_target: None,
        is_explain: effective_explain,
    });

    if let Err(err) = ensure_read_only_sql(profile.effective_read_only(), sql) {
        state.emit(DatabaseEvent::QueryFailed {
            query_id: execution_id,
            console_id: Some(console_id),
            error: SqlErrorInfo::from_db_error(&err, sql.to_owned(), 0),
        });
        return;
    }

    let started = Instant::now();
    let mut sessions = state.console_sessions.lock().await;
    let needs_open = sessions
        .get(&console_id)
        .is_none_or(|(sid, _)| sid != source_id);
    if needs_open {
        if let Some((_, old)) = sessions.remove(&console_id) {
            old.close().await;
        }
        match state
            .engine
            .open_session(
                source_id.as_str(),
                to_tools_tx_mode(TransactionMode::Manual),
                schema.map(str::to_owned),
                None,
                cancel,
            )
            .await
        {
            Ok(session) => {
                sessions.insert(console_id, (source_id.clone(), session));
            }
            Err(err) => {
                let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                state.emit(DatabaseEvent::QueryFailed {
                    query_id: execution_id,
                    console_id: Some(console_id),
                    error: SqlErrorInfo::from_db_error(&err, sql.to_owned(), elapsed_ms),
                });
                return;
            }
        }
    }

    let Some((_, session)) = sessions.get_mut(&console_id) else {
        return;
    };
    session.set_active_schema(schema.map(str::to_owned));
    let outcome = session.execute(sql, effective_limit, cancel).await;
    drop(sessions);

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match outcome {
        Ok(result) => {
            state.emit(DatabaseEvent::TransactionStateChanged {
                console_id,
                mode: TransactionMode::Manual,
                in_transaction: true,
            });
            if result.columns.is_empty() && result.rows.is_empty() {
                state.emit(DatabaseEvent::StatementExecuted {
                    query_id: execution_id,
                    affected_rows: result.rows_affected.unwrap_or(0),
                    execution_ms: result.execution_time_ms,
                    message: "Statement executed (uncommitted)".to_owned(),
                });
            } else {
                let page = ResultSetPage::from_query_result_set(
                    result,
                    1,
                    effective_limit,
                    elapsed_ms,
                    sql.to_owned(),
                    Editability::ReadOnly {
                        reason: "Ad-hoc SQL console query results are read-only.".to_owned(),
                    },
                );
                state.emit(DatabaseEvent::QuerySucceeded {
                    query_id: execution_id,
                    page,
                });
            }
        }
        Err(DbError::Cancelled) => {
            state.emit(DatabaseEvent::QueryCancelled {
                query_id: execution_id,
                execution_ms: elapsed_ms,
            });
        }
        Err(err) => {
            state.emit(DatabaseEvent::QueryFailed {
                query_id: execution_id,
                console_id: Some(console_id),
                error: SqlErrorInfo::from_db_error(&err, sql.to_owned(), elapsed_ms),
            });
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "maps all FetchPage parameters from DatabaseCommand to paginated query execution"
)]
async fn handle_fetch_page(
    state: &DatabaseRuntimeState,
    query_id: u64,
    source_id: &DataSourceId,
    base_sql: &str,
    page: usize,
    page_size: usize,
    sort: &[SortSpec],
    server_filter: Option<&str>,
) {
    let Some(profile) = state.engine.profile(source_id.as_str()).await else {
        let err = DbError::query(format!("Data source `{}` not found", source_id.0));
        state.emit(DatabaseEvent::QueryFailed {
            query_id,
            console_id: None,
            error: SqlErrorInfo::from_db_error(&err, base_sql.to_owned(), 0),
        });
        return;
    };

    let ui_engine = DbEngine::from_dialect(profile.dialect);
    let effective_page = page.max(1);
    let effective_size = page_size.max(1);
    let offset = effective_page
        .saturating_sub(1)
        .saturating_mul(effective_size);
    let wrapped = build_paginated_sql(
        ui_engine,
        base_sql,
        sort,
        server_filter,
        effective_size.saturating_add(1),
        offset,
    );

    let cancel = QueryCancelHandle::new();
    state.register_query_cancel(query_id, cancel.clone());
    let started = Instant::now();
    let result = state
        .engine
        .execute(
            source_id.as_str(),
            &wrapped,
            effective_size.saturating_add(1),
            None,
            None,
            &cancel,
        )
        .await;
    drop(state.take_query_cancel(query_id));

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok(rows) => {
            let result_page = ResultSetPage::from_query_result_set(
                rows,
                effective_page,
                effective_size,
                elapsed_ms,
                base_sql.to_owned(),
                Editability::ReadOnly {
                    reason: "Paginated view".to_owned(),
                },
            );
            state.emit(DatabaseEvent::QuerySucceeded {
                query_id,
                page: result_page,
            });
        }
        Err(DbError::Cancelled) => {
            state.emit(DatabaseEvent::QueryCancelled {
                query_id,
                execution_ms: elapsed_ms,
            });
        }
        Err(err) => {
            state.emit(DatabaseEvent::QueryFailed {
                query_id,
                console_id: None,
                error: SqlErrorInfo::from_db_error(&err, wrapped, elapsed_ms),
            });
        }
    }
}

async fn handle_submit_changes(
    state: &DatabaseRuntimeState,
    batch_id: u64,
    query_id: u64,
    source_id: &DataSourceId,
    statements: &[ParameterizedStatement],
) {
    let cancel = QueryCancelHandle::new();
    let started = Instant::now();
    let tool_stmts: Vec<kova_tools::db::ParameterizedStatement> = statements
        .iter()
        .map(ParameterizedStatement::to_tool_statement)
        .collect();

    let outcome = match state
        .engine
        .open_session(
            source_id.as_str(),
            to_tools_tx_mode(TransactionMode::Manual),
            None,
            None,
            &cancel,
        )
        .await
    {
        Ok(mut session) => {
            let res = session
                .execute_batch_in_transaction(&tool_stmts, &cancel)
                .await;
            session.close().await;
            match res {
                Ok(affected_rows) => {
                    let execution_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    Ok(DmlCommitSuccess {
                        affected_rows,
                        execution_ms,
                        message: format!(
                            "Committed {} statement(s), {affected_rows} row(s) affected",
                            statements.len()
                        ),
                    })
                }
                Err(err) => {
                    let execution_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let first_sql = statements
                        .first()
                        .map_or_else(String::new, |s| s.sql.clone());
                    Err(SqlErrorInfo::from_db_error(&err, first_sql, execution_ms))
                }
            }
        }
        Err(err) => {
            let execution_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            Err(SqlErrorInfo::from_db_error(
                &err,
                String::new(),
                execution_ms,
            ))
        }
    };

    state.emit(DatabaseEvent::DmlBatchFinished {
        batch_id,
        query_id,
        outcome,
    });
}

async fn handle_generate_ddl(
    state: &DatabaseRuntimeState,
    source_id: &DataSourceId,
    object_kind: DbObjectKind,
    schema: Option<&str>,
    name: &str,
) {
    let cancel = QueryCancelHandle::new();
    if let Ok(sql) = resolve_ddl(&state.engine, source_id, object_kind, schema, name, &cancel).await
    {
        state.emit(DatabaseEvent::DdlGenerated {
            title: format!("{name}.ddl.sql"),
            sql,
        });
    }
}

async fn handle_send_ddl_to_agent(
    state: &DatabaseRuntimeState,
    source_id: &DataSourceId,
    object_kind: DbObjectKind,
    schema: Option<&str>,
    name: &str,
    project_id: kova_core::ProjectId,
    worktree_id: kova_core::WorktreeId,
) {
    let cancel = QueryCancelHandle::new();
    match resolve_ddl(&state.engine, source_id, object_kind, schema, name, &cancel).await {
        Ok(ddl) => {
            let payload = DdlAgentPayload::new(
                project_id,
                worktree_id,
                source_id.clone(),
                object_kind,
                schema.map(str::to_owned),
                name.to_owned(),
                &ddl,
            );
            state.emit(DatabaseEvent::DdlAgentReady { payload });
        }
        Err(err) => {
            state.emit(DatabaseEvent::DdlSentToAgentResult {
                project_id,
                worktree_id,
                source_id: source_id.clone(),
                object_name: name.to_owned(),
                outcome: Err(err.to_string()),
            });
        }
    }
}

async fn resolve_ddl(
    engine: &DatabaseEngine,
    source_id: &DataSourceId,
    object_kind: DbObjectKind,
    schema: Option<&str>,
    name: &str,
    cancel: &QueryCancelHandle,
) -> Result<String, DbError> {
    let profile = engine.profile(source_id.as_str()).await.ok_or_else(|| {
        DbError::Validation(format!("unknown database profile `{}`", source_id.0))
    })?;
    let default_schema = DbEngine::from_dialect(profile.dialect)
        .default_schema()
        .unwrap_or("public");

    if object_kind == DbObjectKind::Schema {
        let schema_name = if name.is_empty() {
            schema.unwrap_or(default_schema)
        } else {
            name
        };
        let info = engine
            .introspect_schema(source_id.as_str(), schema_name, None, cancel)
            .await?;
        let mut parts = Vec::new();
        for table in &info.tables {
            if let Ok(ddl) = kova_tools::db::generate_ddl(
                profile.dialect,
                &info,
                ToolsDbObjectKind::Table,
                &table.name,
            ) {
                parts.push(ddl);
            }
        }
        for view in &info.views {
            if let Ok(ddl) = kova_tools::db::generate_ddl(
                profile.dialect,
                &info,
                ToolsDbObjectKind::View,
                &view.name,
            ) {
                parts.push(ddl);
            }
        }
        return Ok(if parts.is_empty() {
            format!("-- Schema `{schema_name}` contains no tables or views\n")
        } else {
            parts.join("\n\n")
        });
    }

    let schema_name = schema.filter(|s| !s.is_empty()).unwrap_or(default_schema);
    let kind = match object_kind {
        DbObjectKind::Schema | DbObjectKind::Table => ToolsDbObjectKind::Table,
        DbObjectKind::View => ToolsDbObjectKind::View,
        DbObjectKind::Index => ToolsDbObjectKind::Index,
        DbObjectKind::Sequence => ToolsDbObjectKind::Sequence,
        DbObjectKind::Function => ToolsDbObjectKind::Function,
    };
    engine
        .generate_object_ddl(source_id.as_str(), schema_name, kind, name, None, cancel)
        .await
}

async fn handle_set_transaction_mode(
    state: &DatabaseRuntimeState,
    console_id: QueryConsoleId,
    source_id: &DataSourceId,
    mode: TransactionMode,
) {
    let mut sessions = state.console_sessions.lock().await;
    if mode == TransactionMode::Auto
        && let Some((_, old)) = sessions.remove(&console_id)
    {
        old.close().await;
    } else if let Some((sid, session)) = sessions.get_mut(&console_id)
        && sid == source_id
    {
        session.set_transaction_mode(to_tools_tx_mode(mode));
    }
    drop(sessions);
    state.emit(DatabaseEvent::TransactionStateChanged {
        console_id,
        mode,
        in_transaction: false,
    });
}

async fn handle_commit_transaction(
    state: &DatabaseRuntimeState,
    console_id: QueryConsoleId,
    source_id: &DataSourceId,
) {
    let cancel = QueryCancelHandle::new();
    let mut sessions = state.console_sessions.lock().await;
    if let Some((sid, session)) = sessions.get_mut(&console_id)
        && sid == source_id
    {
        drop(session.commit(&cancel).await);
    }
    drop(sessions);
    state.emit(DatabaseEvent::TransactionStateChanged {
        console_id,
        mode: TransactionMode::Manual,
        in_transaction: false,
    });
}

async fn handle_rollback_transaction(
    state: &DatabaseRuntimeState,
    console_id: QueryConsoleId,
    source_id: &DataSourceId,
) {
    let mut sessions = state.console_sessions.lock().await;
    if let Some((sid, session)) = sessions.get_mut(&console_id)
        && sid == source_id
    {
        drop(session.rollback().await);
    }
    drop(sessions);
    state.emit(DatabaseEvent::TransactionStateChanged {
        console_id,
        mode: TransactionMode::Manual,
        in_transaction: false,
    });
}

#[allow(
    clippy::too_many_arguments,
    reason = "maps all ExportToFile parameters from DatabaseCommand"
)]
async fn handle_export_to_file(
    state: &DatabaseRuntimeState,
    query_id: u64,
    source_id: &DataSourceId,
    base_sql: &str,
    sort: &[SortSpec],
    server_filter: Option<&str>,
    format: ExportFormat,
    path: &Path,
) {
    let Some(profile) = state.engine.profile(source_id.as_str()).await else {
        return;
    };
    let ui_engine = DbEngine::from_dialect(profile.dialect);
    let sql = build_paginated_sql(ui_engine, base_sql, sort, server_filter, EXPORT_MAX_ROWS, 0);
    let cancel = QueryCancelHandle::new();
    let started = Instant::now();
    match state
        .engine
        .execute(
            source_id.as_str(),
            &sql,
            EXPORT_MAX_ROWS,
            None,
            None,
            &cancel,
        )
        .await
    {
        Ok(rows) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let page = ResultSetPage::from_query_result_set(
                rows,
                1,
                EXPORT_MAX_ROWS,
                elapsed_ms,
                base_sql.to_owned(),
                Editability::ReadOnly {
                    reason: "Export snapshot".to_owned(),
                },
            );
            let row_slices: Vec<&[kova_ui::DbValue]> =
                page.rows.iter().map(Vec::as_slice).collect();
            let opts = ExportOptions {
                format,
                engine: ui_engine,
                ..ExportOptions::default()
            };
            let content = export_rows(&page.columns, &row_slices, &opts);
            drop(write_export_to_path(path, &content));
        }
        Err(err) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            state.emit(DatabaseEvent::QueryFailed {
                query_id,
                console_id: None,
                error: SqlErrorInfo::from_db_error(&err, sql, elapsed_ms),
            });
        }
    }
}

fn build_paginated_sql(
    engine: DbEngine,
    base_sql: &str,
    sort: &[SortSpec],
    server_filter: Option<&str>,
    limit: usize,
    offset: usize,
) -> String {
    let trimmed = base_sql.trim().trim_end_matches(';');
    let mut out = format!("SELECT * FROM ({trimmed}) AS _kova_q");
    if let Some(filter) = server_filter.map(str::trim).filter(|f| !f.is_empty()) {
        out.push_str(" WHERE ");
        out.push_str(filter);
    }
    if !sort.is_empty() {
        out.push_str(" ORDER BY ");
        for (idx, spec) in sort.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            out.push_str(&engine.quote_ident(&spec.column_name));
            out.push(' ');
            out.push_str(spec.direction.sql_keyword());
        }
    }
    let _ = write!(out, " LIMIT {limit} OFFSET {offset}");
    out
}

fn to_connection_profile(config: &DataSourceConfig) -> ConnectionProfile {
    let id = if config.id.0.trim().is_empty() {
        "draft".to_owned()
    } else {
        config.id.0.clone()
    };
    let name = if config.name.trim().is_empty() {
        config.effective_name()
    } else {
        config.name.clone()
    };
    let environment = match config.environment {
        EnvironmentTag::None => ConfigEnvironmentTag::None,
        EnvironmentTag::Dev => ConfigEnvironmentTag::Dev,
        EnvironmentTag::Staging => ConfigEnvironmentTag::Staging,
        EnvironmentTag::Prod => ConfigEnvironmentTag::Prod,
    };
    let ssl_mode = match config.ssl.mode {
        SslMode::Disable => ConfigSslMode::Disable,
        SslMode::Prefer => ConfigSslMode::Prefer,
        SslMode::Require => ConfigSslMode::Require,
        SslMode::VerifyCa => ConfigSslMode::VerifyCa,
        SslMode::VerifyFull => ConfigSslMode::VerifyFull,
    };
    let ssh_auth = match config.ssh.auth_method {
        SshAuthMethod::KeyPair => ConfigSshAuthMethod::KeyPair,
        SshAuthMethod::Agent => ConfigSshAuthMethod::Agent,
        SshAuthMethod::Password => ConfigSshAuthMethod::Password,
    };
    let password_storage = match config.password_storage {
        PasswordStorage::Keychain => ConfigPasswordStorage::Keychain,
        PasswordStorage::SessionOnly => ConfigPasswordStorage::SessionOnly,
        PasswordStorage::Prompt => ConfigPasswordStorage::Prompt,
    };

    ConnectionProfile {
        id,
        name,
        dialect: config.engine.to_dialect(),
        scope: config.scope.clone(),
        environment,
        read_only: config.effective_read_only(),
        host: config.host.clone(),
        port: config.port,
        database: config.database.clone(),
        username: config.username.clone(),
        file_path: config.file_path.clone(),
        ssl: ConfigSslConfig {
            mode: ssl_mode,
            ca_cert: config.ssl.ca_cert.clone(),
            client_cert: config.ssl.client_cert.clone(),
            client_key: config.ssl.client_key.clone(),
        },
        ssh: ConfigSshTunnelConfig {
            enabled: config.ssh.enabled,
            host: config.ssh.host.clone(),
            port: config.ssh.port,
            username: config.ssh.username.clone(),
            auth_method: ssh_auth,
            private_key_path: config.ssh.private_key_path.clone(),
        },
        password_storage,
        pool: PoolConfig::default(),
    }
}

fn to_connection_secrets(secrets: &DataSourceSecrets) -> ConnectionSecrets {
    ConnectionSecrets::from_plain(
        secrets.password.clone(),
        secrets.ssh_password.clone(),
        secrets.ssh_passphrase.clone(),
    )
}

fn db_error_to_test_error(err: &DbError) -> ConnectionTestError {
    let full = err.to_string();
    let mut lines = full.lines();
    let summary = lines.next().unwrap_or("Connection failed").to_owned();
    let rest: Vec<&str> = lines.collect();
    let detail = (!rest.is_empty()).then(|| rest.join("\n"));
    ConnectionTestError { summary, detail }
}

fn to_column_meta(col: ColumnInfo) -> ColumnMeta {
    ColumnMeta {
        name: col.name,
        data_type: col.data_type,
        nullable: col.nullable,
        is_primary_key: col.is_primary_key,
        foreign_key: col.foreign_key.map(|fk| ForeignKeyRef {
            constraint_name: fk.constraint_name,
            target_schema: fk.target_schema,
            target_table: fk.target_table,
            target_column: fk.target_column,
            on_delete: fk.on_delete,
            on_update: fk.on_update,
        }),
        default_expr: col.default_expr,
        ordinal_position: col.ordinal_position,
    }
}

fn to_schema_objects(info: SchemaInfo) -> SchemaObjects {
    SchemaObjects {
        tables: info
            .tables
            .into_iter()
            .map(|t| TableMeta {
                schema: t.schema,
                name: t.name,
                estimated_rows: t.estimated_rows,
                columns_state: if t.columns.is_empty() {
                    LoadState::NotLoaded
                } else {
                    LoadState::Loaded(t.columns.into_iter().map(to_column_meta).collect())
                },
            })
            .collect(),
        views: info
            .views
            .into_iter()
            .map(|v| ViewMeta {
                schema: v.schema,
                name: v.name,
                columns_state: if v.columns.is_empty() {
                    LoadState::NotLoaded
                } else {
                    LoadState::Loaded(v.columns.into_iter().map(to_column_meta).collect())
                },
            })
            .collect(),
        indexes: info
            .indexes
            .into_iter()
            .map(|idx| IndexMeta {
                schema: idx.schema,
                name: idx.name,
                table_name: idx.table_name,
                is_unique: idx.is_unique,
                is_primary: idx.is_primary,
                method: idx.method,
                columns: idx.columns,
            })
            .collect(),
        sequences: info
            .sequences
            .into_iter()
            .map(|seq| SequenceMeta {
                schema: seq.schema,
                name: seq.name,
                data_type: seq.data_type,
                increment_by: seq.increment_by,
            })
            .collect(),
        functions: info
            .functions
            .into_iter()
            .map(|f| FunctionMeta {
                schema: f.schema,
                name: f.name,
                args_signature: f.args_signature,
                return_type: f.return_type,
                is_procedure: matches!(f.kind, FunctionKind::Procedure),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "unit tests assert deterministic database runtime responses"
    )]

    use std::path::PathBuf;
    use std::time::Duration;

    use kova_config::ConnectionScope;
    use kova_tools::db::{DatabaseEngine, DbDriverLifecyclePolicy};
    use kova_ui::{
        DataSourceConfig, DataSourceId, DataSourceSecrets, DatabaseCommand, DatabaseEvent,
        DbEngine, EnvironmentTag, PasswordStorage, QueryConsoleId, RefreshScope, SecretRef,
        SshTunnelConfig, SslConfig,
    };

    use super::*;

    fn sqlite_config(id: &str, name: &str) -> DataSourceConfig {
        DataSourceConfig {
            id: DataSourceId(id.to_owned()),
            name: name.to_owned(),
            engine: DbEngine::Sqlite,
            scope: ConnectionScope::Global,
            host: None,
            port: None,
            database: None,
            file_path: Some(PathBuf::from(":memory:")),
            username: None,
            environment: EnvironmentTag::Dev,
            read_only: false,
            ssl: SslConfig::default(),
            ssh: SshTunnelConfig::default(),
            password_storage: PasswordStorage::SessionOnly,
            secret_ref: SecretRef::SessionOnly,
        }
    }

    async fn recv_db_event(rx: &mut mpsc::UnboundedReceiver<AppEvent>) -> DatabaseEvent {
        let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out waiting for DatabaseEvent")
            .expect("AppEvent channel closed");
        match event {
            AppEvent::Database(db_event) => db_event,
            other => panic!("expected AppEvent::Database, got {other:?}"),
        }
    }

    #[test]
    fn initial_sink_seeds_sources_without_spawning_worker() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let engine = Arc::new(DatabaseEngine::in_memory());
            let (tx, mut rx) = mpsc::unbounded_channel();
            let _sink = database_command_sink(Arc::clone(&engine), Handle::current(), tx);

            let first = recv_db_event(&mut rx).await;
            assert!(matches!(first, DatabaseEvent::DataSourcesLoaded(list) if list.is_empty()));
            assert!(
                engine.worker_pid().await.is_none(),
                "initial profile listing must not spawn kova-db-worker"
            );
        });
    }

    #[test]
    fn test_connection_and_save_flow_with_worker_when_available() {
        let Ok(worker) = std::env::var("KOVA_DB_WORKER_BIN") else {
            return;
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let engine = Arc::new(
                DatabaseEngine::in_memory_with_worker(
                    DbDriverLifecyclePolicy::default(),
                    Some(PathBuf::from(worker)),
                )
                .expect("engine"),
            );
            let (tx, mut rx) = mpsc::unbounded_channel();
            let sink = database_command_sink(Arc::clone(&engine), Handle::current(), tx);
            drop(recv_db_event(&mut rx).await); // initial DataSourcesLoaded

            // TestConnection with blank name falls back to effective_name() cleanly.
            sink(DatabaseCommand::TestConnection {
                request_id: 42,
                config: sqlite_config("draft", ""),
                secrets: DataSourceSecrets::default(),
            });
            let reply = recv_db_event(&mut rx).await;
            match reply {
                DatabaseEvent::TestConnectionResult {
                    request_id,
                    outcome,
                } => {
                    assert_eq!(request_id, 42);
                    assert!(outcome.is_ok(), "SQLite test failed: {outcome:?}");
                }
                other => panic!("expected TestConnectionResult, got {other:?}"),
            }

            // SaveDataSource auto-connects and loads schemas.
            sink(DatabaseCommand::SaveDataSource {
                config: sqlite_config("mem-1", "SQLite Memory"),
                secrets: DataSourceSecrets::default(),
                is_edit: false,
            });
            let mut saw_schemas = false;
            for _ in 0..4 {
                let ev = recv_db_event(&mut rx).await;
                if let DatabaseEvent::SchemasLoaded { schemas, .. } = ev {
                    assert_ne!(schemas.len(), 0);
                    saw_schemas = true;
                    break;
                }
            }
            assert!(saw_schemas, "SaveDataSource should emit SchemasLoaded");

            // ExecuteSql via console returns QuerySucceeded.
            sink(DatabaseCommand::ExecuteSql {
                console_id: QueryConsoleId(1),
                execution_id: 99,
                worktree_id: None,
                source_id: DataSourceId("mem-1".to_owned()),
                schema: Some("main".to_owned()),
                sql: "SELECT 1 AS answer".to_owned(),
                transaction_mode: TransactionMode::Auto,
                max_rows: 100,
                is_explain: false,
            });
            let started = recv_db_event(&mut rx).await;
            assert!(matches!(
                started,
                DatabaseEvent::QueryStarted { query_id: 99, .. }
            ));
            let succeeded = recv_db_event(&mut rx).await;
            match succeeded {
                DatabaseEvent::QuerySucceeded { query_id, page } => {
                    assert_eq!(query_id, 99);
                    assert_eq!(page.rows.len(), 1);
                }
                other => panic!("expected QuerySucceeded, got {other:?}"),
            }

            // Refresh schema loads objects without errors.
            sink(DatabaseCommand::Refresh {
                source_id: DataSourceId("mem-1".to_owned()),
                scope: RefreshScope::Schema("main".to_owned()),
            });
            let objs = recv_db_event(&mut rx).await;
            assert!(matches!(objs, DatabaseEvent::SchemaObjectsLoaded { .. }));

            engine.shutdown().await;
        });
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "end-to-end Postgres smoke test covering TestConnection, Save, Refresh, and JumpToData"
    )]
    fn live_postgres_smoke_when_env_configured() {
        let (Ok(worker), Ok(port_str)) = (
            std::env::var("KOVA_DB_WORKER_BIN"),
            std::env::var("KOVA_TEST_PG_PORT"),
        ) else {
            return;
        };
        let port: u16 = port_str.parse().expect("valid PG port");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let engine = Arc::new(
                DatabaseEngine::in_memory_with_worker(
                    DbDriverLifecyclePolicy::default(),
                    Some(PathBuf::from(worker)),
                )
                .expect("engine"),
            );
            let (tx, mut rx) = mpsc::unbounded_channel();
            let sink = database_command_sink(Arc::clone(&engine), Handle::current(), tx);
            drop(recv_db_event(&mut rx).await);

            let cfg = DataSourceConfig {
                id: DataSourceId("kova-demo".to_owned()),
                name: "Kova demo".to_owned(),
                engine: DbEngine::PostgreSql,
                scope: ConnectionScope::Global,
                host: Some("localhost".to_owned()),
                port: Some(port),
                database: Some("kova_demo".to_owned()),
                file_path: None,
                username: Some("kova".to_owned()),
                environment: EnvironmentTag::Dev,
                read_only: false,
                ssl: SslConfig::default(),
                ssh: SshTunnelConfig::default(),
                password_storage: PasswordStorage::SessionOnly,
                secret_ref: SecretRef::SessionOnly,
            };
            let secrets = DataSourceSecrets {
                password: Some("kova_pass".to_owned()),
                ..DataSourceSecrets::default()
            };

            // 1. TestConnection
            sink(DatabaseCommand::TestConnection {
                request_id: 1,
                config: cfg.clone(),
                secrets: secrets.clone(),
            });
            match recv_db_event(&mut rx).await {
                DatabaseEvent::TestConnectionResult {
                    request_id: 1,
                    outcome: Ok(ok),
                } => {
                    assert!(
                        ok.server_version
                            .as_deref()
                            .unwrap_or_default()
                            .contains("PostgreSQL"),
                        "unexpected version: {:?}",
                        ok.server_version
                    );
                }
                other => panic!("expected Ok TestConnectionResult, got {other:?}"),
            }

            // 2. SaveDataSource -> SchemasLoaded with `public`
            sink(DatabaseCommand::SaveDataSource {
                config: cfg,
                secrets,
                is_edit: false,
            });
            let mut saw_public = false;
            for _ in 0..4 {
                if let DatabaseEvent::SchemasLoaded { schemas, .. } = recv_db_event(&mut rx).await {
                    saw_public = schemas.iter().any(|s| s.name == "public");
                    break;
                }
            }
            assert!(saw_public, "expected `public` schema in SchemasLoaded");

            // 3. Refresh schema `public` -> sees `customers` and `orders`
            sink(DatabaseCommand::Refresh {
                source_id: DataSourceId("kova-demo".to_owned()),
                scope: RefreshScope::Schema("public".to_owned()),
            });
            match recv_db_event(&mut rx).await {
                DatabaseEvent::SchemaObjectsLoaded { objects, .. } => {
                    let names: Vec<&str> = objects.tables.iter().map(|t| t.name.as_str()).collect();
                    assert!(names.contains(&"customers"), "tables: {names:?}");
                    assert!(names.contains(&"orders"), "tables: {names:?}");
                }
                other => panic!("expected SchemaObjectsLoaded, got {other:?}"),
            }

            // 4. JumpToData on `orders` -> returns 4 rows
            sink(DatabaseCommand::JumpToData {
                source_id: DataSourceId("kova-demo".to_owned()),
                schema: Some("public".to_owned()),
                table: "orders".to_owned(),
                limit: 100,
            });
            let started = recv_db_event(&mut rx).await;
            assert!(matches!(started, DatabaseEvent::QueryStarted { .. }));
            match recv_db_event(&mut rx).await {
                DatabaseEvent::QuerySucceeded { page, .. } => {
                    assert_eq!(page.rows.len(), 4);
                }
                other => panic!("expected QuerySucceeded, got {other:?}"),
            }

            engine.shutdown().await;
        });
    }
}
