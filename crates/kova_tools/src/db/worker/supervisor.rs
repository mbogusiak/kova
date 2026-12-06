//! Lifecycle supervisor for the isolated `kova-db-worker` helper process (`KOVA-111`).
//!
//! Implements the ADR `KOVA-110` state machine (`Dormant` → `Starting` → `Active` →
//! `Hibernating` → `Dormant`, plus `Unavailable`), active-transaction hibernation
//! protection, soft RSS budget checks, crash recovery, and 100% safe-Rust
//! `Shutdown` → `SIGTERM` → `SIGKILL` + `waitpid` reaping.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use kova_config::DbDriverLifecyclePolicy;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, RwLock, oneshot};

use crate::db::error::DbError;
use crate::db::memory_probe::{DEFAULT_HELPER_PROCESS_NAME, probe_process_memory};
use crate::db::model::QueryCancelHandle;
use crate::db::worker::protocol::{
    RpcEnvelope, RpcReply, WORKER_BIN_ENV_VAR, WORKER_PROTOCOL_VERSION, WorkerRequest,
    WorkerResponse, WorkerStatusSnapshot, read_frame, write_frame,
};

const SIGTERM_ESCALATION_WAIT_MS: u64 = 500;

/// Lifecycle state of the isolated `kova-db-worker` helper process (`ADR-KOVA-110`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbWorkerState {
    /// No helper process is running; driver-specific RAM is literally `0 B`.
    Dormant,
    /// Helper process is being spawned and completing the `Hello` protocol handshake.
    Starting,
    /// Helper process is running and ready to execute database requests over IPC.
    Active,
    /// Helper process is shutting down and being reaped so the OS reclaims 100% RAM.
    Hibernating,
    /// Helper binary is missing, non-executable, or protocol-incompatible (never falls back to in-process drivers).
    Unavailable,
}

/// Outcome returned by hibernation triggers (`on_panel_closed`, `hibernate_if_idle`, `hibernate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HibernateOutcome {
    /// Worker was already dormant (`0` processes running).
    AlreadyDormant,
    /// Worker exited cleanly after RPC `Shutdown` within `shutdown_grace_ms`.
    HibernatedCleanly,
    /// Worker did not exit within `shutdown_grace_ms` and was terminated via `SIGTERM`/`SIGKILL` + reaped.
    HibernatedEscalated,
    /// Automatic hibernation was deferred because pinned sessions hold uncommitted transactions.
    DeferredActiveTransaction {
        /// Number of open uncommitted transactions blocking automatic hibernation.
        active_transactions: usize,
    },
    /// Panel-close hibernation is disabled by `DbDriverLifecyclePolicy::hibernate_on_panel_close`.
    SkippedByPolicy,
    /// Worker is still within `idle_hibernate_secs` and therefore not yet idle.
    NotIdle,
}

/// Result of checking live `kova-db-worker` resident memory against `max_helper_rss_mib`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryBudgetCheck {
    /// Worker is dormant (`0 B` RSS).
    Dormant,
    /// `max_helper_rss_mib` is `None` (no soft budget configured).
    NoBudgetConfigured,
    /// Live worker RSS is within the configured soft budget.
    WithinBudget {
        /// Current worker resident set size in bytes.
        rss_bytes: u64,
        /// Configured soft budget in bytes.
        budget_bytes: u64,
    },
    /// Live worker RSS exceeds the configured soft budget; caller should warn and recycle when idle.
    Exceeded {
        /// Current worker resident set size in bytes.
        rss_bytes: u64,
        /// Configured soft budget in bytes.
        budget_bytes: u64,
    },
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<WorkerResponse, DbError>>>>>;

struct ActiveWorker {
    pid: u32,
    child: Mutex<Child>,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: PendingMap,
    reader_task: tokio::task::JoinHandle<()>,
    alive: Arc<std::sync::atomic::AtomicBool>,
}

impl fmt::Debug for ActiveWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActiveWorker")
            .field("pid", &self.pid)
            .field("alive", &self.alive.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Drop for ActiveWorker {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.reader_task.abort();
    }
}

