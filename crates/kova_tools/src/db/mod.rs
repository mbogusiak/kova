//! Headless database connection engine, isolated driver worker lifecycle (`KOVA-111`),
//! pooling, secret storage, SSH tunneling, schema introspection, and DDL generation.
//!
//! Serves as the backend engine for Epic E12 (`KOVA-067` Database Explorer,
//! `KOVA-068` Query Console, and `KOVA-069` Data Grid & Export) and Epic E19
//! (`KOVA-107`, `KOVA-110`, `KOVA-111`).

pub mod ddl;
pub mod discovery;
pub mod error;
pub mod hibernation;
#[cfg(feature = "db-drivers")]
pub mod introspect;
pub mod memory_probe;
pub mod model;
pub mod pool;
pub mod secrets;
pub mod ssh;
pub mod worker;

mod driver;

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

pub use ddl::{generate_ddl, generate_ddl_from_catalog};
pub use discovery::{
    DiscoveredProfile, discover_project_databases, discover_project_databases_for_project,
};
pub use driver::{ensure_read_only_sql, is_explain_sql, wrap_explain_sql};
pub use error::DbError;
pub use hibernation::{
    DbBackendFuture, DbConnectionStateSnapshot, DbHibernationBackend, DbSessionPhase, DbWakeResult,
    ProjectDbHibernationManager, SavedSqlTab, SupervisorDbHibernationBackend,
};

/// Default maximum number of rows returned for SQL console / grid preview (`KOVA-109`).
pub const DEFAULT_PREVIEW_ROW_LIMIT: usize = 100;

/// Whether `kova_tools` was compiled with the optional `db-drivers` feature (`KOVA-111`).
///
/// The main `kova` IDE binary MUST compile with this set to `false` so pre-open DB driver
/// RAM is literally `0 MB`; only the isolated `kova-db-worker` helper enables `db-drivers`.
pub const DB_DRIVERS_COMPILED_IN: bool = cfg!(feature = "db-drivers");
pub use kova_config::{
    ConnectionProfile, ConnectionScope, DatabaseDialect, DatabasesDocument, DbDriverIsolationMode,
    DbDriverLifecyclePolicy, EnvironmentTag, KovaPaths, PasswordStorage, PoolConfig, SshAuthMethod,
    SshTunnelConfig, SslConfig, SslMode,
};
pub use memory_probe::{
    DEFAULT_HELPER_PROCESS_NAME, DEFAULT_MAX_SYMBOL_SAMPLES, DbMemoryProbeReport, DriverFamily,
    HelperProcessSample, LoadedDriverImage, PROBE_SCHEMA_VERSION, ProbeConfig, ProbeError,
    ProbePhase, ProcessMemorySnapshot, StaticDriverSymbolHit, run_probe,
};
pub use model::{
    CellValue, ColumnInfo, ConnectionTestSuccess, DbObjectKind, ForeignKeyInfo, ForeignKeyRef,
    FunctionInfo, FunctionKind, IndexInfo, IntrospectionScope, ParameterizedStatement,
    QueryCancelHandle, QueryResultSet, ResultColumn, SchemaCatalog, SchemaInfo, SequenceInfo,
    TableInfo, TransactionMode, ViewInfo,
};
pub use pool::{DatabaseSession, PoolManager, test_connection};
#[cfg(target_os = "linux")]
pub use secrets::LinuxSecretServiceStore;
#[cfg(target_os = "macos")]
pub use secrets::MacOsKeychainStore;
pub use secrets::{
    ConnectionSecrets, InMemorySecretStore, KEYCHAIN_SERVICE_NAME, SecretFuture, SecretKind,
    SecretStore, default_secret_store, delete_profile_secrets, load_profile_secrets,
    resolve_profile_secrets, save_profile_secrets,
};
pub use ssh::SshTunnelGuard;
use tokio::sync::RwLock;
pub use worker::{
    DbWorkerState, DbWorkerSupervisor, HibernateOutcome, MemoryBudgetCheck, WORKER_BIN_ENV_VAR,
    WORKER_PROTOCOL_VERSION, WorkerStatusSnapshot, resolve_worker_binary,
};

use crate::db::worker::{WireSecrets, WorkerRequest, WorkerResponse};

