//! Connection pooling, pinned transaction sessions, and ephemeral connection testing.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kova_config::{ConnectionProfile, DatabaseDialect};
use tokio::sync::{Mutex, OwnedSemaphorePermit, RwLock, Semaphore};

use crate::db::driver::{
    DbConnection, await_with_cancel_and_timeout, ensure_read_only_sql, open_connection,
};
use crate::db::error::DbError;
use crate::db::model::{
    CellValue, ConnectionTestSuccess, ParameterizedStatement, QueryCancelHandle, QueryResultSet,
    TransactionMode,
};
use crate::db::secrets::ConnectionSecrets;
use crate::db::ssh::SshTunnelGuard;

struct IdleConnection {
    conn: Box<dyn DbConnection>,
    last_used: Instant,
}

impl fmt::Debug for IdleConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdleConnection")
            .field("dialect", &self.conn.dialect())
            .field("idle_for_ms", &self.last_used.elapsed().as_millis())
            .finish()
    }
}

struct ProfilePool {
    profile: ConnectionProfile,
    secrets: ConnectionSecrets,
    semaphore: Arc<Semaphore>,
    idle: Arc<Mutex<VecDeque<IdleConnection>>>,
    tunnel: Mutex<Option<Arc<SshTunnelGuard>>>,
}

impl fmt::Debug for ProfilePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProfilePool")
            .field("profile_id", &self.profile.id)
            .field("dialect", &self.profile.dialect)
            .finish_non_exhaustive()
    }
}

impl ProfilePool {
    fn new(profile: ConnectionProfile, secrets: ConnectionSecrets) -> Self {
        let permits = effective_max_connections(&profile);
        Self {
            profile,
            secrets,
            semaphore: Arc::new(Semaphore::new(permits)),
            idle: Arc::new(Mutex::new(VecDeque::new())),
            tunnel: Mutex::new(None),
        }
    }

    async fn ensure_tunnel(
        &self,
        cancel: &QueryCancelHandle,
    ) -> Result<Option<(String, u16)>, DbError> {
        if !self.profile.ssh.enabled || self.profile.dialect.is_file_based() {
            return Ok(None);
        }
        let mut guard = self.tunnel.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(Some(existing.local_endpoint()));
        }
        let tunnel = Arc::new(SshTunnelGuard::start(&self.profile, &self.secrets, cancel).await?);
        let endpoint = tunnel.local_endpoint();
        *guard = Some(tunnel);
        Ok(Some(endpoint))
    }

    async fn evict_idle(&self) {
        let ttl_secs = self.profile.pool.idle_timeout_secs;
        if ttl_secs == 0 {
            return;
        }
        let ttl = Duration::from_secs(ttl_secs);
        let mut idle = self.idle.lock().await;
        idle.retain(|entry| entry.last_used.elapsed() < ttl && entry.conn.is_healthy());
    }
}

fn effective_max_connections(profile: &ConnectionProfile) -> usize {
    if profile.dialect == DatabaseDialect::Sqlite
        && profile.file_path.as_deref() == Some(Path::new(":memory:"))
    {
        // SQLite `:memory:` creates an isolated database per connection, so pin to 1.
        return 1;
    }
    usize::try_from(profile.pool.max_connections.max(1)).unwrap_or(4)
}

/// Manages lazy connection pools and SSH bastion tunnels keyed by `profile.id`.
#[derive(Debug, Default)]
pub struct PoolManager {
    pools: RwLock<HashMap<String, Arc<ProfilePool>>>,
}

impl PoolManager {
    /// Creates an empty [`PoolManager`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires a healthy pooled connection for `profile`, opening a new connection
    /// (and lazy SSH tunnel if configured) when no idle connection is available.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if validation, permit acquisition, SSH tunneling, or
    /// driver connection fails.
    pub async fn acquire(
        &self,
        profile: &ConnectionProfile,
        secrets: &ConnectionSecrets,
        cancel: &QueryCancelHandle,
    ) -> Result<PooledConnection, DbError> {
        profile.validate()?;
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }

        let pool = self.get_or_create_pool(profile, secrets).await;
        let connect_timeout = Duration::from_secs(profile.pool.connect_timeout_secs.max(1));