/// Supervises the isolated `kova-db-worker` child process, its framed IPC channel,
/// lazy startup, active-transaction protection, and hibernation/reaping lifecycle.
pub struct DbWorkerSupervisor {
    policy: RwLock<DbDriverLifecyclePolicy>,
    binary_override: RwLock<Option<PathBuf>>,
    state: Arc<RwLock<DbWorkerState>>,
    active: Arc<Mutex<Option<Arc<ActiveWorker>>>>,
    lifecycle_lock: Mutex<()>,
    next_request_id: AtomicU64,
    active_transactions: AtomicUsize,
    last_activity: Mutex<Option<Instant>>,
}

impl fmt::Debug for DbWorkerSupervisor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbWorkerSupervisor")
            .field(
                "active_transactions",
                &self.active_transactions.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl Default for DbWorkerSupervisor {
    fn default() -> Self {
        Self::new(DbDriverLifecyclePolicy::default())
    }
}

impl DbWorkerSupervisor {
    /// Creates a dormant [`DbWorkerSupervisor`] governed by `policy`.
    ///
    /// No child process is spawned and `0 B` of driver RAM is allocated until the
    /// first database operation is executed.
    #[must_use]
    pub fn new(policy: DbDriverLifecyclePolicy) -> Self {
        Self {
            policy: RwLock::new(policy),
            binary_override: RwLock::new(None),
            state: Arc::new(RwLock::new(DbWorkerState::Dormant)),
            active: Arc::new(Mutex::new(None)),
            lifecycle_lock: Mutex::new(()),
            next_request_id: AtomicU64::new(1),
            active_transactions: AtomicUsize::new(0),
            last_activity: Mutex::new(None),
        }
    }

    /// Creates a dormant [`DbWorkerSupervisor`] pointing at an explicit `kova-db-worker` binary.
    #[must_use]
    pub fn with_binary(policy: DbDriverLifecyclePolicy, binary_path: PathBuf) -> Self {
        Self {
            policy: RwLock::new(policy),
            binary_override: RwLock::new(Some(binary_path)),
            state: Arc::new(RwLock::new(DbWorkerState::Dormant)),
            active: Arc::new(Mutex::new(None)),
            lifecycle_lock: Mutex::new(()),
            next_request_id: AtomicU64::new(1),
            active_transactions: AtomicUsize::new(0),
            last_activity: Mutex::new(None),
        }
    }

    /// Returns a clone of the current [`DbDriverLifecyclePolicy`].
    pub async fn policy(&self) -> DbDriverLifecyclePolicy {
        self.policy.read().await.clone()
    }

    /// Updates the lifecycle policy (validated before applying).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Validation`] if `policy` violates range bounds.
    pub async fn set_policy(&self, policy: DbDriverLifecyclePolicy) -> Result<(), DbError> {
        policy.validate()?;
        *self.policy.write().await = policy;
        Ok(())
    }

    /// Overrides the worker binary path (for testing or custom packaging).
    pub async fn set_binary_override(&self, path: Option<PathBuf>) {
        *self.binary_override.write().await = path;
    }

    /// Returns the current [`DbWorkerState`].
    pub async fn state(&self) -> DbWorkerState {
        *self.state.read().await
    }

    /// Returns the OS PID of the currently running `kova-db-worker`, or `None` when dormant.
    pub async fn worker_pid(&self) -> Option<u32> {
        let guard = self.active.lock().await;
        guard
            .as_ref()
            .filter(|w| w.alive.load(Ordering::Acquire))
            .map(|w| w.pid)
    }

    /// Returns the number of pinned sessions currently holding an uncommitted transaction.
    #[must_use]
    pub fn active_transaction_count(&self) -> usize {
        self.active_transactions.load(Ordering::Acquire)
    }

    /// Adjusts the host-side active transaction counter when a pinned session starts/ends a transaction.
    pub(crate) fn adjust_active_transactions(&self, was_in_tx: bool, is_in_tx: bool) {
        match (was_in_tx, is_in_tx) {
            (false, true) => {
                self.active_transactions.fetch_add(1, Ordering::AcqRel);
            }
            (true, false) => {
                let mut cur = self.active_transactions.load(Ordering::Acquire);
                while cur > 0 {
                    match self.active_transactions.compare_exchange_weak(
                        cur,
                        cur - 1,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(next) => cur = next,
                    }
                }
            }
            _ => {}
        }
    }

    /// Queries the live worker's pool/session/dialect status, returning `None` if dormant
    /// (without spawning a worker).
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the active worker fails to respond or crashes.
    pub async fn status_if_running(&self) -> Result<Option<WorkerStatusSnapshot>, DbError> {
        let worker = {
            let guard = self.active.lock().await;
            guard.clone()
        };
        let Some(worker) = worker else {
            return Ok(None);
        };
        if !worker.alive.load(Ordering::Acquire) {
            self.cleanup_dead_worker().await;
            return Ok(None);
        }
        let cancel = QueryCancelHandle::new();
        match self
            .send_on_worker(&worker, WorkerRequest::Status, &cancel)
            .await?
        {
            WorkerResponse::Status(snapshot) => Ok(Some(snapshot)),
            other => Err(DbError::ConnectionFailed(format!(
                "unexpected worker reply to Status: {other:?}"
            ))),
        }
    }

    /// Sends an RPC request to `kova-db-worker`, lazily spawning the worker on first use.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] on cancellation, spawn/handshake failure, protocol mismatch,
    /// worker crash, or database error returned by the worker.
    pub async fn request(
        &self,
        payload: WorkerRequest,
        cancel: &QueryCancelHandle,
    ) -> Result<WorkerResponse, DbError> {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        let worker = self.ensure_started(cancel).await?;
        let res = self.send_on_worker(&worker, payload, cancel).await;
        if res.is_ok() {
            *self.last_activity.lock().await = Some(Instant::now());
        } else if !worker.alive.load(Ordering::Acquire) {
            self.cleanup_dead_worker().await;
        }
        res
    }

    /// Sends an RPC request only if a worker is currently active; returns `Ok(None)` when dormant
    /// without spawning a process.
    ///
    /// # Errors
    ///
    /// Propagates [`DbError`] if the active worker returns an error or crashes.
    pub async fn request_if_running(
        &self,
        payload: WorkerRequest,
        cancel: &QueryCancelHandle,
    ) -> Result<Option<WorkerResponse>, DbError> {
        let worker = {
            let guard = self.active.lock().await;
            guard.clone()
        };
        let Some(worker) = worker else {
            return Ok(None);
        };
        if !worker.alive.load(Ordering::Acquire) {
            self.cleanup_dead_worker().await;
            return Ok(None);
        }
        let res = self.send_on_worker(&worker, payload, cancel).await;
        if res.is_ok() {
            *self.last_activity.lock().await = Some(Instant::now());
            res.map(Some)
        } else {
            if !worker.alive.load(Ordering::Acquire) {
                self.cleanup_dead_worker().await;
            }
            res.map(Some)
        }
    }

    /// Handles Database panel closure according to `DbDriverLifecyclePolicy::hibernate_on_panel_close`.
    pub async fn on_panel_closed(&self) -> HibernateOutcome {
        let policy = self.policy.read().await.clone();
        if !policy.hibernate_on_panel_close {
            return HibernateOutcome::SkippedByPolicy;
        }
        self.hibernate(false).await
    }

    /// Hibernates the worker if it has been idle for at least `idle_hibernate_secs`
    /// and no uncommitted pinned transactions are open.
    pub async fn hibernate_if_idle(&self) -> HibernateOutcome {
        let policy = self.policy.read().await.clone();
        let is_active = {
            let guard = self.active.lock().await;
            guard
                .as_ref()
                .is_some_and(|w| w.alive.load(Ordering::Acquire))
        };
        if !is_active {
            self.cleanup_dead_worker().await;
            return HibernateOutcome::AlreadyDormant;
        }
        let idle_for = self
            .last_activity
            .lock()
            .await
            .map_or(Duration::ZERO, |t| t.elapsed());
        if idle_for < Duration::from_secs(policy.idle_hibernate_secs) {
            return HibernateOutcome::NotIdle;
        }
        self.hibernate(false).await
    }

    /// Hibernates and reaps the `kova-db-worker` process, returning driver RAM to `0 B`.
    ///
    /// When `force` is `false` and pinned sessions hold uncommitted transactions,
    /// returns [`HibernateOutcome::DeferredActiveTransaction`] without terminating the worker.
    /// When `force` is `true` (explicit user "Hibernate / Unload DB Drivers" or IDE shutdown),
    /// rolls back and terminates the worker unconditionally.
    pub async fn hibernate(&self, force: bool) -> HibernateOutcome {
        let _lifecycle_guard = self.lifecycle_lock.lock().await;

        let tx_count = self.active_transactions.load(Ordering::Acquire);
        if !force && tx_count > 0 {
            return HibernateOutcome::DeferredActiveTransaction {
                active_transactions: tx_count,
            };
        }

        let worker = {
            let mut guard = self.active.lock().await;
            guard.take()
        };
        let Some(worker) = worker else {
            *self.state.write().await = DbWorkerState::Dormant;
            self.active_transactions.store(0, Ordering::Release);
            return HibernateOutcome::AlreadyDormant;
        };

        *self.state.write().await = DbWorkerState::Hibernating;
        let grace_ms = self.policy.read().await.shutdown_grace_ms;
        let outcome = terminate_and_reap_worker(worker, Duration::from_millis(grace_ms)).await;

        self.active_transactions.store(0, Ordering::Release);
        *self.last_activity.lock().await = None;
        *self.state.write().await = DbWorkerState::Dormant;
        outcome
    }

    /// Checks live worker resident memory against `DbDriverLifecyclePolicy::max_helper_rss_mib`.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::ConnectionFailed`] if the OS memory probe fails for the worker PID.
    pub async fn check_memory_budget(&self) -> Result<MemoryBudgetCheck, DbError> {
        let Some(pid) = self.worker_pid().await else {
            return Ok(MemoryBudgetCheck::Dormant);
        };
        let Some(budget_mib) = self.policy.read().await.max_helper_rss_mib else {
            return Ok(MemoryBudgetCheck::NoBudgetConfigured);
        };
        let budget_bytes = u64::from(budget_mib).saturating_mul(1024 * 1024);
        let snapshot = probe_process_memory(pid).map_err(|err| {
            DbError::ConnectionFailed(format!("worker memory probe failed: {err}"))
        })?;
        if snapshot.rss_bytes > budget_bytes {
            Ok(MemoryBudgetCheck::Exceeded {
                rss_bytes: snapshot.rss_bytes,
                budget_bytes,
            })
        } else {
            Ok(MemoryBudgetCheck::WithinBudget {
                rss_bytes: snapshot.rss_bytes,
                budget_bytes,
            })
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "serialized spawn, piped stdio attachment, timed Hello handshake, and reader task setup form one atomic lifecycle transition"
    )]
    async fn ensure_started(
        &self,
        cancel: &QueryCancelHandle,
    ) -> Result<Arc<ActiveWorker>, DbError> {
        {
            let guard = self.active.lock().await;
            if let Some(worker) = guard.as_ref()
                && worker.alive.load(Ordering::Acquire)
            {
                return Ok(Arc::clone(worker));
            }
        }

        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        // Double-check after acquiring lifecycle lock.
        {
            let mut guard = self.active.lock().await;
            if let Some(worker) = guard.as_ref() {
                if worker.alive.load(Ordering::Acquire) {
                    return Ok(Arc::clone(worker));
                }
                if let Some(dead) = guard.take() {
                    reap_already_dead_worker(dead).await;
                }
            }
        }

        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }

        *self.state.write().await = DbWorkerState::Starting;
        let policy = self.policy.read().await.clone();
        let override_path = self.binary_override.read().await.clone();

        let binary_path = match resolve_worker_binary(override_path.as_deref()) {
            Ok(path) => path,
            Err(err) => {
                *self.state.write().await = DbWorkerState::Unavailable;
                return Err(err);
            }
        };

        let mut cmd = Command::new(&binary_path);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                *self.state.write().await = DbWorkerState::Unavailable;
                return Err(DbError::WorkerUnavailable(format!(
                    "failed to spawn `{}`: {err}",
                    binary_path.display()
                )));
            }
        };

        let Some(pid) = child.id() else {
            drop(child.kill().await);
            drop(child.wait().await);
            *self.state.write().await = DbWorkerState::Unavailable;
            return Err(DbError::WorkerUnavailable(
                "spawned kova-db-worker exited immediately before handshake".to_owned(),
            ));
        };

        let Some(mut stdin) = child.stdin.take() else {
            drop(child.kill().await);
            drop(child.wait().await);
            *self.state.write().await = DbWorkerState::Unavailable;
            return Err(DbError::WorkerUnavailable(
                "failed to attach stdin pipe to kova-db-worker".to_owned(),
            ));
        };
        let Some(stdout) = child.stdout.take() else {
            drop(child.kill().await);
            drop(child.wait().await);
            *self.state.write().await = DbWorkerState::Unavailable;
            return Err(DbError::WorkerUnavailable(
                "failed to attach stdout pipe to kova-db-worker".to_owned(),
            ));
        };

        let mut reader = BufReader::new(stdout);
        let handshake_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let hello_env = RpcEnvelope {
            request_id: handshake_id,
            payload: WorkerRequest::Hello {
                protocol_version: WORKER_PROTOCOL_VERSION,
            },
        };

        let startup_timeout = Duration::from_millis(policy.startup_timeout_ms);
        let mut cancel_rx = cancel.subscribe();

        let handshake_res: Result<Option<RpcReply>, DbError> = tokio::select! {
            res = async {
                write_frame(&mut stdin, &hello_env).await?;
                read_frame::<BufReader<ChildStdout>, RpcReply>(&mut reader).await
            } => res,
            _ = cancel_rx.changed() => Err(DbError::Cancelled),
            () = tokio::time::sleep(startup_timeout) => Err(DbError::StartupTimeout(format!(
                "kova-db-worker handshake exceeded {}ms",
                policy.startup_timeout_ms
            ))),
        };

        let reply = match handshake_res {
            Ok(Some(reply)) => reply,
            Ok(None) => {
                kill_and_reap_child(&mut child, pid).await;
                *self.state.write().await = DbWorkerState::Dormant;
                return Err(DbError::WorkerCrashed(
                    "kova-db-worker closed IPC before Hello reply".to_owned(),
                ));
            }
            Err(err) => {
                kill_and_reap_child(&mut child, pid).await;
                let next_state = match err {
                    DbError::WorkerUnavailable(_) | DbError::IncompatibleWorker { .. } => {
                        DbWorkerState::Unavailable
                    }
                    _ => DbWorkerState::Dormant,
                };
                *self.state.write().await = next_state;
                return Err(err);
            }
        };

        match reply.result {
            Ok(WorkerResponse::Hello {
                protocol_version, ..
            }) if protocol_version == WORKER_PROTOCOL_VERSION => {}
            Ok(WorkerResponse::Hello {
                protocol_version, ..
            }) => {
                kill_and_reap_child(&mut child, pid).await;
                *self.state.write().await = DbWorkerState::Unavailable;
                return Err(DbError::IncompatibleWorker {
                    expected: WORKER_PROTOCOL_VERSION,
                    actual: protocol_version,
                });
            }
            Ok(other) => {
                kill_and_reap_child(&mut child, pid).await;
                *self.state.write().await = DbWorkerState::Unavailable;
                return Err(DbError::WorkerUnavailable(format!(
                    "unexpected handshake reply from kova-db-worker: {other:?}"
                )));
            }
            Err(err) => {
                kill_and_reap_child(&mut child, pid).await;
                let next_state = if matches!(err, DbError::IncompatibleWorker { .. }) {
                    DbWorkerState::Unavailable
                } else {
                    DbWorkerState::Dormant
                };
                *self.state.write().await = next_state;
                return Err(err);
            }
        }

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let reader_pending = Arc::clone(&pending);
        let reader_alive = Arc::clone(&alive);
        let reader_state = Arc::clone(&self.state);

        let reader_task = tokio::spawn(async move {
            let reason = loop {
                match read_frame::<BufReader<ChildStdout>, RpcReply>(&mut reader).await {
                    Ok(Some(reply)) => {
                        let sender = reader_pending.lock().await.remove(&reply.request_id);
                        if let Some(tx) = sender {
                            drop(tx.send(reply.result));
                        }
                    }
                    Ok(None) => break "kova-db-worker exited unexpectedly (IPC EOF)".to_owned(),
                    Err(err) => break format!("kova-db-worker IPC read error: {err}"),
                }
            };

            reader_alive.store(false, Ordering::Release);
            {
                let mut state_guard = reader_state.write().await;
                if *state_guard == DbWorkerState::Active {
                    *state_guard = DbWorkerState::Dormant;
                }
            }
            let mut map = reader_pending.lock().await;
            for (_, tx) in map.drain() {
                drop(tx.send(Err(DbError::WorkerCrashed(reason.clone()))));
            }
        });

        let worker = Arc::new(ActiveWorker {
            pid,
            child: Mutex::new(child),
            stdin: Arc::new(Mutex::new(stdin)),
            pending,
            reader_task,
            alive,
        });

        *self.active.lock().await = Some(Arc::clone(&worker));
        *self.last_activity.lock().await = Some(Instant::now());
        *self.state.write().await = DbWorkerState::Active;
        Ok(worker)
    }

    async fn send_on_worker(
        &self,
        worker: &ActiveWorker,
        payload: WorkerRequest,
        cancel: &QueryCancelHandle,
    ) -> Result<WorkerResponse, DbError> {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        if !worker.alive.load(Ordering::Acquire) {
            return Err(DbError::WorkerCrashed(
                "kova-db-worker is no longer running".to_owned(),
            ));
        }

        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        worker.pending.lock().await.insert(request_id, tx);

        let envelope = RpcEnvelope {
            request_id,
            payload,
        };

        let write_res = {
            let mut stdin = worker.stdin.lock().await;
            write_frame(&mut *stdin, &envelope).await
        };
        if let Err(err) = write_res {
            worker.pending.lock().await.remove(&request_id);
            worker.alive.store(false, Ordering::Release);
            return Err(err);
        }

        let mut cancel_rx = cancel.subscribe();
        tokio::select! {
            reply = rx => if let Ok(res) = reply {
                res
            } else {
                worker.alive.store(false, Ordering::Release);
                Err(DbError::WorkerCrashed("kova-db-worker dropped reply channel".to_owned()))
            },
            _ = cancel_rx.changed() => {
                worker.pending.lock().await.remove(&request_id);
                let cancel_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
                let cancel_env = RpcEnvelope {
                    request_id: cancel_id,
                    payload: WorkerRequest::Cancel { target_request_id: request_id },
                };
                if let Ok(mut stdin) = worker.stdin.try_lock() {
                    drop(write_frame(&mut *stdin, &cancel_env).await);
                }
                Err(DbError::Cancelled)
            }
        }
    }

    async fn cleanup_dead_worker(&self) {
        let dead = {
            let mut guard = self.active.lock().await;
            if guard
                .as_ref()
                .is_some_and(|w| !w.alive.load(Ordering::Acquire))
            {
                guard.take()
            } else {
                None
            }
        };
        if let Some(worker) = dead {
            reap_already_dead_worker(worker).await;
            self.active_transactions.store(0, Ordering::Release);
            let mut state = self.state.write().await;
            if *state == DbWorkerState::Active {
                *state = DbWorkerState::Dormant;
            }
        }
    }
}

