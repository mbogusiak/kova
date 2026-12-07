//! Unified project-level lifecycle & hibernation coordinator (`KOVA-112`).
//!
//! Extends KOVA-038 ([`JdtlsSessionManager`]) across a project's full set of managed resources:
//! - JVM LSP (`jdt.ls` via [`JdtlsSessionManager`], reused directly without duplication),
//! - TypeScript and Dart LSPs via [`StandaloneLspSessionManager`],
//! - Isolated database sessions via [`ProjectDbHibernationManager`] (`KOVA-111`),
//! - Interactive Herdr agents, Herdr shells, and PTY terminals via [`InteractiveSessionGuard`]
//!   (explicit suspend/resume policy — never implicitly killed or paused).
//!
//! Enforces:
//! - Explicit [`ProjectLifecycleState`] transitions (`Cold`, `Active`, `Idle`, `Hibernating`,
//!   `Hibernated`, `Waking`, `Failed`).
//! - Protection of the active `(ProjectId, worktree_id)` and any project with foreground
//!   Run/Test/Debug activity against automatic hibernation.
//! - Separate per-resource RAM accounting (`jvm_lsp_rss_bytes`, `ts_lsp_rss_bytes`,
//!   `dart_lsp_rss_bytes`, `db_worker_rss_bytes`).

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kova_core::perf::budgets::DEFAULT_JVM_HIBERNATION_IDLE;
use kova_tools::db::{DbWakeResult, HibernateOutcome, ProjectDbHibernationManager};
use kova_tools::herdr::{
    ExplicitSuspendConfirmation, InteractiveHibernationOutcome, InteractiveSessionGuard,
};
use tokio::time::Instant;

use crate::error::LspDapError;
use crate::lsp::LanguageServerKind;
use crate::manager::language_server_manager::StandaloneLspSessionManager;
use crate::manager::session_manager::{
    ActivityKind, JdtlsSessionManager, ProjectId, ProjectSessionPhase,
};

const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Explicit project-level lifecycle state (`KOVA-112`, AC1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectLifecycleState {
    /// Registered project with no active language servers or DB workers started yet.
    Cold,
    /// Project is awake with active services or recent user activity.
    Active,
    /// Background project is idle and approaching its auto-hibernation threshold.
    Idle,
    /// Project services are being snapshotted and shut down.
    Hibernating,
    /// Project services are stopped to reclaim RAM; buffers, diagnostics, and DB state preserved.
    Hibernated {
        /// UNIX timestamp (seconds) when the project entered hibernation.
        hibernated_at_unix_s: u64,
        /// Total diagnostics preserved across JVM/TS/Dart stores.
        diagnostics_preserved: usize,
        /// Number of DB connection snapshots preserved.
        db_connections_saved: usize,
        /// Total RSS bytes freed across hibernated services.
        rss_freed_bytes: u64,
    },
    /// Project services are waking single-flight and replaying open buffers/state.
    Waking,
    /// Last lifecycle transition failed; subsequent wake retries cleanly.
    Failed(String),
}

impl ProjectLifecycleState {
    /// Returns `true` when the project is sleeping in [`Self::Hibernated`].
    #[must_use]
    pub const fn is_hibernated(&self) -> bool {
        matches!(self, Self::Hibernated { .. })
    }

    /// Returns `true` when the project is awake (`Active` or `Idle`).
    #[must_use]
    pub const fn is_awake(&self) -> bool {
        matches!(self, Self::Active | Self::Idle)
    }
}

/// Separate per-resource RAM accounting for one project (`KOVA-112`, AC2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectRamAccounting {
    /// Resident memory of the project's JVM (`jdt.ls`) process in bytes.
    pub jvm_lsp_rss_bytes: u64,
    /// Resident memory of the project's TypeScript LSP process in bytes.
    pub ts_lsp_rss_bytes: u64,
    /// Resident memory of the project's Dart LSP process in bytes.
    pub dart_lsp_rss_bytes: u64,
    /// Resident memory of the project's isolated DB worker process in bytes.
    pub db_worker_rss_bytes: u64,
    /// Total RSS bytes freed during the most recent hibernation of this project.
    pub last_freed_rss_bytes: u64,
}

