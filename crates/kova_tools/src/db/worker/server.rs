//! Isolated `kova-db-worker` RPC server loop (`feature = "db-drivers"` only).
//!
//! Runs inside the dedicated `kova-db-worker` child process, servicing framed
//! requests over inherited `stdin`/`stdout` pipes while keeping all DB drivers
//! (`rusqlite`, `tokio-postgres`, `mysql_async`) out of the main `kova` process.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use kova_config::DatabaseDialect;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::Mutex;

use crate::db::driver::ensure_read_only_for_dialect;
use crate::db::error::DbError;
use crate::db::introspect;
use crate::db::model::QueryCancelHandle;
use crate::db::pool::local::{LocalDatabaseSession, LocalPoolManager, local_test_connection};
use crate::db::secrets::ConnectionSecrets;
use crate::db::worker::protocol::{
    RpcEnvelope, RpcReply, WORKER_PROTOCOL_VERSION, WorkerRequest, WorkerResponse,
    WorkerStatusSnapshot, read_frame, write_frame,
};

struct WorkerState {
    pool: LocalPoolManager,
    sessions: Mutex<HashMap<u64, Arc<Mutex<LocalDatabaseSession>>>>,
    next_session_id: AtomicU64,
    in_flight: Mutex<HashMap<u64, QueryCancelHandle>>,
    loaded_dialects: Mutex<Vec<DatabaseDialect>>,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            pool: LocalPoolManager::new(),
            sessions: Mutex::new(HashMap::new()),
            next_session_id: AtomicU64::new(1),
            in_flight: Mutex::new(HashMap::new()),
            loaded_dialects: Mutex::new(Vec::new()),
        }
    }

    async fn record_dialect(&self, dialect: DatabaseDialect) {
        let mut dialects = self.loaded_dialects.lock().await;
        if !dialects.contains(&dialect) {
            dialects.push(dialect);
        }
    }

    async fn status(&self) -> WorkerStatusSnapshot {
        let active_pool_count = self.pool.active_pool_count().await;
        let sessions: Vec<Arc<Mutex<LocalDatabaseSession>>> = {
            let guard = self.sessions.lock().await;
            guard.values().cloned().collect()
        };
        let active_session_count = sessions.len();
        let mut active_transaction_count = 0usize;
        for session in sessions {
            if session.lock().await.in_transaction() {
                active_transaction_count = active_transaction_count.saturating_add(1);
            }
        }
        let loaded_dialects = self.loaded_dialects.lock().await.clone();
        WorkerStatusSnapshot {
            pid: std::process::id(),
            active_pool_count,
            active_session_count,
            active_transaction_count,
            loaded_dialects,
        }
    }

    async fn shutdown_all(&self) {
        {
            let mut in_flight = self.in_flight.lock().await;
            for (_, handle) in in_flight.drain() {
                handle.cancel();
            }
        }
        let sessions: Vec<Arc<Mutex<LocalDatabaseSession>>> = {
            let mut guard = self.sessions.lock().await;
            guard.drain().map(|(_, s)| s).collect()
        };
        for session_arc in sessions {
            match Arc::try_unwrap(session_arc) {
                Ok(session_mutex) => session_mutex.into_inner().close().await,
                Err(shared) => {
                    let mut guard = shared.lock().await;
                    drop(guard.rollback().await);
                }
            }
        }
        self.pool.shutdown().await;
    }
}

/// Runs the `kova-db-worker` RPC server over standard input/output pipes until
/// `WorkerRequest::Shutdown` is received or `stdin` reaches EOF (orphan prevention).
///
/// # Errors
///
/// Returns [`DbError`] if an unrecoverable IPC write error occurs.
pub async fn run_worker_stdio() -> Result<(), DbError> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    run_worker_loop(stdin, stdout).await
}