/// Resolves the `kova-db-worker` executable path without ever falling back to in-process drivers.
///
/// Search order (`ADR-KOVA-110 §4.2`):
/// 1. Explicit `override_path` (when provided).
/// 2. `KOVA_DB_WORKER_BIN` environment variable (when non-empty).
/// 3. Sibling of `std::env::current_exe()` (`<exe_dir>/kova-db-worker`).
/// 4. Parent directory of `std::env::current_exe()` (`<exe_dir>/../kova-db-worker`, for Cargo tests).
///
/// # Errors
///
/// Returns [`DbError::WorkerUnavailable`] if no executable `kova-db-worker` binary is found.
pub fn resolve_worker_binary(override_path: Option<&Path>) -> Result<PathBuf, DbError> {
    if let Some(explicit) = override_path {
        if explicit.is_file() {
            return Ok(explicit.to_path_buf());
        }
        return Err(DbError::WorkerUnavailable(format!(
            "configured kova-db-worker binary not found at `{}`",
            explicit.display()
        )));
    }

    for env_key in [WORKER_BIN_ENV_VAR, "CARGO_BIN_EXE_kova-db-worker"] {
        if let Ok(env_path) = std::env::var(env_key) {
            let trimmed = env_path.trim();
            if !trimmed.is_empty() {
                let candidate = PathBuf::from(trimmed);
                if candidate.is_file() {
                    return Ok(candidate);
                }
                if env_key == WORKER_BIN_ENV_VAR {
                    return Err(DbError::WorkerUnavailable(format!(
                        "{WORKER_BIN_ENV_VAR} points to missing binary `{}`",
                        candidate.display()
                    )));
                }
            }
        }
    }

    let worker_name = worker_binary_filename();
    let mut searched = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let sibling = exe_dir.join(worker_name);
        if sibling.is_file() {
            return Ok(sibling);
        }
        searched.push(sibling);

        if let Some(parent_dir) = exe_dir.parent() {
            let parent_sibling = parent_dir.join(worker_name);
            if parent_sibling.is_file() {
                return Ok(parent_sibling);
            }
            searched.push(parent_sibling);
        }
    }

    let searched_list = searched
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(DbError::WorkerUnavailable(format!(
        "could not locate `{worker_name}` binary (searched: [{searched_list}]; set {WORKER_BIN_ENV_VAR} or build with `cargo build -p kova_tools --features db-drivers --bin kova-db-worker`)"
    )))
}

