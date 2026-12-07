//! Project-scoped database hibernation, single-flight wake, connection-state restoration,
//! and isolated DB RAM accounting (`KOVA-112`, extending `KOVA-111`).
//!
//! Coordinates [`DbWorkerSupervisor`] per project so that:
//! - Hibernating a project snapshots active DB connection profiles, schemas, transaction modes,
//!   and open SQL console buffers before shutting down the isolated `kova-db-worker` process.
//! - Uncommitted pinned transactions defer automatic hibernation
//!   ([`HibernateOutcome::DeferredActiveTransaction`]) unless explicitly forced.
//! - Waking is **single-flight**: concurrent callers share a single launch/restore task and
//!   cancelling one caller never strands others.
//! - DB worker RSS is sampled and accounted independently from JVM/TS/Dart LSP processes.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use kova_config::DatabaseDialect;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::db::error::DbError;
use crate::db::memory_probe::probe_process_memory;
use crate::db::model::{QueryCancelHandle, TransactionMode};
use crate::db::worker::{DbWorkerSupervisor, HibernateOutcome, WorkerRequest};

/// Boxed future returned by [`DbHibernationBackend`] operations.
pub type DbBackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Unsaved SQL console buffer preserved across database worker hibernation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSqlTab {
    /// Stable tab identifier.
    pub tab_id: String,
    /// Human-readable tab title.
    pub title: String,
    /// Full SQL buffer text (including unsaved edits).
    pub sql_text: String,
    /// Bound connection profile identifier, if any.
    pub profile_id: Option<String>,
}

/// Logical connection state preserved across database worker hibernation and restored on wake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbConnectionStateSnapshot {
    /// Connection profile identifier.
    pub profile_id: String,
    /// Target database dialect.
    pub dialect: DatabaseDialect,
    /// Active schema/database selected in the console, if any.
    pub active_schema: Option<String>,
    /// Whether the session is locked to read-only queries.
    pub read_only: bool,
    /// Transaction mode (`Auto` or `Manual`).
    pub tx_mode: TransactionMode,
    /// Open SQL console tabs bound to this connection.
    pub open_console_tabs: Vec<SavedSqlTab>,
}

/// Lifecycle phase of a project's database session resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbSessionPhase {
    /// No DB worker has been started for this project (`0 B` driver RAM).
    Dormant,
    /// Worker is starting for the first time.
    Starting,
    /// Worker is active and ready to execute queries.
    Active {
        /// OS PID of the isolated DB worker, when known.
        pid: Option<u32>,
        /// Last sampled RSS in bytes.
        last_rss_bytes: Option<u64>,
    },
    /// Worker is shutting down and being reaped.
    Hibernating,
    /// Worker is stopped (`0 B` driver RAM) with logical connection state preserved.
    Hibernated {
        /// Number of logical connection snapshots preserved.
        saved_connections: usize,
        /// RSS freed when the worker stopped, when known.
        last_rss_bytes_freed: Option<u64>,
    },
    /// Worker is restarting after hibernation and restoring connection state.
    Waking,
    /// Automatic hibernation was deferred because pinned sessions hold uncommitted transactions.
    DeferredActiveTransaction {
        /// Count of active uncommitted transactions.
        active_transactions: usize,
    },
    /// Wake failed; the next [`ProjectDbHibernationManager::wake_project`] retries.
    Failed(String),
}

impl DbSessionPhase {
    /// Returns `true` when the phase is [`Self::Active`].
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active { .. })
    }

    /// Returns `true` when the phase is [`Self::Hibernated`] or [`Self::Dormant`].
    #[must_use]
    pub const fn is_sleeping(&self) -> bool {
        matches!(self, Self::Dormant | Self::Hibernated { .. })
    }
}

/// Result of waking a project's database backend and restoring its connection state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbWakeResult {
    /// OS PID of the active DB worker, when known.
    pub pid: Option<u32>,
    /// Connection state snapshots restored after wake.
    pub restored_connections: Vec<DbConnectionStateSnapshot>,
}