/// Runs the `kova-db-worker` RPC server over arbitrary async streams (also usable in tests).
///
/// # Errors
///
/// Returns [`DbError`] if an unrecoverable IPC error occurs.
pub async fn run_worker_loop<R, W>(reader: R, writer: W) -> Result<(), DbError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = BufReader::new(reader);
    let writer = Arc::new(Mutex::new(writer));
    let state = Arc::new(WorkerState::new());

    while let Some(envelope) = read_frame::<BufReader<R>, RpcEnvelope>(&mut reader).await? {
        let request_id = envelope.request_id;
        match envelope.payload {
            WorkerRequest::Shutdown => {
                state.shutdown_all().await;
                let reply = RpcReply {
                    request_id,
                    result: Ok(WorkerResponse::ShutdownAck),
                };
                let mut out = writer.lock().await;
                drop(write_frame(&mut *out, &reply).await);
                return Ok(());
            }
            WorkerRequest::Cancel { target_request_id } => {
                if let Some(handle) = state.in_flight.lock().await.get(&target_request_id) {
                    handle.cancel();
                }
                let reply = RpcReply {
                    request_id,
                    result: Ok(WorkerResponse::Ack),
                };
                let mut out = writer.lock().await;
                write_frame(&mut *out, &reply).await?;
            }
            payload => {
                let cancel = QueryCancelHandle::new();
                state
                    .in_flight
                    .lock()
                    .await
                    .insert(request_id, cancel.clone());

                let state_clone = Arc::clone(&state);
                let writer_clone = Arc::clone(&writer);
                drop(tokio::spawn(async move {
                    let result = handle_request(&state_clone, payload, &cancel).await;
                    state_clone.in_flight.lock().await.remove(&request_id);
                    let reply = RpcReply { request_id, result };
                    let mut out = writer_clone.lock().await;
                    if let Err(err @ DbError::ConnectionFailed(_)) =
                        write_frame(&mut *out, &reply).await
                    {
                        let fallback = RpcReply {
                            request_id,
                            result: Err(err),
                        };
                        drop(write_frame(&mut *out, &fallback).await);
                    }
                }));
            }
        }
    }

    // Parent closed stdin (exit or crash): clean up all pools/tunnels so no orphans linger.
    state.shutdown_all().await;
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "central RPC dispatch matches every WorkerRequest variant cleanly in one place"
)]
async fn handle_request(
    state: &WorkerState,
    request: WorkerRequest,
    cancel: &QueryCancelHandle,
) -> Result<WorkerResponse, DbError> {
    match request {
        WorkerRequest::Hello { protocol_version } => {
            if protocol_version != WORKER_PROTOCOL_VERSION {
                return Err(DbError::IncompatibleWorker {
                    expected: WORKER_PROTOCOL_VERSION,
                    actual: protocol_version,
                });
            }
            Ok(WorkerResponse::Hello {
                protocol_version: WORKER_PROTOCOL_VERSION,
                pid: std::process::id(),
                supported_dialects: vec![
                    DatabaseDialect::Postgres,
                    DatabaseDialect::MySql,
                    DatabaseDialect::MariaDb,
                    DatabaseDialect::Sqlite,
                    DatabaseDialect::MongoDb,
                    DatabaseDialect::Redis,
                ],
            })
        }
        WorkerRequest::Status => Ok(WorkerResponse::Status(state.status().await)),
        WorkerRequest::TestConnection { profile, secrets } => {
            state.record_dialect(profile.dialect).await;
            let secrets = ConnectionSecrets::from(secrets);
            let ok = local_test_connection(&profile, &secrets, cancel).await?;
            Ok(WorkerResponse::TestConnection(ok))
        }
        WorkerRequest::Execute {
            profile,
            secrets,
            sql,
            max_rows,
            schema,
        } => {
            ensure_read_only_for_dialect(profile.dialect, profile.effective_read_only(), &sql)?;
            state.record_dialect(profile.dialect).await;
            let secrets = ConnectionSecrets::from(secrets);
            let lease = state.pool.acquire(&profile, &secrets, cancel).await?;
            let result = lease
                .conn()?
                .execute(&sql, max_rows, schema.as_deref(), cancel)
                .await?;
            Ok(WorkerResponse::QueryResult(result))
        }
        WorkerRequest::ExecuteParams {
            profile,
            secrets,
            stmt,
            max_rows,
            schema,
        } => {
            ensure_read_only_for_dialect(
                profile.dialect,
                profile.effective_read_only(),
                &stmt.sql,
            )?;
            state.record_dialect(profile.dialect).await;
            let secrets = ConnectionSecrets::from(secrets);
            let lease = state.pool.acquire(&profile, &secrets, cancel).await?;
            let result = lease
                .conn()?
                .execute_params(&stmt.sql, &stmt.params, max_rows, schema.as_deref(), cancel)
                .await?;
            Ok(WorkerResponse::QueryResult(result))
        }
        WorkerRequest::ListSchemas { profile, secrets } => {
            state.record_dialect(profile.dialect).await;
            let secrets = ConnectionSecrets::from(secrets);
            let lease = state.pool.acquire(&profile, &secrets, cancel).await?;
            let schemas = introspect::list_schemas(lease.conn()?, cancel).await?;
            Ok(WorkerResponse::Schemas { schemas })
        }
        WorkerRequest::IntrospectSchema {
            profile,
            secrets,
            schema,
        } => {
            state.record_dialect(profile.dialect).await;
            let secrets = ConnectionSecrets::from(secrets);
            let lease = state.pool.acquire(&profile, &secrets, cancel).await?;
            let info = introspect::introspect_schema(lease.conn()?, &schema, cancel).await?;
            Ok(WorkerResponse::SchemaInfo(info))
        }
        WorkerRequest::IntrospectTableColumns {
            profile,
            secrets,
            schema,
            table,
        } => {
            state.record_dialect(profile.dialect).await;
            let secrets = ConnectionSecrets::from(secrets);
            let lease = state.pool.acquire(&profile, &secrets, cancel).await?;
            let (columns, primary_key, foreign_keys) =
                introspect::introspect_table_columns(lease.conn()?, &schema, &table, cancel)
                    .await?;
            Ok(WorkerResponse::TableColumns {
                columns,
                primary_key,
                foreign_keys,
            })
        }
        WorkerRequest::IntrospectCatalog { profile, secrets } => {
            state.record_dialect(profile.dialect).await;
            let secrets = ConnectionSecrets::from(secrets);
            let lease = state.pool.acquire(&profile, &secrets, cancel).await?;
            let catalog = introspect::introspect_catalog(lease.conn()?, cancel).await?;
            Ok(WorkerResponse::SchemaCatalog(catalog))
        }
        WorkerRequest::OpenSession {
            profile,
            secrets,
            tx_mode,
            active_schema,
        } => {
            state.record_dialect(profile.dialect).await;
            let secrets = ConnectionSecrets::from(secrets);
            let lease = state.pool.acquire(&profile, &secrets, cancel).await?;
            let session = LocalDatabaseSession::new(
                lease,
                profile.effective_read_only(),
                tx_mode,
                active_schema,
            );
            let dialect = session.dialect()?;
            let session_id = state.next_session_id.fetch_add(1, Ordering::Relaxed);
            state
                .sessions
                .lock()
                .await
                .insert(session_id, Arc::new(Mutex::new(session)));
            Ok(WorkerResponse::SessionOpened {
                session_id,
                dialect,
            })
        }
        WorkerRequest::SessionExecute {
            session_id,
            sql,
            max_rows,
            active_schema,
            tx_mode,
        } => {
            let session = lookup_session(state, session_id).await?;
            let mut guard = session.lock().await;
            guard.set_active_schema(active_schema);
            guard.set_transaction_mode(tx_mode);
            let result = guard.execute(&sql, max_rows, cancel).await?;
            let in_transaction = guard.in_transaction();
            Ok(WorkerResponse::SessionQueryResult {
                result,
                in_transaction,
            })
        }
        WorkerRequest::SessionExecuteParams {
            session_id,
            sql,
            params,
            max_rows,
            active_schema,
            tx_mode,
        } => {
            let session = lookup_session(state, session_id).await?;
            let mut guard = session.lock().await;
            guard.set_active_schema(active_schema);
            guard.set_transaction_mode(tx_mode);
            let result = guard
                .execute_params(&sql, &params, max_rows, cancel)
                .await?;
            let in_transaction = guard.in_transaction();
            Ok(WorkerResponse::SessionQueryResult {
                result,
                in_transaction,
            })
        }
        WorkerRequest::SessionExecuteBatch {
            session_id,
            statements,
            active_schema,
            tx_mode,
        } => {
            let session = lookup_session(state, session_id).await?;
            let mut guard = session.lock().await;
            guard.set_active_schema(active_schema);
            guard.set_transaction_mode(tx_mode);
            let rows_affected = guard
                .execute_batch_in_transaction(&statements, cancel)
                .await?;
            let in_transaction = guard.in_transaction();
            Ok(WorkerResponse::SessionBatchResult {
                rows_affected,
                in_transaction,
            })
        }
        WorkerRequest::SessionBegin { session_id } => {
            let session = lookup_session(state, session_id).await?;
            let mut guard = session.lock().await;
            guard.begin(cancel).await?;
            Ok(WorkerResponse::SessionTxState {
                in_transaction: guard.in_transaction(),
            })
        }
        WorkerRequest::SessionCommit { session_id } => {
            let session = lookup_session(state, session_id).await?;
            let mut guard = session.lock().await;
            guard.commit(cancel).await?;
            Ok(WorkerResponse::SessionTxState {
                in_transaction: guard.in_transaction(),
            })
        }
        WorkerRequest::SessionRollback { session_id } => {
            let session = lookup_session(state, session_id).await?;
            let mut guard = session.lock().await;
            guard.rollback().await?;
            Ok(WorkerResponse::SessionTxState {
                in_transaction: guard.in_transaction(),
            })
        }
        WorkerRequest::SessionClose { session_id } => {
            let removed = state.sessions.lock().await.remove(&session_id);
            if let Some(session_arc) = removed {
                match Arc::try_unwrap(session_arc) {
                    Ok(session_mutex) => session_mutex.into_inner().close().await,
                    Err(shared) => {
                        let mut guard = shared.lock().await;
                        drop(guard.rollback().await);
                    }
                }
            }
            Ok(WorkerResponse::Ack)
        }
        WorkerRequest::EvictIdle => {
            state.pool.evict_idle().await;
            Ok(WorkerResponse::Ack)
        }
        WorkerRequest::InvalidateProfile { profile_id } => {
            state.pool.invalidate_profile(&profile_id).await;
            Ok(WorkerResponse::Ack)
        }
        WorkerRequest::Cancel { .. } | WorkerRequest::Shutdown => Ok(WorkerResponse::Ack),
    }
}

async fn lookup_session(
    state: &WorkerState,
    session_id: u64,
) -> Result<Arc<Mutex<LocalDatabaseSession>>, DbError> {
    state
        .sessions
        .lock()
        .await
        .get(&session_id)
        .cloned()
        .ok_or_else(|| {
            DbError::ConnectionFailed(format!("database session `{session_id}` is closed"))
        })
}