impl ProjectRamAccounting {
    /// Returns the combined live RSS across JVM, TS, Dart, and DB services in bytes.
    #[must_use]
    pub const fn total_rss_bytes(self) -> u64 {
        self.jvm_lsp_rss_bytes
            .saturating_add(self.ts_lsp_rss_bytes)
            .saturating_add(self.dart_lsp_rss_bytes)
            .saturating_add(self.db_worker_rss_bytes)
    }

    /// Returns the combined live RSS rounded to MiB, if non-zero.
    #[must_use]
    pub fn total_rss_mb(self) -> Option<u32> {
        let total = self.total_rss_bytes();
        if total == 0 {
            return None;
        }
        let mib = total.saturating_add(BYTES_PER_MIB / 2) / BYTES_PER_MIB;
        Some(u32::try_from(mib).unwrap_or(u32::MAX))
    }
}

/// Point-in-time snapshot of one managed project's lifecycle, guards, and RAM accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLifecycleSnapshot {
    /// Stable project identifier.
    pub project_id: ProjectId,
    /// Canonical project root path.
    pub project_root: PathBuf,
    /// Current lifecycle state.
    pub state: ProjectLifecycleState,
    /// Whether this project is the currently active workspace project.
    pub is_active: bool,
    /// Active worktree identifier when this project is active.
    pub active_worktree: Option<String>,
    /// Whether foreground Run/Test/Debug activity currently blocks auto-hibernation.
    pub has_foreground_run_debug: bool,
    /// Separate per-resource RAM accounting.
    pub ram: ProjectRamAccounting,
    /// Count of active (running) Herdr/PTY sessions belonging to this project.
    pub running_interactive_sessions: usize,
    /// Count of explicitly suspended Herdr/PTY sessions belonging to this project.
    pub suspended_interactive_sessions: usize,
}

/// Workspace-wide lifecycle snapshot fed into `kova_ui` (Project Rail + Status Bar).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceLifecycleSnapshot {
    /// Per-project lifecycle snapshots.
    pub projects: Vec<ProjectLifecycleSnapshot>,
    /// Number of projects currently in [`ProjectLifecycleState::Hibernated`].
    pub sleeping_project_count: usize,
    /// Workspace-wide JVM LSP RSS in bytes.
    pub total_jvm_lsp_rss_bytes: u64,
    /// Workspace-wide TypeScript LSP RSS in bytes.
    pub total_ts_lsp_rss_bytes: u64,
    /// Workspace-wide Dart LSP RSS in bytes.
    pub total_dart_lsp_rss_bytes: u64,
    /// Workspace-wide DB worker RSS in bytes.
    pub total_db_worker_rss_bytes: u64,
}

/// Outcome of hibernating one project across all managed services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectHibernateReport {
    /// Project that was hibernated.
    pub project_id: ProjectId,
    /// Resulting lifecycle state.
    pub state: ProjectLifecycleState,
    /// Outcome of database hibernation (including active-transaction deferral).
    pub db_outcome: Option<HibernateOutcome>,
    /// Outcome of interactive session policy evaluation (Herdr agents / PTYs).
    pub interactive_outcome: InteractiveHibernationOutcome,
    /// Total RSS bytes freed across JVM/TS/Dart/DB services.
    pub rss_freed_bytes: u64,
}

/// Outcome of waking one project across its registered services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectWakeReport {
    /// Project that was woken.
    pub project_id: ProjectId,
    /// Whether a JVM (`jdt.ls`) session was woken.
    pub jvm_woken: bool,
    /// Standalone LSP kinds (`TypeScript`, `Dart`) woken.
    pub standalone_lsps_woken: Vec<LanguageServerKind>,
    /// Restored DB wake result, if DB is enabled for this project.
    pub db_wake: Option<DbWakeResult>,
    /// IDs of explicitly suspended interactive sessions that were resumed.
    pub resumed_interactive_sessions: Vec<String>,
}