/// High-level facade coordinating persistent `databases.toml` profiles, OS/session
/// secret storage, isolated `kova-db-worker` lifecycle, connection pools, pinned
/// query console sessions, introspection, and DDL generation.
pub struct DatabaseEngine {
    databases_path: Option<PathBuf>,
    document: RwLock<DatabasesDocument>,
    keychain_store: Arc<dyn SecretStore>,
    session_store: Arc<InMemorySecretStore>,
    supervisor: Arc<DbWorkerSupervisor>,
    pool: Arc<PoolManager>,
}

impl fmt::Debug for DatabaseEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatabaseEngine")
            .field("databases_path", &self.databases_path)
            .field("supervisor", &self.supervisor)
            .field("pool", &self.pool)
            .finish_non_exhaustive()
    }
}

impl DatabaseEngine {
    /// Initializes [`DatabaseEngine`] from [`KovaPaths::databases_file`] and the
    /// platform-default OS keychain store.
    ///
    /// Starts in [`DbWorkerState::Dormant`] with `0 B` driver RAM.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if an existing `databases.toml` is unreadable or invalid.
    pub fn from_paths(paths: &KovaPaths) -> Result<Self, DbError> {
        Self::new(paths.databases_file())
    }

    /// Initializes [`DatabaseEngine`] backed by `databases_path` and the platform
    /// OS keychain store.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if an existing `databases.toml` is unreadable or invalid.
    pub fn new(databases_path: PathBuf) -> Result<Self, DbError> {
        Self::with_secret_store(databases_path, default_secret_store())
    }

    /// Initializes [`DatabaseEngine`] with an injected [`SecretStore`] (for example
    /// [`InMemorySecretStore`] in headless tests).
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if an existing `databases.toml` is unreadable or invalid.
    pub fn with_secret_store(
        databases_path: PathBuf,
        keychain_store: Arc<dyn SecretStore>,
    ) -> Result<Self, DbError> {
        let doc = DatabasesDocument::load_or_default(&databases_path)?;
        let policy = doc.driver_lifecycle_policy().clone();
        let supervisor = Arc::new(DbWorkerSupervisor::new(policy));
        let pool = Arc::new(PoolManager::with_supervisor(Arc::clone(&supervisor)));
        Ok(Self {
            databases_path: Some(databases_path),
            document: RwLock::new(doc),
            keychain_store,
            session_store: Arc::new(InMemorySecretStore::new()),
            supervisor,
            pool,
        })
    }

    /// Creates an ephemeral in-memory [`DatabaseEngine`] with no disk persistence
    /// and an [`InMemorySecretStore`]. Starts dormant (`0 B` driver RAM).
    ///
    /// # Panics
    ///
    /// Never panics unless the built-in empty TOML template fails to parse.
    #[must_use]
    pub fn in_memory() -> Self {
        let doc = DatabasesDocument::default_template()
            .unwrap_or_else(|_| unreachable_template_fallback());
        let policy = doc.driver_lifecycle_policy().clone();
        let supervisor = Arc::new(DbWorkerSupervisor::new(policy));
        let pool = Arc::new(PoolManager::with_supervisor(Arc::clone(&supervisor)));
        Self {
            databases_path: None,
            document: RwLock::new(doc),
            keychain_store: Arc::new(InMemorySecretStore::new()),
            session_store: Arc::new(InMemorySecretStore::new()),
            supervisor,
            pool,
        }
    }

    /// Creates an ephemeral in-memory [`DatabaseEngine`] configured with a custom
    /// [`DbDriverLifecyclePolicy`] and optional explicit `kova-db-worker` binary path.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Validation`] if `policy` violates range bounds.
    pub fn in_memory_with_worker(
        policy: DbDriverLifecyclePolicy,
        worker_binary: Option<PathBuf>,
    ) -> Result<Self, DbError> {
        policy.validate()?;
        let doc = DatabasesDocument::default_template()
            .unwrap_or_else(|_| unreachable_template_fallback());
        let supervisor = match worker_binary {
            Some(path) => Arc::new(DbWorkerSupervisor::with_binary(policy, path)),
            None => Arc::new(DbWorkerSupervisor::new(policy)),
        };
        let pool = Arc::new(PoolManager::with_supervisor(Arc::clone(&supervisor)));
        Ok(Self {
            databases_path: None,
            document: RwLock::new(doc),
            keychain_store: Arc::new(InMemorySecretStore::new()),
            session_store: Arc::new(InMemorySecretStore::new()),
            supervisor,
            pool,
        })
    }

    /// Overrides the `kova-db-worker` binary path used by this engine's supervisor.
    pub async fn set_worker_binary(&self, path: Option<PathBuf>) {
        self.supervisor.set_binary_override(path).await;
    }