        let permit = await_with_cancel_and_timeout(
            async {
                Arc::clone(&pool.semaphore)
                    .acquire_owned()
                    .await
                    .map_err(|_| DbError::ConnectionFailed("connection pool closed".to_owned()))
            },
            Some(connect_timeout),
            "acquire pool connection",
            cancel,
        )
        .await?;

        let idle_ttl_secs = profile.pool.idle_timeout_secs;
        let maybe_reused = {
            let mut idle = pool.idle.lock().await;
            let mut chosen = None;
            while let Some(entry) = idle.pop_front() {
                let expired = idle_ttl_secs > 0
                    && entry.last_used.elapsed() >= Duration::from_secs(idle_ttl_secs);
                if !expired && entry.conn.is_healthy() {
                    chosen = Some(entry.conn);
                    break;
                }
            }
            chosen
        };

        let conn = if let Some(reused) = maybe_reused {
            reused
        } else {
            let endpoint = pool.ensure_tunnel(cancel).await?;
            open_connection(profile, secrets, endpoint, cancel).await?
        };

        Ok(PooledConnection {
            conn: Some(conn),
            idle_queue: Arc::clone(&pool.idle),
            _permit: permit,
            discard: false,
        })
    }

    /// Evicts idle or unhealthy connections across all active profile pools.
    pub async fn evict_idle(&self) {
        let pools: Vec<Arc<ProfilePool>> = {
            let guard = self.pools.read().await;
            guard.values().cloned().collect()
        };
        for pool in pools {
            pool.evict_idle().await;
        }
    }

    /// Closes and removes the pool (and any active SSH tunnel) for `profile_id`.
    pub async fn invalidate_profile(&self, profile_id: &str) {
        let removed = {
            let mut guard = self.pools.write().await;
            guard.remove(profile_id)
        };
        if let Some(pool) = removed {
            pool.semaphore.close();
            let mut idle = pool.idle.lock().await;
            idle.clear();
            let mut tunnel = pool.tunnel.lock().await;
            *tunnel = None;
        }
    }

    /// Closes all pools and SSH tunnels managed by this [`PoolManager`].
    pub async fn shutdown(&self) {
        let removed: Vec<Arc<ProfilePool>> = {
            let mut guard = self.pools.write().await;
            guard.drain().map(|(_, p)| p).collect()
        };
        for pool in removed {
            pool.semaphore.close();
            let mut idle = pool.idle.lock().await;
            idle.clear();
            let mut tunnel = pool.tunnel.lock().await;
            *tunnel = None;
        }
    }

    /// Returns the number of currently active profile pools.
    pub async fn active_pool_count(&self) -> usize {
        self.pools.read().await.len()
    }

    async fn get_or_create_pool(
        &self,
        profile: &ConnectionProfile,
        secrets: &ConnectionSecrets,
    ) -> Arc<ProfilePool> {
        {
            let guard = self.pools.read().await;
            if let Some(existing) = guard.get(&profile.id)
                && existing.profile == *profile
                && existing.secrets == *secrets
            {
                return Arc::clone(existing);
            }
        }

        let mut guard = self.pools.write().await;
        if let Some(existing) = guard.get(&profile.id) {
            if existing.profile == *profile && existing.secrets == *secrets {
                return Arc::clone(existing);
            }
            existing.semaphore.close();
        }
        let fresh = Arc::new(ProfilePool::new(profile.clone(), secrets.clone()));
        guard.insert(profile.id.clone(), Arc::clone(&fresh));
        fresh
    }
}

/// RAII lease of a pooled database connection that returns healthy connections to the pool on drop.
pub struct PooledConnection {
    conn: Option<Box<dyn DbConnection>>,
    idle_queue: Arc<Mutex<VecDeque<IdleConnection>>>,
    _permit: OwnedSemaphorePermit,
    discard: bool,
}

impl fmt::Debug for PooledConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PooledConnection")
            .field("discard", &self.discard)
            .field("has_conn", &self.conn.is_some())
            .finish_non_exhaustive()
    }
}

impl PooledConnection {
    pub(crate) fn conn(&self) -> Result<&dyn DbConnection, DbError> {
        self.conn
            .as_deref()
            .ok_or_else(|| DbError::ConnectionFailed("connection already released".to_owned()))
    }