fn worker_binary_filename() -> &'static str {
    if cfg!(windows) {
        "kova-db-worker.exe"
    } else {
        DEFAULT_HELPER_PROCESS_NAME
    }
}

async fn terminate_and_reap_worker(worker: Arc<ActiveWorker>, grace: Duration) -> HibernateOutcome {
    // 1. Send graceful RPC `Shutdown` (best-effort).
    let shutdown_env = RpcEnvelope {
        request_id: u64::MAX,
        payload: WorkerRequest::Shutdown,
    };
    {
        let mut stdin = worker.stdin.lock().await;
        drop(write_frame(&mut *stdin, &shutdown_env).await);
    }

    // 2. Wait up to `shutdown_grace_ms` for clean exit.
    let mut child = worker.child.lock().await;
    if tokio::time::timeout(grace, child.wait()).await.is_ok() {
        worker.alive.store(false, Ordering::Release);
        worker.reader_task.abort();
        return HibernateOutcome::HibernatedCleanly;
    }

    // 3. Escalate: SIGTERM -> 500ms -> SIGKILL + waitpid reap (100% safe Rust).
    escalate_sigterm_sigkill_and_reap(&mut child, worker.pid).await;
    worker.alive.store(false, Ordering::Release);
    worker.reader_task.abort();
    HibernateOutcome::HibernatedEscalated
}

async fn reap_already_dead_worker(worker: Arc<ActiveWorker>) {
    worker.reader_task.abort();
    let mut child = worker.child.lock().await;
    if child.try_wait().ok().flatten().is_none() {
        kill_and_reap_child(&mut child, worker.pid).await;
    }
}

async fn kill_and_reap_child(child: &mut Child, pid: u32) {
    escalate_sigterm_sigkill_and_reap(child, pid).await;
}

async fn escalate_sigterm_sigkill_and_reap(child: &mut Child, pid: u32) {
    #[cfg(unix)]
    {
        // Send SIGTERM via standard POSIX `kill` without `unsafe` FFI (`unsafe_code = "deny"`).
        drop(
            Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await,
        );

        if tokio::time::timeout(
            Duration::from_millis(SIGTERM_ESCALATION_WAIT_MS),
            child.wait(),
        )
        .await
        .is_ok()
        {
            return;
        }
    }
    #[cfg(not(unix))]
    let _ = pid;

    drop(child.kill().await);
    drop(child.wait().await);
}