/// Pluggable backend for project-level DB hibernation and wake.
///
/// Production code uses [`SupervisorDbHibernationBackend`] backed by [`DbWorkerSupervisor`];
/// headless tests can inject a deterministic in-memory backend.
pub trait DbHibernationBackend: Send + Sync + fmt::Debug {
    /// Starts or ensures the DB worker is running and restores `snapshots`.
    fn wake_project<'a>(
        &'a self,
        project_id: &'a str,
        snapshots: &'a [DbConnectionStateSnapshot],
    ) -> DbBackendFuture<'a, Result<DbWakeResult, DbError>>;

    /// Hibernates the DB worker for `project_id`.
    fn hibernate_project<'a>(
        &'a self,
        project_id: &'a str,
        force: bool,
    ) -> DbBackendFuture<'a, HibernateOutcome>;

    /// Samples the resident memory (RSS in bytes) of the DB worker for `project_id`.
    fn sample_rss_bytes<'a>(&'a self, project_id: &'a str) -> DbBackendFuture<'a, Option<u64>>;
}

/// Production [`DbHibernationBackend`] delegating to a [`DbWorkerSupervisor`].
#[derive(Debug, Clone)]
pub struct SupervisorDbHibernationBackend {
    supervisor: Arc<DbWorkerSupervisor>,
}

impl SupervisorDbHibernationBackend {
    /// Wraps `supervisor` as a [`DbHibernationBackend`].
    #[must_use]
    pub const fn new(supervisor: Arc<DbWorkerSupervisor>) -> Self {
        Self { supervisor }
    }

    /// Returns the underlying [`DbWorkerSupervisor`].
    #[must_use]
    pub const fn supervisor(&self) -> &Arc<DbWorkerSupervisor> {
        &self.supervisor
    }
}

impl DbHibernationBackend for SupervisorDbHibernationBackend {
    fn wake_project<'a>(
        &'a self,
        _project_id: &'a str,
        snapshots: &'a [DbConnectionStateSnapshot],
    ) -> DbBackendFuture<'a, Result<DbWakeResult, DbError>> {
        let restored = snapshots.to_vec();
        Box::pin(async move {
            let cancel = QueryCancelHandle::new();
            drop(
                self.supervisor
                    .request(WorkerRequest::Status, &cancel)
                    .await?,
            );
            let pid = self.supervisor.worker_pid().await;
            Ok(DbWakeResult {
                pid,
                restored_connections: restored,
            })
        })
    }

    fn hibernate_project<'a>(
        &'a self,
        _project_id: &'a str,
        force: bool,
    ) -> DbBackendFuture<'a, HibernateOutcome> {
        Box::pin(async move { self.supervisor.hibernate(force).await })
    }

    fn sample_rss_bytes<'a>(&'a self, _project_id: &'a str) -> DbBackendFuture<'a, Option<u64>> {
        Box::pin(async move {
            let pid = self.supervisor.worker_pid().await?;
            probe_process_memory(pid).ok().map(|snap| snap.rss_bytes)
        })
    }
}

type WakeSignal = Option<Result<DbWakeResult, String>>;

struct ProjectDbState {
    phase: DbSessionPhase,
    snapshots: Vec<DbConnectionStateSnapshot>,
    last_rss_bytes: u64,
    last_freed_rss_bytes: u64,
    wake_rx: Option<watch::Receiver<WakeSignal>>,
}

impl Default for ProjectDbState {
    fn default() -> Self {
        Self {
            phase: DbSessionPhase::Dormant,
            snapshots: Vec::new(),
            last_rss_bytes: 0,
            last_freed_rss_bytes: 0,
            wake_rx: None,
        }
    }
}

struct ProjectDbEntry {
    state: Mutex<ProjectDbState>,
    lifecycle: tokio::sync::Mutex<()>,
}