    /// Returns the active [`DbDriverLifecyclePolicy`].
    pub async fn lifecycle_policy(&self) -> DbDriverLifecyclePolicy {
        self.supervisor.policy().await
    }

    /// Updates and persists (when file-backed) the [`DbDriverLifecyclePolicy`].
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] on validation or disk persistence failures.
    pub async fn set_lifecycle_policy(
        &self,
        policy: &DbDriverLifecyclePolicy,
    ) -> Result<(), DbError> {
        policy.validate()?;
        {
            let mut doc = self.document.write().await;
            doc.set_driver_lifecycle_policy(policy)?;
            if let Some(path) = self.databases_path.as_deref() {
                doc.save_to_file(path)?;
            }
        }
        self.supervisor.set_policy(policy.clone()).await
    }

    /// Returns the current lifecycle state of the isolated `kova-db-worker` helper.
    pub async fn worker_state(&self) -> DbWorkerState {
        self.supervisor.state().await
    }

    /// Returns the OS PID of the active `kova-db-worker` process, or `None` when dormant.
    pub async fn worker_pid(&self) -> Option<u32> {
        self.supervisor.worker_pid().await
    }

    /// Queries the live `kova-db-worker` pool/session/dialect status without spawning a worker.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the active worker fails to respond or crashes.
    pub async fn worker_status(&self) -> Result<Option<WorkerStatusSnapshot>, DbError> {
        self.supervisor.status_if_running().await
    }

    /// Notifies the engine that the Database panel was closed, triggering hibernation
    /// when `hibernate_on_panel_close` is enabled and no uncommitted transactions are open.
    pub async fn on_panel_closed(&self) -> HibernateOutcome {
        self.supervisor.on_panel_closed().await
    }

    /// Hibernates the worker if idle for at least `idle_hibernate_secs` with no open transactions.
    pub async fn hibernate_if_idle(&self) -> HibernateOutcome {
        self.supervisor.hibernate_if_idle().await
    }

    /// Gracefully hibernates the worker unless pinned sessions hold uncommitted transactions.
    pub async fn hibernate(&self) -> HibernateOutcome {
        self.supervisor.hibernate(false).await
    }

    /// Unconditionally hibernates and reaps the worker (rolling back any uncommitted transactions).
    pub async fn force_hibernate(&self) -> HibernateOutcome {
        self.supervisor.hibernate(true).await
    }

    /// Checks live worker RSS against `DbDriverLifecyclePolicy::max_helper_rss_mib`.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::ConnectionFailed`] if probing the active worker PID fails.
    pub async fn check_worker_memory_budget(&self) -> Result<MemoryBudgetCheck, DbError> {
        self.supervisor.check_memory_budget().await
    }

    /// Returns a snapshot of all configured connection profiles (never spawns `kova-db-worker`).
    pub async fn profiles(&self) -> Vec<ConnectionProfile> {
        self.document.read().await.profiles().to_vec()
    }

    /// Returns all connection profiles visible for `project_id` (global + matching project).
    pub async fn profiles_for_project(&self, project_id: Option<&str>) -> Vec<ConnectionProfile> {
        self.document
            .read()
            .await
            .profiles_for_project(project_id)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Returns the remembered data source ID for `project_id`, if valid and visible.
    pub async fn selected_profile_for_project(&self, project_id: &str) -> Option<String> {
        self.document
            .read()
            .await
            .selected_profile_for_project(project_id)
            .map(str::to_owned)
    }

    /// Updates the remembered data source selection for `project_id` without copying
    /// or mutating credentials.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] on validation or persistence failures.
    pub async fn set_selected_profile_for_project(
        &self,
        project_id: &str,
        profile_id: Option<&str>,
    ) -> Result<(), DbError> {
        let mut doc = self.document.write().await;
        doc.set_selected_profile_for_project(project_id, profile_id)?;
        if let Some(path) = self.databases_path.as_deref() {
            doc.save_to_file(path)?;
        }
        Ok(())
    }

    /// Looks up a configured profile by `profile_id` (never spawns `kova-db-worker`).
    pub async fn profile(&self, profile_id: &str) -> Option<ConnectionProfile> {
        self.document.read().await.profile(profile_id).cloned()
    }

    /// Inserts or updates `profile`, persists `databases.toml` (when file-backed),
    /// routes optional `secrets` according to `profile.password_storage`, and
    /// invalidates any cached pool for `profile.id` (without spawning `kova-db-worker`).
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] on validation, disk persistence, or secret store errors.
    pub async fn upsert_profile(
        &self,
        profile: &ConnectionProfile,
        secrets: Option<&ConnectionSecrets>,
    ) -> Result<(), DbError> {
        profile.validate()?;
        {
            let mut doc = self.document.write().await;
            doc.upsert_profile(profile)?;
            if let Some(path) = self.databases_path.as_deref() {
                doc.save_to_file(path)?;
            }
        }

        if let Some(sec) = secrets {
            match profile.password_storage {
                PasswordStorage::Keychain => {
                    save_profile_secrets(self.keychain_store.as_ref(), &profile.id, sec).await?;
                    delete_profile_secrets(self.session_store.as_ref(), &profile.id).await?;
                }
                PasswordStorage::SessionOnly => {
                    save_profile_secrets(self.session_store.as_ref(), &profile.id, sec).await?;
                    drop(delete_profile_secrets(self.keychain_store.as_ref(), &profile.id).await);
                }
                PasswordStorage::Prompt => {
                    delete_profile_secrets(self.session_store.as_ref(), &profile.id).await?;
                    drop(delete_profile_secrets(self.keychain_store.as_ref(), &profile.id).await);
                }
            }
        }

        self.pool.invalidate_profile(&profile.id).await;
        Ok(())
    }

    /// Removes a connection profile by `profile_id`, invalidates its pool, and clears
    /// stored secrets. Returns `true` if the profile existed.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] on disk persistence or secret store errors.
    pub async fn remove_profile(&self, profile_id: &str) -> Result<bool, DbError> {
        self.pool.invalidate_profile(profile_id).await;

        let removed = {
            let mut doc = self.document.write().await;
            let changed = doc.remove_profile(profile_id)?;
            if changed && let Some(path) = self.databases_path.as_deref() {
                doc.save_to_file(path)?;
            }
            changed
        };

        delete_profile_secrets(self.session_store.as_ref(), profile_id).await?;
        drop(delete_profile_secrets(self.keychain_store.as_ref(), profile_id).await);
        Ok(removed)
    }

    /// Tests connectivity to `profile` using an ephemeral connection inside `kova-db-worker`
    /// without modifying connection pools.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] on validation, secret resolution, worker startup, tunnel, or connection errors.
    pub async fn test_connection_for_profile(
        &self,
        profile: &ConnectionProfile,
        secrets_override: Option<&ConnectionSecrets>,
        cancel: &QueryCancelHandle,
    ) -> Result<ConnectionTestSuccess, DbError> {
        let secrets = resolve_profile_secrets(
            profile,
            secrets_override,
            self.session_store.as_ref(),
            self.keychain_store.as_ref(),
        )
        .await?;
        pool::test_connection_via_supervisor(&self.supervisor, profile, &secrets, cancel).await
    }

    /// Executes a SQL statement or script against `profile_id` using a pooled connection
    /// inside `kova-db-worker`.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the profile is missing, connection fails, or SQL fails.
    pub async fn execute(
        &self,
        profile_id: &str,
        sql: &str,
        max_rows: usize,
        schema: Option<&str>,
        secrets_override: Option<&ConnectionSecrets>,
        cancel: &QueryCancelHandle,
    ) -> Result<QueryResultSet, DbError> {
        let (profile, secrets) = self
            .load_profile_and_secrets(profile_id, secrets_override)
            .await?;
        driver::ensure_read_only_for_dialect(profile.dialect, profile.effective_read_only(), sql)?;
        let reply = self
            .supervisor
            .request(
                WorkerRequest::Execute {
                    profile,
                    secrets: WireSecrets::from(&secrets),
                    sql: sql.to_owned(),
                    max_rows,
                    schema: schema.map(str::to_owned),
                },
                cancel,
            )
            .await?;
        match reply {
            WorkerResponse::QueryResult(result) => Ok(result),
            other => Err(DbError::ConnectionFailed(format!(
                "unexpected worker reply to Execute: {other:?}"
            ))),
        }
    }

    /// Executes a parameterized SQL statement against `profile_id` using a pooled connection
    /// inside `kova-db-worker`.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the profile is missing, connection fails, or SQL fails.
    pub async fn execute_params(
        &self,
        profile_id: &str,
        stmt: &ParameterizedStatement,
        max_rows: usize,
        schema: Option<&str>,
        secrets_override: Option<&ConnectionSecrets>,
        cancel: &QueryCancelHandle,
    ) -> Result<QueryResultSet, DbError> {
        let (profile, secrets) = self
            .load_profile_and_secrets(profile_id, secrets_override)
            .await?;
        driver::ensure_read_only_for_dialect(
            profile.dialect,
            profile.effective_read_only(),
            &stmt.sql,
        )?;
        let reply = self
            .supervisor
            .request(
                WorkerRequest::ExecuteParams {
                    profile,
                    secrets: WireSecrets::from(&secrets),
                    stmt: stmt.clone(),
                    max_rows,
                    schema: schema.map(str::to_owned),
                },
                cancel,
            )
            .await?;
        match reply {
            WorkerResponse::QueryResult(result) => Ok(result),
            other => Err(DbError::ConnectionFailed(format!(
                "unexpected worker reply to ExecuteParams: {other:?}"
            ))),
        }
    }

    /// Opens a pinned [`DatabaseSession`] for an interactive query console tab (`KOVA-068`).
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the profile is missing or acquiring a connection fails.
    pub async fn open_session(
        &self,
        profile_id: &str,
        tx_mode: TransactionMode,
        active_schema: Option<String>,
        secrets_override: Option<&ConnectionSecrets>,
        cancel: &QueryCancelHandle,
    ) -> Result<DatabaseSession, DbError> {
        let (profile, secrets) = self
            .load_profile_and_secrets(profile_id, secrets_override)
            .await?;
        let read_only = profile.effective_read_only();
        let reply = self
            .supervisor
            .request(
                WorkerRequest::OpenSession {
                    profile,
                    secrets: WireSecrets::from(&secrets),
                    tx_mode,
                    active_schema: active_schema.clone(),
                },
                cancel,
            )
            .await?;
        match reply {
            WorkerResponse::SessionOpened {
                session_id,
                dialect,
            } => Ok(DatabaseSession::new(
                Arc::clone(&self.supervisor),
                session_id,
                dialect,
                read_only,
                tx_mode,
                active_schema,
            )),
            other => Err(DbError::ConnectionFailed(format!(
                "unexpected worker reply to OpenSession: {other:?}"
            ))),
        }
    }

    /// Lists visible schemas / databases for `profile_id`.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the profile is missing or introspection fails.
    pub async fn list_schemas(
        &self,
        profile_id: &str,
        secrets_override: Option<&ConnectionSecrets>,
        cancel: &QueryCancelHandle,
    ) -> Result<Vec<String>, DbError> {
        let (profile, secrets) = self
            .load_profile_and_secrets(profile_id, secrets_override)
            .await?;
        let reply = self
            .supervisor
            .request(
                WorkerRequest::ListSchemas {
                    profile,
                    secrets: WireSecrets::from(&secrets),
                },
                cancel,
            )
            .await?;
        match reply {
            WorkerResponse::Schemas { schemas } => Ok(schemas),
            other => Err(DbError::ConnectionFailed(format!(
                "unexpected worker reply to ListSchemas: {other:?}"
            ))),
        }
    }

    /// Introspects a single schema of `profile_id`.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the profile is missing or introspection fails.
    pub async fn introspect_schema(
        &self,
        profile_id: &str,
        schema: &str,
        secrets_override: Option<&ConnectionSecrets>,
        cancel: &QueryCancelHandle,
    ) -> Result<SchemaInfo, DbError> {
        let (profile, secrets) = self
            .load_profile_and_secrets(profile_id, secrets_override)
            .await?;
        let reply = self
            .supervisor
            .request(
                WorkerRequest::IntrospectSchema {
                    profile,
                    secrets: WireSecrets::from(&secrets),
                    schema: schema.to_owned(),
                },
                cancel,
            )
            .await?;
        match reply {
            WorkerResponse::SchemaInfo(info) => Ok(info),
            other => Err(DbError::ConnectionFailed(format!(
                "unexpected worker reply to IntrospectSchema: {other:?}"
            ))),
        }
    }

    /// Introspects columns, primary key, and foreign keys of a single table.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the profile is missing or introspection fails.
    pub async fn introspect_table_columns(
        &self,
        profile_id: &str,
        schema: &str,
        table: &str,
        secrets_override: Option<&ConnectionSecrets>,
        cancel: &QueryCancelHandle,
    ) -> Result<(Vec<ColumnInfo>, Vec<String>, Vec<ForeignKeyInfo>), DbError> {
        let (profile, secrets) = self
            .load_profile_and_secrets(profile_id, secrets_override)
            .await?;
        let reply = self
            .supervisor
            .request(
                WorkerRequest::IntrospectTableColumns {
                    profile,
                    secrets: WireSecrets::from(&secrets),
                    schema: schema.to_owned(),
                    table: table.to_owned(),
                },
                cancel,
            )
            .await?;
        match reply {
            WorkerResponse::TableColumns {
                columns,
                primary_key,
                foreign_keys,
            } => Ok((columns, primary_key, foreign_keys)),
            other => Err(DbError::ConnectionFailed(format!(
                "unexpected worker reply to IntrospectTableColumns: {other:?}"
            ))),
        }
    }

    /// Introspects the entire schema catalog of `profile_id`.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the profile is missing or introspection fails.
    pub async fn introspect_catalog(
        &self,
        profile_id: &str,
        secrets_override: Option<&ConnectionSecrets>,
        cancel: &QueryCancelHandle,
    ) -> Result<SchemaCatalog, DbError> {
        let (profile, secrets) = self
            .load_profile_and_secrets(profile_id, secrets_override)
            .await?;
        let reply = self
            .supervisor
            .request(
                WorkerRequest::IntrospectCatalog {
                    profile,
                    secrets: WireSecrets::from(&secrets),
                },
                cancel,
            )
            .await?;
        match reply {
            WorkerResponse::SchemaCatalog(catalog) => Ok(catalog),
            other => Err(DbError::ConnectionFailed(format!(
                "unexpected worker reply to IntrospectCatalog: {other:?}"
            ))),
        }
    }

    /// Introspects `schema` and generates dialect-appropriate DDL for `object_name`.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the profile, schema, or object is missing, or introspection fails.
    pub async fn generate_object_ddl(
        &self,
        profile_id: &str,
        schema: &str,
        kind: DbObjectKind,
        object_name: &str,
        secrets_override: Option<&ConnectionSecrets>,
        cancel: &QueryCancelHandle,
    ) -> Result<String, DbError> {
        let (profile, secrets) = self
            .load_profile_and_secrets(profile_id, secrets_override)
            .await?;
        let dialect = profile.dialect;
        let reply = self
            .supervisor
            .request(
                WorkerRequest::IntrospectSchema {
                    profile,
                    secrets: WireSecrets::from(&secrets),
                    schema: schema.to_owned(),
                },
                cancel,
            )
            .await?;
        let schema_info = match reply {
            WorkerResponse::SchemaInfo(info) => info,
            other => {
                return Err(DbError::ConnectionFailed(format!(
                    "unexpected worker reply to IntrospectSchema: {other:?}"
                )));
            }
        };
        generate_ddl(dialect, &schema_info, kind, object_name)
    }

    /// Evicts idle or unhealthy connections across all pools (no-op when dormant).
    pub async fn evict_idle(&self) {
        self.pool.evict_idle().await;
    }

    /// Invalidates any active pool and SSH tunnel for `profile_id` (no-op when dormant).
    pub async fn invalidate_profile(&self, profile_id: &str) {
        self.pool.invalidate_profile(profile_id).await;
    }

    /// Shuts down and reaps `kova-db-worker`, closing all pools and SSH tunnels.
    pub async fn shutdown(&self) {
        self.pool.shutdown().await;
    }

    /// Returns a reference to the underlying [`PoolManager`].
    #[must_use]
    pub fn pool_manager(&self) -> &PoolManager {
        &self.pool
    }

    /// Returns a reference to the underlying [`DbWorkerSupervisor`].
    #[must_use]
    pub fn worker_supervisor(&self) -> &DbWorkerSupervisor {
        &self.supervisor
    }

    async fn load_profile_and_secrets(
        &self,
        profile_id: &str,
        secrets_override: Option<&ConnectionSecrets>,
    ) -> Result<(ConnectionProfile, ConnectionSecrets), DbError> {
        let profile = self.profile(profile_id).await.ok_or_else(|| {
            DbError::Validation(format!("unknown database profile `{profile_id}`"))
        })?;
        let secrets = resolve_profile_secrets(
            &profile,
            secrets_override,
            self.session_store.as_ref(),
            self.keychain_store.as_ref(),
        )
        .await?;
        Ok((profile, secrets))
    }
}

fn unreachable_template_fallback() -> DatabasesDocument {
    unreachable!("built-in empty databases.toml template must always be valid")
}