    /// Marks this connection to be dropped instead of returned to the idle pool.
    pub fn mark_unhealthy(&mut self) {
        self.discard = true;
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        if self.discard {
            return;
        }
        let Some(conn) = self.conn.take() else {
            return;
        };
        if !conn.is_healthy() {
            return;
        }
        if let Ok(mut idle) = self.idle_queue.try_lock() {
            idle.push_back(IdleConnection {
                conn,
                last_used: Instant::now(),
            });
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let queue = Arc::clone(&self.idle_queue);
            drop(handle.spawn(async move {
                let mut idle = queue.lock().await;
                idle.push_back(IdleConnection {
                    conn,
                    last_used: Instant::now(),
                });
            }));
        }
    }
}

/// Pinned database session for an interactive SQL console tab (`KOVA-068` / `KOVA-069`).
///
/// Supports both [`TransactionMode::Auto`] and [`TransactionMode::Manual`], keeping a
/// physical connection pinned while `in_transaction` is `true` and safely discarding
/// dirty transactions on drop or rolling back on [`Self::close`].
#[derive(Debug)]
pub struct DatabaseSession {
    lease: PooledConnection,
    read_only: bool,
    tx_mode: TransactionMode,
    in_transaction: bool,
    active_schema: Option<String>,
}

impl DatabaseSession {
    pub(crate) fn new(
        lease: PooledConnection,
        read_only: bool,
        tx_mode: TransactionMode,
        active_schema: Option<String>,
    ) -> Self {
        Self {
            lease,
            read_only,
            tx_mode,
            in_transaction: false,
            active_schema,
        }
    }

    /// Returns the dialect of the pinned connection.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::ConnectionFailed`] if the session has already been closed.
    pub fn dialect(&self) -> Result<DatabaseDialect, DbError> {
        Ok(self.lease.conn()?.dialect())
    }

    /// Returns `true` when this session enforces read-only execution.
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns the configured transaction mode (`Auto` or `Manual`).
    #[must_use]
    pub const fn transaction_mode(&self) -> TransactionMode {
        self.tx_mode
    }

    /// Updates the transaction mode for subsequent statements.
    pub fn set_transaction_mode(&mut self, mode: TransactionMode) {
        self.tx_mode = mode;
    }

    /// Returns `true` if a manual transaction is currently open on this session.
    #[must_use]
    pub const fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    /// Returns the active schema context, if any.
    #[must_use]
    pub fn active_schema(&self) -> Option<&str> {
        self.active_schema.as_deref()
    }

    /// Updates the active schema context applied before query execution.
    pub fn set_active_schema(&mut self, schema: Option<String>) {
        self.active_schema = schema;
    }

    /// Executes a SQL script on the pinned session connection.
    ///
    /// When [`TransactionMode::Manual`] is active and no transaction is open yet,
    /// begins a transaction automatically prior to running `sql`.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] from driver execution or transaction start.
    pub async fn execute(
        &mut self,
        sql: &str,
        max_rows: usize,
        cancel: &QueryCancelHandle,
    ) -> Result<QueryResultSet, DbError> {
        ensure_read_only_sql(self.read_only, sql)?;
        if self.tx_mode == TransactionMode::Manual && !self.in_transaction {
            self.begin(cancel).await?;
        }
        let schema = self.active_schema.as_deref();
        let conn = self.lease.conn()?;
        conn.execute(sql, max_rows, schema, cancel).await
    }

    /// Executes a parameterized SQL statement on the pinned session connection.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] from driver execution or transaction start.
    pub async fn execute_params(
        &mut self,
        sql: &str,
        params: &[CellValue],
        max_rows: usize,
        cancel: &QueryCancelHandle,
    ) -> Result<QueryResultSet, DbError> {
        ensure_read_only_sql(self.read_only, sql)?;
        if self.tx_mode == TransactionMode::Manual && !self.in_transaction {
            self.begin(cancel).await?;
        }
        let schema = self.active_schema.as_deref();
        let conn = self.lease.conn()?;
        conn.execute_params(sql, params, max_rows, schema, cancel)
            .await
    }