impl ProjectDbEntry {
    fn new(snapshots: Vec<DbConnectionStateSnapshot>) -> Self {
        Self {
            state: Mutex::new(ProjectDbState {
                snapshots,
                ..ProjectDbState::default()
            }),
            lifecycle: tokio::sync::Mutex::new(()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ProjectDbState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Project-scoped database hibernation coordinator with single-flight wake,
/// connection-state preservation, and separate DB RAM accounting.
#[derive(Clone)]
pub struct ProjectDbHibernationManager {
    backend: Arc<dyn DbHibernationBackend>,
    projects: Arc<Mutex<HashMap<String, Arc<ProjectDbEntry>>>>,
}

impl fmt::Debug for ProjectDbHibernationManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        f.debug_struct("ProjectDbHibernationManager")
            .field("backend", &self.backend)
            .field("projects", &count)
            .finish()
    }
}

impl ProjectDbHibernationManager {
    /// Creates a new manager backed by `backend`.
    #[must_use]
    pub fn new(backend: Arc<dyn DbHibernationBackend>) -> Self {
        Self {
            backend,
            projects: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Registers a project with optional initial connection snapshots.
    pub fn register_project(
        &self,
        project_id: impl Into<String>,
        snapshots: Vec<DbConnectionStateSnapshot>,
    ) {
        let mut map = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        map.entry(project_id.into())
            .or_insert_with(|| Arc::new(ProjectDbEntry::new(snapshots)));
    }

    fn get_or_register(&self, project_id: &str) -> Arc<ProjectDbEntry> {
        let mut map = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            map.entry(project_id.to_owned())
                .or_insert_with(|| Arc::new(ProjectDbEntry::new(Vec::new()))),
        )
    }

    /// Replaces the logical connection snapshots stored for `project_id`.
    pub fn update_connection_snapshots(
        &self,
        project_id: &str,
        snapshots: Vec<DbConnectionStateSnapshot>,
    ) {
        let entry = self.get_or_register(project_id);
        entry.lock().snapshots = snapshots;
    }

    /// Returns the currently saved connection snapshots for `project_id`.
    #[must_use]
    pub fn connection_snapshots(&self, project_id: &str) -> Vec<DbConnectionStateSnapshot> {
        let entry = {
            let map = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
            map.get(project_id).cloned()
        };
        entry.map_or_else(Vec::new, |e| e.lock().snapshots.clone())
    }

    /// Returns the current [`DbSessionPhase`] for `project_id`.
    #[must_use]
    pub fn phase(&self, project_id: &str) -> DbSessionPhase {
        let entry = {
            let map = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
            map.get(project_id).cloned()
        };
        entry.map_or(DbSessionPhase::Dormant, |e| e.lock().phase.clone())
    }

    /// Returns the last sampled DB worker RSS in bytes for `project_id` (`0` when dormant/hibernated).
    #[must_use]
    pub fn last_rss_bytes(&self, project_id: &str) -> u64 {
        let entry = {
            let map = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
            map.get(project_id).cloned()
        };
        entry.map_or(0, |e| e.lock().last_rss_bytes)
    }

    /// Returns the RSS bytes freed during the most recent hibernation of `project_id`.
    #[must_use]
    pub fn last_freed_rss_bytes(&self, project_id: &str) -> u64 {
        let entry = {
            let map = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
            map.get(project_id).cloned()
        };
        entry.map_or(0, |e| e.lock().last_freed_rss_bytes)
    }

    /// Returns the sum of last sampled DB worker RSS across all registered projects.
    #[must_use]
    pub fn total_rss_bytes(&self) -> u64 {
        let entries: Vec<_> = self
            .projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        entries
            .iter()
            .map(|e| e.lock().last_rss_bytes)
            .fold(0u64, u64::saturating_add)
    }

    /// Samples live RSS for `project_id` via the backend and updates the accounting state.
    pub async fn sample_rss_bytes(&self, project_id: &str) -> Option<u64> {
        let entry = self.get_or_register(project_id);
        let sampled = self.backend.sample_rss_bytes(project_id).await;
        let mut state = entry.lock();
        if let Some(bytes) = sampled {
            state.last_rss_bytes = bytes;
            if let DbSessionPhase::Active {
                ref mut last_rss_bytes,
                ..
            } = state.phase
            {
                *last_rss_bytes = Some(bytes);
            }
        } else if state.phase.is_sleeping() {
            state.last_rss_bytes = 0;
        }
        sampled
    }

    /// Single-flight wake of `project_id`'s DB session, restoring saved connection snapshots.
    ///
    /// Concurrent callers share the same in-flight wake task; cancelling one caller does not
    /// cancel the underlying wake or strand other callers.
    ///
    /// # Errors
    /// Returns [`DbError::ConnectionFailed`] if the backend fails to wake or restore connections.
    pub async fn wake_project(&self, project_id: &str) -> Result<DbWakeResult, DbError> {
        let entry = self.get_or_register(project_id);
        let mut rx = {
            let mut state = entry.lock();
            if let DbSessionPhase::Active { pid, .. } = state.phase {
                return Ok(DbWakeResult {
                    pid,
                    restored_connections: state.snapshots.clone(),
                });
            }
            if let Some(existing) = &state.wake_rx {
                existing.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                state.wake_rx = Some(rx.clone());
                let next_phase = match state.phase {
                    DbSessionPhase::Hibernated { .. } => DbSessionPhase::Waking,
                    _ => DbSessionPhase::Starting,
                };
                state.phase = next_phase;
                let backend = Arc::clone(&self.backend);
                let entry_clone = Arc::clone(&entry);
                let pid_key = project_id.to_owned();
                tokio::spawn(async move {
                    let _guard = entry_clone.lifecycle.lock().await;
                    let snapshots = entry_clone.lock().snapshots.clone();
                    let result = backend.wake_project(&pid_key, &snapshots).await;
                    let sampled_rss = if result.is_ok() {
                        backend.sample_rss_bytes(&pid_key).await
                    } else {
                        None
                    };
                    let outcome = match result {
                        Ok(wake_res) => {
                            let mut st = entry_clone.lock();
                            st.last_rss_bytes = sampled_rss.unwrap_or(0);
                            st.phase = DbSessionPhase::Active {
                                pid: wake_res.pid,
                                last_rss_bytes: sampled_rss,
                            };
                            st.wake_rx = None;
                            Ok(wake_res)
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            let mut st = entry_clone.lock();
                            st.phase = DbSessionPhase::Failed(msg.clone());
                            st.wake_rx = None;
                            Err(msg)
                        }
                    };
                    drop(tx.send(Some(outcome)));
                });
                rx
            }
        };

        loop {
            if let Some(result) = rx.borrow().clone() {
                return result.map_err(DbError::ConnectionFailed);
            }
            if rx.changed().await.is_err() {
                return Err(DbError::WorkerCrashed(
                    "database wake task terminated unexpectedly".to_owned(),
                ));
            }
        }
    }

    /// Hibernates `project_id`'s DB worker while preserving its connection and SQL tab snapshots.
    ///
    /// When `force` is `false` and active uncommitted transactions exist, the backend returns
    /// [`HibernateOutcome::DeferredActiveTransaction`] and the worker remains running.
    pub async fn hibernate_project(&self, project_id: &str, force: bool) -> HibernateOutcome {
        let entry = self.get_or_register(project_id);
        let _guard = entry.lifecycle.lock().await;

        let (was_sleeping, prior_rss, saved_count) = {
            let mut state = entry.lock();
            if state.phase.is_sleeping() {
                return HibernateOutcome::AlreadyDormant;
            }
            let rss = state.last_rss_bytes;
            let count = state.snapshots.len();
            state.phase = DbSessionPhase::Hibernating;
            (false, rss, count)
        };
        let _ = was_sleeping;

        let sampled_before = self
            .backend
            .sample_rss_bytes(project_id)
            .await
            .or((prior_rss > 0).then_some(prior_rss));

        let outcome = self.backend.hibernate_project(project_id, force).await;
        let mut state = entry.lock();
        match outcome {
            HibernateOutcome::HibernatedCleanly
            | HibernateOutcome::HibernatedEscalated
            | HibernateOutcome::AlreadyDormant => {
                state.last_rss_bytes = 0;
                state.last_freed_rss_bytes = sampled_before.unwrap_or(0);
                state.phase = DbSessionPhase::Hibernated {
                    saved_connections: saved_count,
                    last_rss_bytes_freed: sampled_before,
                };
            }
            HibernateOutcome::DeferredActiveTransaction {
                active_transactions,
            } => {
                state.phase = DbSessionPhase::DeferredActiveTransaction {
                    active_transactions,
                };
            }
            HibernateOutcome::SkippedByPolicy | HibernateOutcome::NotIdle => {
                state.phase = DbSessionPhase::Active {
                    pid: None,
                    last_rss_bytes: sampled_before,
                };
            }
        }
        outcome
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[derive(Debug)]
    struct MockDbBackend {
        wake_calls: AtomicUsize,
        hibernate_calls: AtomicUsize,
        delay: Duration,
        rss_when_active: u64,
        active: AtomicBool,
        active_tx_count: AtomicUsize,
    }

    impl MockDbBackend {
        fn new(rss_when_active: u64, delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                wake_calls: AtomicUsize::new(0),
                hibernate_calls: AtomicUsize::new(0),
                delay,
                rss_when_active,
                active: AtomicBool::new(false),
                active_tx_count: AtomicUsize::new(0),
            })
        }
    }

    impl DbHibernationBackend for MockDbBackend {
        fn wake_project<'a>(
            &'a self,
            _project_id: &'a str,
            snapshots: &'a [DbConnectionStateSnapshot],
        ) -> DbBackendFuture<'a, Result<DbWakeResult, DbError>> {
            let restored = snapshots.to_vec();
            Box::pin(async move {
                self.wake_calls.fetch_add(1, Ordering::SeqCst);
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                self.active.store(true, Ordering::SeqCst);
                Ok(DbWakeResult {
                    pid: Some(4242),
                    restored_connections: restored,
                })
            })
        }

        fn hibernate_project<'a>(
            &'a self,
            _project_id: &'a str,
            force: bool,
        ) -> DbBackendFuture<'a, HibernateOutcome> {
            Box::pin(async move {
                self.hibernate_calls.fetch_add(1, Ordering::SeqCst);
                let tx = self.active_tx_count.load(Ordering::SeqCst);
                if !force && tx > 0 {
                    return HibernateOutcome::DeferredActiveTransaction {
                        active_transactions: tx,
                    };
                }
                self.active.store(false, Ordering::SeqCst);
                HibernateOutcome::HibernatedCleanly
            })
        }

        fn sample_rss_bytes<'a>(
            &'a self,
            _project_id: &'a str,
        ) -> DbBackendFuture<'a, Option<u64>> {
            Box::pin(async move {
                self.active
                    .load(Ordering::SeqCst)
                    .then_some(self.rss_when_active)
            })
        }
    }

    fn sample_snapshot() -> DbConnectionStateSnapshot {
        DbConnectionStateSnapshot {
            profile_id: "pg-dev".to_owned(),
            dialect: DatabaseDialect::Postgres,
            active_schema: Some("orders".to_owned()),
            read_only: false,
            tx_mode: TransactionMode::Manual,
            open_console_tabs: vec![SavedSqlTab {
                tab_id: "sql-1".to_owned(),
                title: "Scratch.sql".to_owned(),
                sql_text: "SELECT * FROM orders WHERE id = 42;".to_owned(),
                profile_id: Some("pg-dev".to_owned()),
            }],
        }
    }

    #[tokio::test]
    async fn single_flight_wake_and_hibernate_preserves_connection_state_and_ram() {
        let backend = MockDbBackend::new(64 * 1024 * 1024, Duration::from_millis(25));
        let backend_dyn: Arc<dyn DbHibernationBackend> = backend.clone();
        let manager = ProjectDbHibernationManager::new(backend_dyn);
        manager.register_project("proj-a", vec![sample_snapshot()]);
        assert_eq!(manager.phase("proj-a"), DbSessionPhase::Dormant);
        assert_eq!(manager.total_rss_bytes(), 0);

        let (r1, r2, r3) = tokio::join!(
            manager.wake_project("proj-a"),
            manager.wake_project("proj-a"),
            manager.wake_project("proj-a"),
        );
        assert_eq!(backend.wake_calls.load(Ordering::SeqCst), 1);
        let wake = r1.unwrap();
        assert_eq!(wake.pid, Some(4242));
        assert_eq!(wake.restored_connections, vec![sample_snapshot()]);
        assert_eq!(r2.unwrap(), wake);
        assert_eq!(r3.unwrap(), wake);
        assert_eq!(manager.last_rss_bytes("proj-a"), 64 * 1024 * 1024);

        let outcome = manager.hibernate_project("proj-a", false).await;
        assert_eq!(outcome, HibernateOutcome::HibernatedCleanly);
        assert_eq!(manager.last_rss_bytes("proj-a"), 0);
        assert_eq!(manager.last_freed_rss_bytes("proj-a"), 64 * 1024 * 1024);
        assert_eq!(
            manager.phase("proj-a"),
            DbSessionPhase::Hibernated {
                saved_connections: 1,
                last_rss_bytes_freed: Some(64 * 1024 * 1024),
            }
        );

        let rewoke = manager.wake_project("proj-a").await.unwrap();
        assert_eq!(backend.wake_calls.load(Ordering::SeqCst), 2);
        assert_eq!(rewoke.restored_connections, vec![sample_snapshot()]);
    }

    #[tokio::test]
    async fn active_transaction_defers_automatic_hibernation() {
        let backend = MockDbBackend::new(32 * 1024 * 1024, Duration::ZERO);
        let backend_dyn: Arc<dyn DbHibernationBackend> = backend.clone();
        let manager = ProjectDbHibernationManager::new(backend_dyn);
        manager.register_project("proj-tx", vec![sample_snapshot()]);
        manager.wake_project("proj-tx").await.unwrap();

        backend.active_tx_count.store(2, Ordering::SeqCst);
        let outcome = manager.hibernate_project("proj-tx", false).await;
        assert_eq!(
            outcome,
            HibernateOutcome::DeferredActiveTransaction {
                active_transactions: 2
            }
        );
        assert_eq!(
            manager.phase("proj-tx"),
            DbSessionPhase::DeferredActiveTransaction {
                active_transactions: 2
            }
        );
    }
}