/// Outcome of one [`ProjectLifecycleCoordinator::run_watchdog_tick`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectWatchdogReport {
    /// Projects transitioned into [`ProjectLifecycleState::Hibernated`] on this tick.
    pub hibernated_projects: Vec<ProjectId>,
    /// Projects protected from auto-hibernation (active worktree or foreground Run/Debug).
    pub protected_projects: Vec<ProjectId>,
    /// Total count of sleeping projects after this tick.
    pub sleeping_project_count: usize,
}

/// Registration options for a project managed by [`ProjectLifecycleCoordinator`].
#[derive(Debug, Clone)]
pub struct ManagedProjectRegistration {
    /// Stable project identifier (matches `JdtlsSessionManager` workspace hash).
    pub project_id: ProjectId,
    /// Canonical project root path.
    pub project_root: PathBuf,
    /// Idle duration before automatic hibernation (`None` disables auto-hibernation).
    pub auto_hibernate_idle: Option<Duration>,
    /// Whether this project has a JVM (`jdt.ls`) session registered in `JdtlsSessionManager`.
    pub has_jvm_lsp: bool,
    /// Whether this project has DB sessions managed in `ProjectDbHibernationManager`.
    pub has_db: bool,
}

impl ManagedProjectRegistration {
    /// Creates a registration with default idle timeout (`DEFAULT_JVM_HIBERNATION_IDLE`).
    #[must_use]
    pub fn new(project_id: ProjectId, project_root: PathBuf) -> Self {
        Self {
            project_id,
            project_root,
            auto_hibernate_idle: Some(DEFAULT_JVM_HIBERNATION_IDLE),
            has_jvm_lsp: false,
            has_db: false,
        }
    }
}

struct ManagedProjectRecord {
    project_id: ProjectId,
    project_root: PathBuf,
    auto_hibernate_idle: Option<Duration>,
    has_jvm_lsp: bool,
    has_db: bool,
    state: ProjectLifecycleState,
    last_activity_at: Instant,
    foreground_run_debug_count: usize,
    last_freed_rss_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveWorkspaceGuard {
    project_id: ProjectId,
    worktree_id: String,
}

struct CoordinatorInner {
    active_workspace: Option<ActiveWorkspaceGuard>,
    projects: HashMap<ProjectId, ManagedProjectRecord>,
}

/// Unified project lifecycle & hibernation coordinator (`KOVA-112`).
///
/// Directly reuses KOVA-038's [`JdtlsSessionManager`] alongside [`StandaloneLspSessionManager`],
/// [`ProjectDbHibernationManager`], and [`InteractiveSessionGuard`].
#[derive(Clone)]
pub struct ProjectLifecycleCoordinator {
    jdtls: JdtlsSessionManager,
    standalone_lsp: StandaloneLspSessionManager,
    db: ProjectDbHibernationManager,
    interactive: InteractiveSessionGuard,
    inner: Arc<Mutex<CoordinatorInner>>,
}

impl fmt::Debug for ProjectLifecycleCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.lock().projects.len();
        f.debug_struct("ProjectLifecycleCoordinator")
            .field("projects", &count)
            .field("jdtls", &self.jdtls)
            .field("standalone_lsp", &self.standalone_lsp)
            .field("db", &self.db)
            .field("interactive", &self.interactive)
            .finish_non_exhaustive()
    }
}