    /// Executes a batch of parameterized statements atomically inside a transaction (`KOVA-069`).
    ///
    /// If the session is in [`TransactionMode::Auto`] and not already in a transaction,
    /// wraps the batch in `BEGIN` ... `COMMIT` (rolling back on any failure). If already in
    /// [`TransactionMode::Manual`], executes inside the open transaction (opening one if needed)
    /// and leaves commit/rollback to the caller.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::ReadOnlyViolation`] if `read_only` is `true`, or any query error
    /// from the batch (after rolling back an auto-started transaction).
    pub async fn execute_batch_in_transaction(
        &mut self,
        statements: &[ParameterizedStatement],
        cancel: &QueryCancelHandle,
    ) -> Result<u64, DbError> {
        if self.read_only {
            return Err(DbError::ReadOnlyViolation(
                "cell edit batch is blocked on a read-only connection".to_owned(),
            ));
        }

        let started_local_tx = !self.in_transaction;
        if started_local_tx {
            self.begin(cancel).await?;
        }

        let mut total_affected = 0u64;
        for stmt in statements {
            let schema = self.active_schema.clone();
            let res = self
                .lease
                .conn()?
                .execute_params(&stmt.sql, &stmt.params, 1, schema.as_deref(), cancel)
                .await;
            match res {
                Ok(out) => {
                    total_affected = total_affected.saturating_add(out.rows_affected.unwrap_or(0));
                }
                Err(err) => {
                    if started_local_tx {
                        drop(self.rollback().await);
                    }
                    return Err(err);
                }
            }
        }

        if started_local_tx && self.tx_mode == TransactionMode::Auto {
            self.commit(cancel).await?;
        }

        Ok(total_affected)
    }

    /// Explicitly starts a transaction on this session.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if `BEGIN` fails.
    pub async fn begin(&mut self, cancel: &QueryCancelHandle) -> Result<(), DbError> {
        if self.in_transaction {
            return Ok(());
        }
        self.lease.conn()?.begin(self.read_only, cancel).await?;
        self.in_transaction = true;
        Ok(())
    }

    /// Commits the active transaction on this session.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if `COMMIT` fails.
    pub async fn commit(&mut self, cancel: &QueryCancelHandle) -> Result<(), DbError> {
        if !self.in_transaction {
            return Ok(());
        }
        self.lease.conn()?.commit(cancel).await?;
        self.in_transaction = false;
        Ok(())
    }

    /// Rolls back the active transaction on this session.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if `ROLLBACK` fails (and marks the connection unhealthy).
    pub async fn rollback(&mut self) -> Result<(), DbError> {
        if !self.in_transaction {
            return Ok(());
        }
        let res = self.lease.conn()?.rollback().await;
        if res.is_err() {
            self.lease.mark_unhealthy();
        }
        self.in_transaction = false;
        res
    }

    /// Safely closes the session, rolling back any uncommitted transaction before
    /// returning the connection to the pool.
    pub async fn close(mut self) {
        if self.in_transaction && self.rollback().await.is_err() {
            self.lease.mark_unhealthy();
        }
    }
}

impl Drop for DatabaseSession {
    fn drop(&mut self) {
        if self.in_transaction {
            // Never return a connection with an open uncommitted transaction to the idle pool.
            self.lease.mark_unhealthy();
        }
    }
}

/// Tests connectivity with an ephemeral connection (and temporary SSH tunnel if enabled)
/// without modifying [`PoolManager`].
///
/// # Errors
///
/// Propagates [`DbError`] on validation, SSH tunnel, TLS, auth, timeout, cancellation,
/// or connectivity failure.
pub async fn test_connection(
    profile: &ConnectionProfile,
    secrets: &ConnectionSecrets,
    cancel: &QueryCancelHandle,
) -> Result<ConnectionTestSuccess, DbError> {
    profile.validate()?;
    if cancel.is_cancelled() {
        return Err(DbError::Cancelled);
    }

    let started = Instant::now();
    let tunnel = if profile.ssh.enabled && !profile.dialect.is_file_based() {
        Some(SshTunnelGuard::start(profile, secrets, cancel).await?)
    } else {
        None
    };

    let endpoint = tunnel.as_ref().map(SshTunnelGuard::local_endpoint);
    let conn = open_connection(profile, secrets, endpoint, cancel).await?;
    conn.ping(cancel).await?;

    let server_version = conn.server_version().map(str::to_owned);
    drop(conn);
    if let Some(t) = tunnel {
        t.close().await;
    }

    Ok(ConnectionTestSuccess {
        dialect: profile.dialect,
        server_version,
        latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}