fn unix_now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl ProjectLifecycleCoordinator {
    /// Creates a new coordinator wrapping the KOVA-038 [`JdtlsSessionManager`] and sibling
    /// TS/Dart LSP, DB, and Herdr/PTY managers.
    #[must_use]
    pub fn new(
        jdtls: JdtlsSessionManager,
        standalone_lsp: StandaloneLspSessionManager,
        db: ProjectDbHibernationManager,
        interactive: InteractiveSessionGuard,
    ) -> Self {
        Self {
            jdtls,
            standalone_lsp,
            db,
            interactive,
            inner: Arc::new(Mutex::new(CoordinatorInner {
                active_workspace: None,
                projects: HashMap::new(),
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, CoordinatorInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns a reference to the underlying KOVA-038 [`JdtlsSessionManager`].
    #[must_use]
    pub const fn jdtls(&self) -> &JdtlsSessionManager {
        &self.jdtls
    }

    /// Returns a reference to the standalone TS/Dart [`StandaloneLspSessionManager`].
    #[must_use]
    pub const fn standalone_lsp(&self) -> &StandaloneLspSessionManager {
        &self.standalone_lsp
    }

    /// Returns a reference to the [`ProjectDbHibernationManager`].
    #[must_use]
    pub const fn db(&self) -> &ProjectDbHibernationManager {
        &self.db
    }

    /// Returns a reference to the [`InteractiveSessionGuard`] (Herdr/PTY policy).
    #[must_use]
    pub const fn interactive(&self) -> &InteractiveSessionGuard {
        &self.interactive
    }

    /// Registers a project in [`ProjectLifecycleState::Cold`].
    pub fn register_project(&self, reg: ManagedProjectRegistration) {
        let now = Instant::now();
        self.lock().projects.insert(
            reg.project_id.clone(),
            ManagedProjectRecord {
                project_id: reg.project_id,
                project_root: reg.project_root,
                auto_hibernate_idle: reg.auto_hibernate_idle,
                has_jvm_lsp: reg.has_jvm_lsp,
                has_db: reg.has_db,
                state: ProjectLifecycleState::Cold,
                last_activity_at: now,
                foreground_run_debug_count: 0,
                last_freed_rss_bytes: 0,
            },
        );
    }

    /// Sets the active `(ProjectId, worktree_id)` context.
    ///
    /// The active project/worktree is protected from automatic hibernation and propagated to
    /// [`JdtlsSessionManager::set_project_focus`].
    pub fn set_active_project_worktree(
        &self,
        project_id: &ProjectId,
        worktree_id: impl Into<String>,
    ) {
        let now = Instant::now();
        let prev_active = {
            let mut inner = self.lock();
            let prev = inner.active_workspace.replace(ActiveWorkspaceGuard {
                project_id: project_id.clone(),
                worktree_id: worktree_id.into(),
            });
            if let Some(rec) = inner.projects.get_mut(project_id) {
                rec.last_activity_at = now;
                if matches!(
                    rec.state,
                    ProjectLifecycleState::Cold | ProjectLifecycleState::Idle
                ) {
                    rec.state = ProjectLifecycleState::Active;
                }
            }
            if let Some(ref prev_guard) = prev
                && &prev_guard.project_id != project_id
                && let Some(prev_rec) = inner.projects.get_mut(&prev_guard.project_id)
            {
                prev_rec.last_activity_at = now;
            }
            prev
        };

        if let Some(prev_guard) = prev_active
            && &prev_guard.project_id != project_id
        {
            drop(self.jdtls.set_project_focus(&prev_guard.project_id, false));
        }
        drop(self.jdtls.set_project_focus(project_id, true));
    }

    /// Marks the start of a foreground Run, Test, or Debug session on `project_id`.
    ///
    /// While the foreground count is non-zero, `project_id` is protected against automatic
    /// hibernation even if it is not the focused project.
    pub fn begin_foreground_run_debug(&self, project_id: &ProjectId) {
        {
            let mut inner = self.lock();
            if let Some(rec) = inner.projects.get_mut(project_id) {
                rec.foreground_run_debug_count = rec.foreground_run_debug_count.saturating_add(1);
                rec.last_activity_at = Instant::now();
                if matches!(
                    rec.state,
                    ProjectLifecycleState::Cold | ProjectLifecycleState::Idle
                ) {
                    rec.state = ProjectLifecycleState::Active;
                }
            }
        }
        drop(
            self.jdtls
                .record_activity(project_id, ActivityKind::LspRequest),
        );
    }

    /// Marks the completion of a foreground Run, Test, or Debug session on `project_id`.
    pub fn end_foreground_run_debug(&self, project_id: &ProjectId) {
        let mut inner = self.lock();
        if let Some(rec) = inner.projects.get_mut(project_id) {
            rec.foreground_run_debug_count = rec.foreground_run_debug_count.saturating_sub(1);
            rec.last_activity_at = Instant::now();
        }
    }

    /// Records user activity on `project_id`, resetting its idle timer and propagating to `jdtls`.
    pub fn record_activity(&self, project_id: &ProjectId, kind: ActivityKind) {
        let now = Instant::now();
        {
            let mut inner = self.lock();
            if let Some(rec) = inner.projects.get_mut(project_id) {
                rec.last_activity_at = now;
                if matches!(
                    rec.state,
                    ProjectLifecycleState::Cold | ProjectLifecycleState::Idle
                ) {
                    rec.state = ProjectLifecycleState::Active;
                }
            }
        }
        drop(self.jdtls.record_activity(project_id, kind));
    }

    /// Returns the current [`ProjectLifecycleState`] for `project_id`.
    ///
    /// # Errors
    /// Returns [`LspDapError::UnknownProject`] when `project_id` is not registered.
    pub fn state(&self, project_id: &ProjectId) -> Result<ProjectLifecycleState, LspDapError> {
        self.lock()
            .projects
            .get(project_id)
            .map(|r| r.state.clone())
            .ok_or_else(|| LspDapError::UnknownProject {
                project_id: project_id.to_string(),
            })
    }

    /// Returns the number of projects currently in [`ProjectLifecycleState::Hibernated`].
    #[must_use]
    pub fn sleeping_project_count(&self) -> usize {
        self.lock()
            .projects
            .values()
            .filter(|r| r.state.is_hibernated())
            .count()
    }

    /// Returns separate per-resource RAM accounting for `project_id`.
    #[must_use]
    pub fn project_ram_accounting(&self, project_id: &ProjectId) -> ProjectRamAccounting {
        let jvm_lsp_rss_bytes = match self.jdtls.phase(project_id) {
            Ok(ProjectSessionPhase::Ready { last_rss_bytes, .. }) => last_rss_bytes.unwrap_or(0),
            _ => 0,
        };
        let ts_lsp_rss_bytes = self
            .standalone_lsp
            .last_rss_bytes(project_id, LanguageServerKind::TypeScript);
        let dart_lsp_rss_bytes = self
            .standalone_lsp
            .last_rss_bytes(project_id, LanguageServerKind::Dart);
        let db_worker_rss_bytes = self.db.last_rss_bytes(project_id.as_str());
        let last_freed_rss_bytes = self
            .lock()
            .projects
            .get(project_id)
            .map_or(0, |r| r.last_freed_rss_bytes);

        ProjectRamAccounting {
            jvm_lsp_rss_bytes,
            ts_lsp_rss_bytes,
            dart_lsp_rss_bytes,
            db_worker_rss_bytes,
            last_freed_rss_bytes,
        }
    }

    /// Produces a [`WorkspaceLifecycleSnapshot`] suitable for Project Rail and Status Bar UI.
    #[must_use]
    pub fn workspace_snapshot(&self) -> WorkspaceLifecycleSnapshot {
        let (active_ws, records) = {
            let inner = self.lock();
            let list: Vec<_> = inner
                .projects
                .values()
                .map(|r| {
                    (
                        r.project_id.clone(),
                        r.project_root.clone(),
                        r.state.clone(),
                        r.foreground_run_debug_count > 0,
                    )
                })
                .collect();
            (inner.active_workspace.clone(), list)
        };

        let mut projects = Vec::with_capacity(records.len());
        let mut sleeping_project_count = 0usize;
        let mut total_jvm = 0u64;
        let mut total_ts = 0u64;
        let mut total_dart = 0u64;
        let mut total_db = 0u64;

        for (project_id, project_root, state, has_foreground_run_debug) in records {
            if state.is_hibernated() {
                sleeping_project_count += 1;
            }
            let ram = self.project_ram_accounting(&project_id);
            total_jvm = total_jvm.saturating_add(ram.jvm_lsp_rss_bytes);
            total_ts = total_ts.saturating_add(ram.ts_lsp_rss_bytes);
            total_dart = total_dart.saturating_add(ram.dart_lsp_rss_bytes);
            total_db = total_db.saturating_add(ram.db_worker_rss_bytes);

            let is_active = active_ws
                .as_ref()
                .is_some_and(|a| a.project_id == project_id);
            let active_worktree = active_ws
                .as_ref()
                .filter(|a| a.project_id == project_id)
                .map(|a| a.worktree_id.clone());

            projects.push(ProjectLifecycleSnapshot {
                running_interactive_sessions: self
                    .interactive
                    .running_session_count(project_id.as_str()),
                suspended_interactive_sessions: self
                    .interactive
                    .suspended_session_count(project_id.as_str()),
                project_id,
                project_root,
                state,
                is_active,
                active_worktree,
                has_foreground_run_debug,
                ram,
            });
        }

        projects.sort_by(|a, b| a.project_id.cmp(&b.project_id));
        WorkspaceLifecycleSnapshot {
            projects,
            sleeping_project_count,
            total_jvm_lsp_rss_bytes: total_jvm,
            total_ts_lsp_rss_bytes: total_ts,
            total_dart_lsp_rss_bytes: total_dart,
            total_db_worker_rss_bytes: total_db,
        }
    }

    /// Wakes all registered services (JVM, TS, Dart LSPs, DB) for `project_id` using
    /// single-flight coordination per resource, and resumes any explicitly suspended
    /// interactive sessions.
    ///
    /// # Errors
    /// Returns [`LspDapError`] if `project_id` is unregistered or any service wake fails.
    pub async fn wake_project(
        &self,
        project_id: &ProjectId,
    ) -> Result<ProjectWakeReport, LspDapError> {
        let (has_jvm_lsp, has_db) =
            {
                let mut inner = self.lock();
                let rec = inner.projects.get_mut(project_id).ok_or_else(|| {
                    LspDapError::UnknownProject {
                        project_id: project_id.to_string(),
                    }
                })?;
                rec.state = ProjectLifecycleState::Waking;
                rec.last_activity_at = Instant::now();
                (rec.has_jvm_lsp, rec.has_db)
            };

        let standalone_kinds = self.standalone_lsp.registered_kinds(project_id);

        let jvm_fut = async {
            if has_jvm_lsp {
                self.jdtls
                    .ensure_ready(project_id, None)
                    .await
                    .map(|_| true)
            } else {
                Ok(false)
            }
        };

        let standalone_fut = async {
            let mut woken = Vec::with_capacity(standalone_kinds.len());
            for kind in &standalone_kinds {
                self.standalone_lsp.ensure_ready(project_id, *kind).await?;
                woken.push(*kind);
            }
            Ok::<_, LspDapError>(woken)
        };

        let db_fut = async {
            if has_db {
                self.db
                    .wake_project(project_id.as_str())
                    .await
                    .map(Some)
                    .map_err(|err| LspDapError::Io {
                        path: project_id.to_string(),
                        message: err.to_string(),
                    })
            } else {
                Ok(None)
            }
        };

        let (jvm_res, standalone_res, db_res) = tokio::join!(jvm_fut, standalone_fut, db_fut);

        let result = (|| -> Result<ProjectWakeReport, LspDapError> {
            let jvm_woken = jvm_res?;
            let standalone_lsps_woken = standalone_res?;
            let db_wake = db_res?;
            let resumed_interactive_sessions = self
                .interactive
                .resume_project_sessions(project_id.as_str());
            Ok(ProjectWakeReport {
                project_id: project_id.clone(),
                jvm_woken,
                standalone_lsps_woken,
                db_wake,
                resumed_interactive_sessions,
            })
        })();

        let mut inner = self.lock();
        if let Some(rec) = inner.projects.get_mut(project_id) {
            rec.last_activity_at = Instant::now();
            match &result {
                Ok(_) => rec.state = ProjectLifecycleState::Active,
                Err(err) => rec.state = ProjectLifecycleState::Failed(err.to_string()),
            }
        }
        result
    }

    /// Hibernates all eligible services for `project_id`.
    ///
    /// - Reuses `JdtlsSessionManager::hibernate_project` (KOVA-038 `hibernated_state.json`).
    /// - Hibernates registered TS/Dart LSPs while preserving diagnostics.
    /// - Hibernates DB sessions while preserving connection & SQL tab snapshots.
    /// - Applies [`InteractiveSessionGuard::on_project_hibernate`] — active Herdr agents and
    ///   PTYs are never implicitly killed or paused.
    ///
    /// # Errors
    /// Returns [`LspDapError::UnknownProject`] when `project_id` is not registered.
    pub async fn hibernate_project(
        &self,
        project_id: &ProjectId,
        explicit_interactive_confirmation: Option<&ExplicitSuspendConfirmation>,
        force_db: bool,
    ) -> Result<ProjectHibernateReport, LspDapError> {
        let (has_jvm_lsp, has_db) =
            {
                let mut inner = self.lock();
                let rec = inner.projects.get_mut(project_id).ok_or_else(|| {
                    LspDapError::UnknownProject {
                        project_id: project_id.to_string(),
                    }
                })?;
                rec.state = ProjectLifecycleState::Hibernating;
                (rec.has_jvm_lsp, rec.has_db)
            };

        let mut total_freed = 0u64;
        let mut diagnostics_preserved = 0usize;

        // 1. JVM LSP (KOVA-038 reuse).
        if has_jvm_lsp {
            let prior_jvm_rss = match self.jdtls.phase(project_id) {
                Ok(ProjectSessionPhase::Ready { last_rss_bytes, .. }) => {
                    last_rss_bytes.unwrap_or(0)
                }
                _ => 0,
            };
            self.jdtls.hibernate_project(project_id).await?;
            if let Ok(ProjectSessionPhase::Hibernated {
                diagnostics_count,
                last_rss_bytes_freed,
                ..
            }) = self.jdtls.phase(project_id)
            {
                diagnostics_preserved = diagnostics_preserved.saturating_add(diagnostics_count);
                total_freed =
                    total_freed.saturating_add(last_rss_bytes_freed.unwrap_or(prior_jvm_rss));
            }
        }

        // 2. Standalone TS / Dart LSPs.
        let standalone_freed = self.standalone_lsp.hibernate_project(project_id).await;
        total_freed = total_freed.saturating_add(standalone_freed);
        for kind in self.standalone_lsp.registered_kinds(project_id) {
            if let Ok(store) = self.standalone_lsp.diagnostics(project_id, kind) {
                diagnostics_preserved = diagnostics_preserved.saturating_add(store.total_count());
            }
        }

        // 3. DB worker hibernation (preserves snapshots, defers on active tx unless forced).
        let mut db_connections_saved = 0usize;
        let db_outcome = if has_db {
            let outcome = self
                .db
                .hibernate_project(project_id.as_str(), force_db)
                .await;
            total_freed =
                total_freed.saturating_add(self.db.last_freed_rss_bytes(project_id.as_str()));
            db_connections_saved = self.db.connection_snapshots(project_id.as_str()).len();
            Some(outcome)
        } else {
            None
        };

        // 4. Interactive Herdr agents / PTYs — explicit policy, never implicitly killed/paused.
        let now_unix = unix_now_s();
        let interactive_outcome = self.interactive.on_project_hibernate(
            project_id.as_str(),
            explicit_interactive_confirmation,
            now_unix,
        );

        let final_state = ProjectLifecycleState::Hibernated {
            hibernated_at_unix_s: now_unix,
            diagnostics_preserved,
            db_connections_saved,
            rss_freed_bytes: total_freed,
        };

        {
            let mut inner = self.lock();
            if let Some(rec) = inner.projects.get_mut(project_id) {
                rec.state = final_state.clone();
                rec.last_freed_rss_bytes = total_freed;
            }
        }

        Ok(ProjectHibernateReport {
            project_id: project_id.clone(),
            state: final_state,
            db_outcome,
            interactive_outcome,
            rss_freed_bytes: total_freed,
        })
    }

    /// Runs one watchdog tick driven by the Tokio clock (pausable in tests).
    ///
    /// - Samples RSS across JVM, TS/Dart, and DB services.
    /// - Protects the active project/worktree and any project with foreground Run/Debug.
    /// - Transitions idle background projects through `Active` -> `Idle` -> `Hibernating` -> `Hibernated`.
    ///
    /// # Errors
    /// Propagates errors from the underlying [`JdtlsSessionManager::run_watchdog_tick`].
    pub async fn run_watchdog_tick(&self) -> Result<ProjectWatchdogReport, LspDapError> {
        // Keep foreground Run/Debug projects fresh in KOVA-038 JdtlsSessionManager so its
        // idle watchdog never hibernates a JVM backing an active foreground Run/Debug session.
        let fg_jvm_projects: Vec<ProjectId> = {
            let inner = self.lock();
            inner
                .projects
                .values()
                .filter(|r| r.has_jvm_lsp && r.foreground_run_debug_count > 0)
                .map(|r| r.project_id.clone())
                .collect()
        };
        for pid in fg_jvm_projects {
            drop(self.jdtls.record_activity(&pid, ActivityKind::LspRequest));
        }

        // Tick KOVA-038 JDTLS watchdog for RSS sampling and memory budgets.
        let _jdtls_report = self.jdtls.run_watchdog_tick().await?;

        let now = Instant::now();
        let mut to_sample_standalone = Vec::new();
        let mut to_sample_db = Vec::new();
        let mut to_hibernate = Vec::new();
        let mut protected = Vec::new();

        {
            let mut inner = self.lock();
            let active_id = inner
                .active_workspace
                .as_ref()
                .map(|w| w.project_id.clone());

            for rec in inner.projects.values_mut() {
                if !rec.state.is_hibernated() {
                    to_sample_standalone.push(rec.project_id.clone());
                    if rec.has_db {
                        to_sample_db.push(rec.project_id.clone());
                    }
                }

                let is_active = active_id.as_ref() == Some(&rec.project_id);
                let has_fg = rec.foreground_run_debug_count > 0;
                if is_active || has_fg {
                    protected.push(rec.project_id.clone());
                    continue;
                }

                let Some(idle_limit) = rec.auto_hibernate_idle else {
                    continue;
                };

                if rec.state.is_awake() {
                    let idle_for = now.saturating_duration_since(rec.last_activity_at);
                    if idle_for >= idle_limit {
                        to_hibernate.push(rec.project_id.clone());
                    } else if idle_for > Duration::ZERO
                        && matches!(rec.state, ProjectLifecycleState::Active)
                    {
                        rec.state = ProjectLifecycleState::Idle;
                    }
                }
            }
        }

        // Sample standalone LSP & DB RSS separately.
        for pid in &to_sample_standalone {
            for kind in self.standalone_lsp.registered_kinds(pid) {
                let _ = self.standalone_lsp.sample_rss_bytes(pid, kind).await;
            }
        }
        for pid in &to_sample_db {
            let _ = self.db.sample_rss_bytes(pid.as_str()).await;
        }

        // Hibernate idle background projects (no implicit suspend of Herdr/PTY, no force DB).
        let mut hibernated = Vec::new();
        for pid in to_hibernate {
            if self.hibernate_project(&pid, None, false).await.is_ok() {
                hibernated.push(pid);
            }
        }

        protected.sort();
        hibernated.sort();
        Ok(ProjectWatchdogReport {
            hibernated_projects: hibernated,
            protected_projects: protected,
            sleeping_project_count: self.sleeping_project_count(),
        })
    }
}
