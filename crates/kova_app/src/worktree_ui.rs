//! Host coordinator connecting `kova_ui`'s worktree top bar, global `Blocked` queue, and
//! `Finish` menu (`KOVA-097`) to `kova_core::WorkspaceContexts` (`KOVA-092`),
//! `kova_app::worktree` (`KOVA-094`), `KOVA-093` confirmation/redaction policies, and
//! `HerdrHostService` (`KOVA-102`).
//!
//! All state transitions and boundary validations in [`WorktreeUiCoordinator`] are headless so
//! they can be verified deterministically without a GPUI window.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use kova_config::{
    ChildProcessEnvironment, KovaPaths, WorktreePathBoundary, contains_url_credentials,
    is_secret_key_name, redact_sensitive_text,
};
use kova_core::{
    ActiveWorkspaceContext, ProjectError, ProjectId, WorkspaceContexts, WorktreeContextKey,
    WorktreeId, project_display_name,
};
use kova_tools::git::{
    GitError, GitRepository, WorktreeAddRequest, WorktreeBranchSpec, WorktreeEntry,
    WorktreeRemoveOptions, WorktreeRole,
};
use kova_tools::herdr::{
    AgentProviderKind, AgentProviderSpec, BlockedKind, SessionAvailability, SessionId, SessionKind,
    SessionLifecycle, SessionSnapshot, StartSessionRequest,
};
use kova_ui::{
    AddProjectPreview, BatchReviewHandoffOutcome, BatchReviewHostCommand, BlockedDecision,
    BlockedQueueItem, BlockedQueueSnapshot, FileLinkError, FinishActionKind, FinishOperationResult,
    MiniHerdrHostCommand, MiniHerdrLaunchItem, WorktreeAccentSlot, WorktreeAgentStatus,
    WorktreeBarItem, WorktreeBarSnapshot, WorktreeHostCommand, inspect_project_preview,
    resolve_path_and_line_in_worktree, sanitize_handoff_text,
};

use crate::agent_handoff::{
    AgentHandoffDelivery, AgentHandoffError, resolve_active_worktree_agent,
};
use crate::herdr::{HerdrCommand, HerdrEvent, HerdrHostService};
use crate::worktree::{WorktreeLifecycleError, create_task_worktree, remove_task_worktree};

/// Errors returned by [`WorktreeUiCoordinator`] when handling a [`WorktreeHostCommand`].
#[derive(Debug, thiserror::Error)]
pub enum WorktreeUiError {
    /// Underlying worktree lifecycle or Git error (`KOVA-094`).
    #[error(transparent)]
    Lifecycle(#[from] WorktreeLifecycleError),
    /// Git repository discovery or command error.
    #[error(transparent)]
    Git(#[from] GitError),
    /// Workspace context registry error (`KOVA-092`).
    #[error(transparent)]
    Project(#[from] ProjectError),
    /// `KOVA-093` boundary: dirty worktree requires explicit `confirm_dirty: true`.
    #[error(
        "worktree `{branch}` has {dirty_count} uncommitted change(s); explicit confirmation is required"
    )]
    DirtyConfirmationRequired {
        /// Branch checked out in the dirty worktree.
        branch: String,
        /// Number of uncommitted/untracked files.
        dirty_count: usize,
    },
    /// Operation is forbidden on `main BASE`.
    #[error("cannot execute `{kind:?}` on main BASE worktree")]
    MainBaseProtected {
        /// Rejected finish action kind.
        kind: FinishActionKind,
    },
    /// Local merge or PR verification failed.
    #[error("{message}")]
    FinishFailed {
        /// Redacted error description.
        message: String,
    },
    /// Pre-start validation rejected unsafe paths, secret env vars, or branch/port collisions (`KOVA-114`).
    #[error("{message}")]
    PreStartValidationFailed {
        /// Redacted validation error description.
        message: String,
    },
    /// Mini-Herdr `File:line` validation or physical worktree routing error (`KOVA-103`).
    #[error(transparent)]
    FileLink(#[from] FileLinkError),
}

/// Validated pre-start launch configuration stored per created task worktree (`KOVA-114`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorktreeLaunchConfig {
    /// Optional agent provider selected for this worktree.
    pub agent_provider: Option<String>,
    /// Canonical external symlink root directories allowlisted via [`WorktreePathBoundary`].
    pub symlink_allowlist: Vec<PathBuf>,
    /// Validated non-secret environment overrides.
    pub env_overrides: BTreeMap<String, String>,
    /// Optional explicit port offset (`1..=9999`).
    pub port_offset: Option<u16>,
    /// Optional base TCP port (`>= 1024`).
    pub base_port: Option<u16>,
}

/// Inspects a local directory for the *Add Project* workflow (`KOVA-114`), detecting build stack
/// and `main BASE` branch metadata.
#[must_use]
pub fn inspect_project_for_add(root: &Path) -> AddProjectPreview {
    inspect_project_preview(root)
}

/// Outcome returned by [`WorktreeUiCoordinator::handle_mini_herdr_command`] (`KOVA-103`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MiniHerdrDispatchOutcome {
    /// Requested starting a new `Claude`, `Codex`, `Gemini`, or `Shell` session in the active worktree.
    SessionLaunchRequested {
        /// Activated target workspace context.
        active: ActiveWorkspaceContext,
        /// Selected Mini-Herdr launch menu item.
        item: MiniHerdrLaunchItem,
    },
    /// Sent prompt or shell text to a worktree session without `force`.
    PromptSent {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Target session identifier.
        session_id: SessionId,
    },
    /// Processed an explicit human `Y` / `N` decision on a blocked session and refreshed the global queue.
    BlockedResolved {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Resolved session identifier.
        session_id: SessionId,
        /// Explicit human `Y` or `N` decision.
        decision: BlockedDecision,
        /// Resulting session lifecycle after the explicit decision.
        next_lifecycle: SessionLifecycle,
        /// Updated global cross-project `Blocked` queue snapshot.
        blocked_snapshot: BlockedQueueSnapshot,
    },
    /// Validated and routed a `File:line[:col]` link strictly inside the matching physical worktree.
    OpenFileInWorktree {
        /// Owning project root (for window lookup).
        project_root: PathBuf,
        /// Matching physical worktree root.
        worktree_root: PathBuf,
        /// Matching worktree identity.
        worktree_id: WorktreeId,
        /// Verified absolute path inside `worktree_root`.
        absolute_path: PathBuf,
        /// 1-based line number.
        line: usize,
        /// 1-based column number.
        column: usize,
    },
    /// Requested non-escalating `terminal.interrupt` on a session.
    InterruptRequested {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Target session identifier.
        session_id: SessionId,
    },
}

/// Outcome returned by [`WorktreeUiCoordinator::handle_command`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeUiDispatchOutcome {
    /// Active `(ProjectId, WorktreeId)` switched.
    Activated {
        /// Newly active workspace context.
        active: ActiveWorkspaceContext,
        /// Updated worktree top-bar snapshot for `active.project_id`.
        bar_snapshot: WorktreeBarSnapshot,
    },
    /// New linked task worktree created and activated.
    WorktreeCreated {
        /// Newly active linked worktree context.
        active: ActiveWorkspaceContext,
        /// Updated worktree top-bar snapshot for `active.project_id`.
        bar_snapshot: WorktreeBarSnapshot,
    },
    /// Requested focusing/opening the worktree's terminal or agent pane.
    FocusTerminal {
        /// Active workspace context.
        active: ActiveWorkspaceContext,
    },
    /// Cross-project blocked target activated without sending automatic `Y/N`.
    BlockedTargetActivated {
        /// Activated target context.
        active: ActiveWorkspaceContext,
        /// Target Herdr session to focus in the terminal/agent dock.
        session_id: String,
        /// Updated worktree top-bar snapshot for the target project.
        bar_snapshot: WorktreeBarSnapshot,
    },
    /// A `Finish` action (`CreatePr`, `LocalMerge`, or `CleanupWorktree`) completed.
    FinishCompleted {
        /// Redacted result payload for UI display.
        result: FinishOperationResult,
        /// Active context after the finish operation (falls back to `main BASE` after cleanup).
        active: Option<ActiveWorkspaceContext>,
        /// Updated worktree top-bar snapshot for the project.
        bar_snapshot: WorktreeBarSnapshot,
    },
}

/// Snapshot returned after instantly detaching one linked worktree from in-memory state.
#[derive(Debug, Clone)]
pub struct DetachedWorktreeCleanup {
    /// Owning project root.
    pub project_root: PathBuf,
    /// Linked worktree directory to remove on disk.
    pub target_root: PathBuf,
    /// Display branch name for status notices.
    pub branch: String,
    /// Updated active workspace context (switched back to `main BASE` if needed).
    pub active: Option<ActiveWorkspaceContext>,
    /// Optimistically updated worktree bar snapshot.
    pub bar_snapshot: WorktreeBarSnapshot,
}

/// Snapshot returned after instantly detaching all linked worktrees of a project.
#[derive(Debug, Clone)]
pub struct DetachedAllWorktreesCleanup {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Owning project root.
    pub main_root: PathBuf,
    /// Updated active workspace context (switched back to `main BASE` if needed).
    pub active: Option<ActiveWorkspaceContext>,
    /// Optimistically updated worktree bar snapshot containing only `main BASE`.
    pub bar_snapshot: WorktreeBarSnapshot,
}

/// Headless coordinator synchronizing `WorkspaceContexts`, Git worktrees, and Herdr sessions with
/// `kova_ui`'s top bar, blocked queue, and finish menu.
#[derive(Debug)]
pub struct WorktreeUiCoordinator {
    contexts: WorkspaceContexts,
    paths: KovaPaths,
    sessions: BTreeMap<(ProjectId, WorktreeId), Vec<SessionSnapshot>>,
    project_names: BTreeMap<ProjectId, String>,
    worktree_branches: BTreeMap<(ProjectId, WorktreeId), String>,
    launch_configs: BTreeMap<(ProjectId, WorktreeId), WorktreeLaunchConfig>,
    cached_bar_snapshots: BTreeMap<ProjectId, WorktreeBarSnapshot>,
    herdr: Option<HerdrHostService>,
}

impl WorktreeUiCoordinator {
    /// Creates a new coordinator backed by `contexts` and `paths`.
    #[must_use]
    pub fn new(contexts: WorkspaceContexts, paths: KovaPaths) -> Self {
        let mut project_names = BTreeMap::new();
        for (id, project) in &contexts.projects {
            project_names.insert(id.clone(), project_display_name(&project.root));
        }
        Self {
            contexts,
            paths,
            sessions: BTreeMap::new(),
            project_names,
            worktree_branches: BTreeMap::new(),
            launch_configs: BTreeMap::new(),
            cached_bar_snapshots: BTreeMap::new(),
            herdr: None,
        }
    }

    /// Returns the last cached [`WorktreeBarSnapshot`] for `project_id`, if any (`KOVA-123`).
    #[must_use]
    pub fn cached_bar_snapshot(&self, project_id: &ProjectId) -> Option<&WorktreeBarSnapshot> {
        self.cached_bar_snapshots.get(project_id)
    }

    /// Returns the validated [`WorktreeLaunchConfig`] stored for `(project_id, worktree_id)`,
    /// if the worktree was created with pre-start configuration (`KOVA-114`).
    #[must_use]
    pub fn launch_config(
        &self,
        project_id: &ProjectId,
        worktree_id: &WorktreeId,
    ) -> Option<&WorktreeLaunchConfig> {
        self.launch_configs
            .get(&(project_id.clone(), worktree_id.clone()))
    }

    /// Returns all currently reserved explicit port offsets for `project_id`.
    #[must_use]
    pub fn used_port_offsets(&self, project_id: &ProjectId) -> Vec<u16> {
        self.launch_configs
            .iter()
            .filter(|((pid, _), _)| pid == project_id)
            .filter_map(|(_, cfg)| cfg.port_offset)
            .collect()
    }

    /// Attaches a [`HerdrHostService`] handle so worktree switches notify Herdr Core.
    pub fn set_herdr_service(&mut self, herdr: HerdrHostService) {
        self.herdr = Some(herdr);
    }

    /// Returns a read-only reference to the managed [`WorkspaceContexts`].
    #[must_use]
    pub const fn contexts(&self) -> &WorkspaceContexts {
        &self.contexts
    }

    /// Returns a mutable reference to the managed [`WorkspaceContexts`].
    pub const fn contexts_mut(&mut self) -> &mut WorkspaceContexts {
        &mut self.contexts
    }

    /// Registers a project root into [`WorkspaceContexts`] and records its display name.
    ///
    /// # Errors
    /// Returns [`ProjectError`] if opening or validating the project fails.
    pub fn open_project(&mut self, root: &Path) -> Result<ProjectId, ProjectError> {
        let project_id = self.contexts.open_project(root, &self.paths)?;
        if let Some(project) = self.contexts.projects.get(&project_id) {
            self.project_names
                .insert(project_id.clone(), project_display_name(&project.root));
        }
        self.sync_discovered_worktrees(&project_id);
        Ok(project_id)
    }

    /// Registers the project at `root` in memory without running synchronous Git commands,
    /// returning its [`ProjectId`] and any cached [`WorktreeBarSnapshot`] for instant UI switching
    /// (`KOVA-137`).
    ///
    /// Callers follow up with [`spawn_worktree_bar_refresh`] on a background worker thread.
    ///
    /// # Errors
    /// Returns [`ProjectError`] when `root` cannot be canonicalized or registered.
    pub fn open_project_fast(
        &mut self,
        root: &Path,
    ) -> Result<(ProjectId, Option<WorktreeBarSnapshot>), ProjectError> {
        let project_id = self.contexts.open_project(root, &self.paths)?;
        if let Some(project) = self.contexts.projects.get(&project_id) {
            self.project_names
                .insert(project_id.clone(), project_display_name(&project.root));
        }
        let cached = self.cached_bar_snapshots.get(&project_id).cloned();
        Ok((project_id, cached))
    }

    /// Registers any existing, non-prunable Git linked worktrees for `project_id` into
    /// `self.contexts` so clicking a discovered worktree pill in the top bar can activate it
    /// immediately even across app restarts or CLI-created worktrees.
    fn sync_discovered_worktrees(&mut self, project_id: &ProjectId) {
        let Some(project_root) = self
            .contexts
            .projects
            .get(project_id)
            .map(|p| p.root.clone())
        else {
            return;
        };
        let Ok(repo) = GitRepository::discover(&project_root) else {
            return;
        };
        let Ok(roots) = repo.list_worktree_roots() else {
            return;
        };
        for root in roots {
            drop(
                self.contexts
                    .register_worktree(project_id, &root, &self.paths),
            );
        }
    }

    /// Records the latest Herdr session snapshots for `(project_id, worktree_id)`.
    pub fn update_sessions(
        &mut self,
        project_id: ProjectId,
        worktree_id: WorktreeId,
        sessions: Vec<SessionSnapshot>,
    ) {
        self.sessions.insert((project_id, worktree_id), sessions);
    }

    /// Applies an incoming [`HerdrEvent`] to the coordinator's cached session state.
    pub fn apply_herdr_event(&mut self, event: &HerdrEvent) {
        match event {
            HerdrEvent::SessionsUpdated {
                project_id,
                worktree_id,
                sessions,
            } => {
                self.sessions
                    .insert((project_id.clone(), worktree_id.clone()), sessions.clone());
            }
            HerdrEvent::BlockedPromptObserved {
                session_id,
                kind,
                summary,
            } => {
                for list in self.sessions.values_mut() {
                    if let Some(snap) = list
                        .iter_mut()
                        .find(|s| &s.binding.session_id == session_id)
                    {
                        snap.lifecycle = SessionLifecycle::Blocked {
                            kind: kind.clone(),
                            summary: summary.clone(),
                        };
                    }
                }
            }
            _ => {}
        }
    }

    /// Builds a per-project [`WorktreeBarSnapshot`] combining Git worktrees (`KOVA-094`) with
    /// Herdr session states (`KOVA-102`), registering any newly discovered live worktrees and
    /// updating the per-project snapshot cache (`KOVA-123`).
    ///
    /// # Errors
    /// Returns [`WorktreeUiError`] when the project is unknown or Git discovery/listing fails.
    pub fn build_worktree_bar_snapshot(
        &mut self,
        project_id: &ProjectId,
    ) -> Result<WorktreeBarSnapshot, WorktreeUiError> {
        let project_root = self
            .contexts
            .projects
            .get(project_id)
            .ok_or_else(|| ProjectError::InvalidWorkspaceContext {
                message: format!("project `{project_id}` is not registered"),
            })?
            .root
            .clone();
        let repo = GitRepository::discover(&project_root)?;
        let entries = repo.list_worktrees()?;
        self.apply_refreshed_worktree_entries(project_id, entries)
    }

    /// Rebuilds and caches the [`WorktreeBarSnapshot`] for `project_id` from pre-fetched
    /// [`WorktreeEntry`] values (for example from a background `git worktree list` refresh in
    /// `KOVA-123`) without blocking on Git I/O.
    ///
    /// Always binds `active_worktree_id` to the coordinator's current active context so concurrent
    /// switches never race with stale background refreshes.
    ///
    /// # Errors
    /// Returns [`WorktreeUiError`] when `project_id` is not registered or worktree ID derivation
    /// fails.
    pub fn apply_refreshed_worktree_entries(
        &mut self,
        project_id: &ProjectId,
        entries: Vec<WorktreeEntry>,
    ) -> Result<WorktreeBarSnapshot, WorktreeUiError> {
        let main_wt_id = self
            .contexts
            .projects
            .get(project_id)
            .ok_or_else(|| ProjectError::InvalidWorkspaceContext {
                message: format!("project `{project_id}` is not registered"),
            })?
            .main_worktree_id()?;

        let mut items = Vec::with_capacity(entries.len());
        let mut linked_idx = 0usize;

        for entry in entries {
            if entry.is_prunable || !entry.root.is_dir() {
                continue;
            }
            drop(
                self.contexts
                    .register_worktree(project_id, &entry.root, &self.paths),
            );
            let worktree_id = WorktreeId::from_root(&entry.root, &self.paths)?;
            let is_registered = self
                .contexts
                .projects
                .get(project_id)
                .is_some_and(|project| project.worktrees.contains_key(&worktree_id));
            if !is_registered {
                drop(
                    self.contexts
                        .register_worktree(project_id, &entry.root, &self.paths),
                );
            }

            let is_main_base = entry.role == WorktreeRole::MainBase;
            let accent = if is_main_base {
                WorktreeAccentSlot::Main
            } else {
                let slot = WorktreeAccentSlot::for_linked_index(linked_idx);
                linked_idx += 1;
                slot
            };
            let branch = entry.branch().map_or_else(
                || {
                    entry
                        .head_oid
                        .as_deref()
                        .map_or_else(|| "HEAD".to_owned(), |oid| oid.chars().take(7).collect())
                },
                str::to_owned,
            );
            self.worktree_branches
                .insert((project_id.clone(), worktree_id.clone()), branch.clone());

            let sessions = self
                .sessions
                .get(&(project_id.clone(), worktree_id.clone()))
                .map_or(&[][..], Vec::as_slice);
            let (agent_glyph, status, has_running_agent) = summarize_sessions(sessions);

            let (changed_count, is_dirty, dirty_preview) = match &entry.status {
                Some(st) => (
                    st.dirty_paths.len(),
                    !st.is_clean,
                    st.dirty_paths
                        .iter()
                        .take(8)
                        .map(|path| redact_sensitive_text(path))
                        .collect(),
                ),
                None => (0, false, Vec::new()),
            };

            items.push(WorktreeBarItem {
                project_id: project_id.clone(),
                worktree_id,
                is_main_base,
                accent,
                branch,
                agent_glyph,
                status,
                changed_count,
                is_dirty,
                is_locked: entry.is_locked,
                has_running_agent,
                root_path: Some(entry.root),
                dirty_preview,
            });
        }

        let active_worktree_id = self
            .contexts
            .active
            .as_ref()
            .filter(|active| &active.project_id == project_id)
            .map_or(main_wt_id, |active| active.worktree_id.clone());

        let snapshot = WorktreeBarSnapshot {
            project_id: project_id.clone(),
            active_worktree_id,
            items,
        };
        self.cached_bar_snapshots
            .insert(project_id.clone(), snapshot.clone());
        Ok(snapshot)
    }

    /// Builds the global cross-project [`BlockedQueueSnapshot`] from all cached Herdr sessions.
    #[must_use]
    pub fn build_blocked_queue_snapshot(&self) -> BlockedQueueSnapshot {
        let mut items = Vec::new();
        for ((project_id, worktree_id), sessions) in &self.sessions {
            let project_name = self
                .project_names
                .get(project_id)
                .cloned()
                .unwrap_or_else(|| project_id.as_str().to_owned());
            let worktree_branch = self
                .worktree_branches
                .get(&(project_id.clone(), worktree_id.clone()))
                .cloned()
                .unwrap_or_else(|| worktree_id.as_str().to_owned());

            for snap in sessions {
                let SessionLifecycle::Blocked { kind, summary } = &snap.lifecycle else {
                    continue;
                };
                let agent_name = match &snap.binding.kind {
                    SessionKind::Agent(spec) => spec.provider.as_str().to_owned(),
                    SessionKind::Shell => snap
                        .binding
                        .name
                        .clone()
                        .unwrap_or_else(|| "shell".to_owned()),
                };
                let reason_badge = match kind {
                    Some(BlockedKind::Permission) => "PERMISSION".to_owned(),
                    Some(BlockedKind::Question) => "QUESTION".to_owned(),
                    Some(BlockedKind::Auth) => "AUTH".to_owned(),
                    Some(BlockedKind::Other(other)) => {
                        redact_sensitive_text(&other.to_ascii_uppercase())
                    }
                    None => "BLOCKED".to_owned(),
                };
                let summary_text = summary.as_deref().map_or_else(
                    || "Waiting for human review".to_owned(),
                    redact_sensitive_text,
                );
                items.push(BlockedQueueItem {
                    project_id: project_id.clone(),
                    project_name: project_name.clone(),
                    worktree_id: worktree_id.clone(),
                    worktree_branch: worktree_branch.clone(),
                    session_id: snap.binding.session_id.as_str().to_owned(),
                    agent_name,
                    reason_badge,
                    summary: summary_text,
                    since: None,
                });
            }
        }
        BlockedQueueSnapshot { items }
    }

    /// Executes a [`WorktreeHostCommand`] coming from `kova_ui`.
    ///
    /// # Errors
    /// Returns [`WorktreeUiError`] if context activation, Git lifecycle, or `KOVA-093` policy
    /// validation fails.
    #[allow(
        clippy::too_many_lines,
        reason = "central match dispatching every WorktreeHostCommand variant"
    )]
    pub fn handle_command(
        &mut self,
        command: WorktreeHostCommand,
    ) -> Result<WorktreeUiDispatchOutcome, WorktreeUiError> {
        match command {
            WorktreeHostCommand::SelectWorktree {
                project_id,
                worktree_id,
            } => {
                let needs_sync = self
                    .contexts
                    .projects
                    .get(&project_id)
                    .is_none_or(|project| !project.worktrees.contains_key(&worktree_id));
                if needs_sync {
                    self.sync_discovered_worktrees(&project_id);
                }
                let active = self
                    .contexts
                    .activate(&self.paths, &project_id, &worktree_id)?
                    .clone();
                self.notify_herdr_switch(&active);
                let bar_snapshot =
                    if let Some(cached) = self.cached_bar_snapshots.get_mut(&project_id) {
                        cached.active_worktree_id = active.worktree_id.clone();
                        cached.clone()
                    } else {
                        self.build_worktree_bar_snapshot(&project_id)?
                    };
                Ok(WorktreeUiDispatchOutcome::Activated {
                    active,
                    bar_snapshot,
                })
            }
            WorktreeHostCommand::CreateTaskWorktree {
                project_id,
                branch,
                base,
                agent_provider,
                symlink_allowlist,
                env_overrides,
                port_offset,
                base_port,
            } => self.create_task_worktree_command(
                &project_id,
                branch,
                base,
                agent_provider.as_deref(),
                &symlink_allowlist,
                env_overrides,
                port_offset,
                base_port,
            ),
            WorktreeHostCommand::OpenWorktreeTerminal {
                project_id,
                worktree_id,
            } => {
                let active = self
                    .contexts
                    .activate(&self.paths, &project_id, &worktree_id)?
                    .clone();
                self.notify_herdr_switch(&active);
                Ok(WorktreeUiDispatchOutcome::FocusTerminal { active })
            }
            WorktreeHostCommand::ActivateBlockedTarget {
                project_id,
                worktree_id,
                session_id,
            } => {
                let active = self
                    .contexts
                    .activate(&self.paths, &project_id, &worktree_id)?
                    .clone();
                // Contract KOVA-102: only switch focus to the blocked session; never send Y/N.
                self.notify_herdr_switch(&active);
                let bar_snapshot = self.build_worktree_bar_snapshot(&project_id)?;
                Ok(WorktreeUiDispatchOutcome::BlockedTargetActivated {
                    active,
                    session_id,
                    bar_snapshot,
                })
            }
            WorktreeHostCommand::ExecuteFinish {
                project_id,
                worktree_id,
                kind,
                confirm_dirty,
            } => self.execute_finish(&project_id, &worktree_id, kind, confirm_dirty),
            WorktreeHostCommand::CleanAllWorktrees { project_root } => {
                let removed = GitRepository::discover(&project_root).and_then(|repo| {
                    let roots = repo.list_worktree_roots()?;
                    let linked: Vec<PathBuf> = roots.into_iter().skip(1).collect();
                    kova_tools::git::fast_remove_worktree_dirs(&project_root, &linked)
                })?;
                if let Some(detached) =
                    self.detach_all_linked_worktrees_for_async_cleanup(&project_root)
                {
                    let main_wt_id = detached.bar_snapshot.active_worktree_id.clone();
                    return Ok(WorktreeUiDispatchOutcome::FinishCompleted {
                        result: FinishOperationResult {
                            project_id: detached.project_id,
                            worktree_id: main_wt_id,
                            kind: FinishActionKind::CleanupWorktree,
                            succeeded: true,
                            message: format!("Cleaned {removed} worktrees"),
                        },
                        active: detached.active,
                        bar_snapshot: detached.bar_snapshot,
                    });
                }
                Err(WorktreeUiError::FinishFailed {
                    message: format!("Cleaned {removed} worktrees"),
                })
            }
        }
    }

    /// Instantly detaches a single linked worktree from in-memory coordinator state (zero Git I/O)
    /// so the UI can switch back to `main BASE` and remove the worktree from the sidebar
    /// immediately while disk/Git cleanup runs asynchronously off the UI thread.
    ///
    /// # Errors
    /// Returns [`WorktreeUiError`] if the project/worktree is unknown or targets `main BASE`.
    pub fn detach_worktree_for_async_cleanup(
        &mut self,
        project_id: &ProjectId,
        worktree_id: &WorktreeId,
    ) -> Result<DetachedWorktreeCleanup, WorktreeUiError> {
        let (project_root, target_root, main_wt_id) = {
            let project = self.contexts.projects.get(project_id).ok_or_else(|| {
                ProjectError::InvalidWorkspaceContext {
                    message: format!("project `{project_id}` is not registered"),
                }
            })?;
            let worktree = project.worktrees.get(worktree_id).ok_or_else(|| {
                ProjectError::InvalidWorkspaceContext {
                    message: format!(
                        "worktree `{worktree_id}` is not registered in project `{project_id}`"
                    ),
                }
            })?;
            if project.is_main_worktree(worktree_id) {
                return Err(WorktreeUiError::MainBaseProtected {
                    kind: FinishActionKind::CleanupWorktree,
                });
            }
            (
                project.root.clone(),
                worktree.root.clone(),
                project.main_worktree_id()?,
            )
        };

        let branch = self
            .worktree_branches
            .remove(&(project_id.clone(), worktree_id.clone()))
            .unwrap_or_else(|| {
                target_root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("worktree")
                    .to_owned()
            });
        self.contexts
            .unregister_worktree(project_id, worktree_id, &self.paths)?;
        self.sessions
            .remove(&(project_id.clone(), worktree_id.clone()));
        self.launch_configs
            .remove(&(project_id.clone(), worktree_id.clone()));
        if let Some(active) = self.contexts.active.clone() {
            self.notify_herdr_switch(&active);
        }

        let active_wt_id = self
            .contexts
            .active
            .as_ref()
            .filter(|a| &a.project_id == project_id)
            .map_or(main_wt_id, |a| a.worktree_id.clone());
        let bar_snapshot = if let Some(cached) = self.cached_bar_snapshots.get_mut(project_id) {
            cached.items.retain(|item| &item.worktree_id != worktree_id);
            cached.active_worktree_id = active_wt_id;
            cached.clone()
        } else {
            WorktreeBarSnapshot {
                project_id: project_id.clone(),
                active_worktree_id: active_wt_id,
                items: Vec::new(),
            }
        };

        Ok(DetachedWorktreeCleanup {
            project_root,
            target_root,
            branch,
            active: self.contexts.active.clone(),
            bar_snapshot,
        })
    }

    /// Instantly detaches all linked worktrees for `project_root` from in-memory coordinator state
    /// (zero Git I/O), keeping `main BASE` intact and returning the updated snapshot if the project
    /// is currently registered.
    pub fn detach_all_linked_worktrees_for_async_cleanup(
        &mut self,
        project_root: &Path,
    ) -> Option<DetachedAllWorktreesCleanup> {
        let canonical =
            std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        let (project_id, main_root, main_wt_id, linked_ids) = {
            let (pid, project) = self.contexts.projects.iter().find(|(_, proj)| {
                proj.root == project_root
                    || proj.root == canonical
                    || std::fs::canonicalize(&proj.root).ok().as_deref()
                        == Some(canonical.as_path())
            })?;
            let main_id = project.main_worktree_id().ok()?;
            let linked: Vec<WorktreeId> = project
                .worktrees
                .keys()
                .filter(|wid| **wid != main_id)
                .cloned()
                .collect();
            (pid.clone(), project.root.clone(), main_id, linked)
        };

        for wid in &linked_ids {
            drop(
                self.contexts
                    .unregister_worktree(&project_id, wid, &self.paths),
            );
            self.sessions.remove(&(project_id.clone(), wid.clone()));
            self.launch_configs
                .remove(&(project_id.clone(), wid.clone()));
            self.worktree_branches
                .remove(&(project_id.clone(), wid.clone()));
        }
        if let Some(active) = self.contexts.active.clone() {
            self.notify_herdr_switch(&active);
        }

        let bar_snapshot = if let Some(cached) = self.cached_bar_snapshots.get_mut(&project_id) {
            cached.items.retain(|item| item.is_main_base);
            cached.active_worktree_id = main_wt_id;
            cached.clone()
        } else {
            WorktreeBarSnapshot {
                project_id: project_id.clone(),
                active_worktree_id: main_wt_id,
                items: Vec::new(),
            }
        };

        Some(DetachedAllWorktreesCleanup {
            project_id,
            main_root,
            active: self.contexts.active.clone(),
            bar_snapshot,
        })
    }

    fn execute_finish(
        &mut self,
        project_id: &ProjectId,
        worktree_id: &WorktreeId,
        kind: FinishActionKind,
        confirm_dirty: bool,
    ) -> Result<WorktreeUiDispatchOutcome, WorktreeUiError> {
        let (project_root, target_root, is_main) = {
            let project = self.contexts.projects.get(project_id).ok_or_else(|| {
                ProjectError::InvalidWorkspaceContext {
                    message: format!("project `{project_id}` is not registered"),
                }
            })?;
            let worktree = project.worktrees.get(worktree_id).ok_or_else(|| {
                ProjectError::InvalidWorkspaceContext {
                    message: format!(
                        "worktree `{worktree_id}` is not registered in project `{project_id}`"
                    ),
                }
            })?;
            (
                project.root.clone(),
                worktree.root.clone(),
                project.is_main_worktree(worktree_id),
            )
        };

        if is_main {
            return Err(WorktreeUiError::MainBaseProtected { kind });
        }

        let repo = GitRepository::discover(&project_root)?;
        let entries = repo.list_worktrees()?;
        let entry = entries
            .into_iter()
            .find(|e| e.root == target_root)
            .ok_or_else(|| WorktreeUiError::FinishFailed {
                message: "target worktree no longer exists in Git".to_owned(),
            })?;
        let branch = entry
            .branch()
            .map_or_else(|| "HEAD".to_owned(), str::to_owned);
        let dirty_count = entry.status.as_ref().map_or(0, |st| st.dirty_paths.len());
        let is_dirty = entry.status.as_ref().is_some_and(|st| !st.is_clean);

        if is_dirty && !confirm_dirty {
            return Err(WorktreeUiError::DirtyConfirmationRequired {
                branch,
                dirty_count,
            });
        }

        let message = match kind {
            FinishActionKind::CleanupWorktree => {
                let outcome = remove_task_worktree(
                    &repo,
                    &mut self.contexts,
                    project_id,
                    worktree_id,
                    WorktreeRemoveOptions { confirm_dirty },
                    &self.paths,
                )?;
                self.sessions
                    .remove(&(project_id.clone(), worktree_id.clone()));
                self.launch_configs
                    .remove(&(project_id.clone(), worktree_id.clone()));
                if let Some(active) = self.contexts.active.clone() {
                    self.notify_herdr_switch(&active);
                }
                format!(
                    "Removed worktree `{}` and returned to main BASE",
                    outcome.branch.as_deref().unwrap_or(&branch)
                )
            }
            FinishActionKind::LocalMerge => {
                run_git_local_merge(&project_root, &branch)?;
                format!("Merged branch `{branch}` into main BASE")
            }
            FinishActionKind::CreatePr => {
                format!("Branch `{branch}` is ready for pull request creation")
            }
        };

        let result = FinishOperationResult {
            project_id: project_id.clone(),
            worktree_id: worktree_id.clone(),
            kind,
            succeeded: true,
            message: redact_sensitive_text(&message),
        };
        let active = self.contexts.active.clone();
        let bar_snapshot = self.build_worktree_bar_snapshot(project_id)?;
        Ok(WorktreeUiDispatchOutcome::FinishCompleted {
            result,
            active,
            bar_snapshot,
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors WorktreeHostCommand::CreateTaskWorktree fields cleanly"
    )]
    fn create_task_worktree_command(
        &mut self,
        project_id: &ProjectId,
        branch: String,
        base: Option<String>,
        agent_provider: Option<&str>,
        symlink_allowlist: &[PathBuf],
        env_overrides: BTreeMap<String, String>,
        port_offset: Option<u16>,
        base_port: Option<u16>,
    ) -> Result<WorktreeUiDispatchOutcome, WorktreeUiError> {
        let project_root = self
            .contexts
            .projects
            .get(project_id)
            .ok_or_else(|| ProjectError::InvalidWorkspaceContext {
                message: format!("project `{project_id}` is not registered"),
            })?
            .root
            .clone();
        let repo = GitRepository::discover(&project_root)?;

        // Pre-start boundary checks (KOVA-114): reject collisions, unsafe paths, and
        // disallowed/secret env overrides BEFORE creating any Git worktree or mutating
        // WorkspaceContexts.
        let validated_launch = self.validate_pre_start_config(
            project_id,
            &project_root,
            &repo,
            &branch,
            agent_provider,
            symlink_allowlist,
            env_overrides,
            port_offset,
            base_port,
        )?;

        let target_path = default_task_worktree_path(&project_root, &branch);
        let request = WorktreeAddRequest {
            target_path,
            branch_spec: WorktreeBranchSpec::NewBranch { branch, base },
        };
        let created =
            create_task_worktree(&repo, &mut self.contexts, project_id, &request, &self.paths)?;
        let wt_id = created
            .worktree_id
            .ok_or_else(|| ProjectError::InvalidWorkspaceContext {
                message: "created worktree missing WorktreeId".to_owned(),
            })?;
        self.launch_configs
            .insert((project_id.clone(), wt_id.clone()), validated_launch);
        let active = self
            .contexts
            .activate(&self.paths, project_id, &wt_id)?
            .clone();
        self.notify_herdr_switch(&active);
        let bar_snapshot = self.build_worktree_bar_snapshot(project_id)?;
        Ok(WorktreeUiDispatchOutcome::WorktreeCreated {
            active,
            bar_snapshot,
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "pre-start boundary validator checks all CreateTaskWorktree fields atomically before Git mutation"
    )]
    fn validate_pre_start_config(
        &self,
        project_id: &ProjectId,
        project_root: &Path,
        repo: &GitRepository,
        branch: &str,
        agent_provider: Option<&str>,
        symlink_allowlist: &[PathBuf],
        env_overrides: BTreeMap<String, String>,
        port_offset: Option<u16>,
        base_port: Option<u16>,
    ) -> Result<WorktreeLaunchConfig, WorktreeUiError> {
        let trimmed_branch = branch.trim();
        if trimmed_branch.is_empty()
            || trimmed_branch.contains(char::is_whitespace)
            || trimmed_branch.contains("..")
            || trimmed_branch.starts_with('-')
            || trimmed_branch.starts_with('/')
            || trimmed_branch.ends_with('/')
        {
            return Err(WorktreeUiError::PreStartValidationFailed {
                message: format!("invalid branch name `{branch}`"),
            });
        }

        // Reject branch collisions against active worktrees before running `git worktree add`.
        let existing_worktrees = repo.list_worktrees()?;
        if existing_worktrees
            .iter()
            .any(|entry| entry.branch() == Some(trimmed_branch))
        {
            return Err(WorktreeUiError::PreStartValidationFailed {
                message: format!("branch `{trimmed_branch}` already exists in an active worktree"),
            });
        }

        // Reject unsafe symlink allowlist paths (traversal, relative, or non-directory roots).
        for path in symlink_allowlist {
            if !path.is_absolute()
                || path
                    .components()
                    .any(|component| component == Component::ParentDir)
            {
                return Err(WorktreeUiError::PreStartValidationFailed {
                    message: format!(
                        "unsafe symlink allowlist path `{}`: must be an absolute path without `..`",
                        path.display()
                    ),
                });
            }
        }
        let boundary =
            WorktreePathBoundary::new(project_root, symlink_allowlist).map_err(|err| {
                WorktreeUiError::PreStartValidationFailed {
                    message: redact_sensitive_text(&format!(
                        "invalid symlink allowlist boundary: {err}"
                    )),
                }
            })?;

        // Reject secret-bearing env names, malformed names, or embedded URL credentials.
        for (key, value) in &env_overrides {
            if is_secret_key_name(key) {
                return Err(WorktreeUiError::PreStartValidationFailed {
                    message: format!(
                        "secret-bearing environment variable `{key}` is forbidden; use OS keychain or runtime env references"
                    ),
                });
            }
            if contains_url_credentials(value) {
                return Err(WorktreeUiError::PreStartValidationFailed {
                    message: format!(
                        "environment variable `{key}` contains embedded URL credentials"
                    ),
                });
            }
        }
        ChildProcessEnvironment::from_process(&env_overrides).map_err(|err| {
            WorktreeUiError::PreStartValidationFailed {
                message: redact_sensitive_text(&format!("invalid environment override: {err}")),
            }
        })?;

        self.validate_port_config(project_id, port_offset, base_port)?;

        Ok(WorktreeLaunchConfig {
            agent_provider: agent_provider
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            symlink_allowlist: boundary.allowed_symlink_roots().to_vec(),
            env_overrides,
            port_offset,
            base_port,
        })
    }

    fn validate_port_config(
        &self,
        project_id: &ProjectId,
        port_offset: Option<u16>,
        base_port: Option<u16>,
    ) -> Result<(), WorktreeUiError> {
        if let Some(offset) = port_offset {
            if offset == 0 || offset > 9999 {
                return Err(WorktreeUiError::PreStartValidationFailed {
                    message: format!("port offset `{offset}` must be in 1..=9999"),
                });
            }
            if self.used_port_offsets(project_id).contains(&offset) {
                return Err(WorktreeUiError::PreStartValidationFailed {
                    message: format!("port offset `{offset}` collides with an existing worktree"),
                });
            }
        }
        if let Some(bp) = base_port {
            if bp < 1024 {
                return Err(WorktreeUiError::PreStartValidationFailed {
                    message: format!("base port `{bp}` must be >= 1024"),
                });
            }
            if let Some(offset) = port_offset {
                let effective = bp.checked_add(offset).ok_or_else(|| {
                    WorktreeUiError::PreStartValidationFailed {
                        message: format!(
                            "base port {bp} + offset {offset} overflows TCP port range"
                        ),
                    }
                })?;
                let port_collides = self
                    .launch_configs
                    .iter()
                    .filter(|((pid, _), _)| pid == project_id)
                    .filter_map(|(_, cfg)| cfg.base_port?.checked_add(cfg.port_offset?))
                    .any(|used_port| used_port == effective);
                if port_collides {
                    return Err(WorktreeUiError::PreStartValidationFailed {
                        message: format!(
                            "resolved port `{effective}` collides with an existing worktree"
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    fn notify_herdr_switch(&self, active: &ActiveWorkspaceContext) {
        if let Some(herdr) = &self.herdr {
            drop(herdr.send(HerdrCommand::SwitchWorktree(active.clone())));
        }
    }

    /// Executes a [`MiniHerdrHostCommand`] coming from the right Mini-Herdr panel (`KOVA-103`).
    ///
    /// Enforces worktree scoping for session launches, explicit human `Y/N` blocked decisions
    /// (updating the global `Blocked` queue), and physical worktree routing for `File:line`.
    ///
    /// # Errors
    /// Returns [`WorktreeUiError`] if the target `(ProjectId, WorktreeId)` is unknown or if a
    /// `File:line` target escapes the matching physical worktree root.
    pub fn handle_mini_herdr_command(
        &mut self,
        command: MiniHerdrHostCommand,
    ) -> Result<MiniHerdrDispatchOutcome, WorktreeUiError> {
        match command {
            MiniHerdrHostCommand::LaunchSession {
                project_id,
                worktree_id,
                item,
            } => {
                let active = self
                    .contexts
                    .activate(&self.paths, &project_id, &worktree_id)?
                    .clone();
                let kind = launch_item_to_session_kind(item);
                let request = StartSessionRequest {
                    project_id,
                    worktree_id,
                    worktree_root: active.worktree_root.clone(),
                    cwd: Some(active.worktree_root.clone()),
                    kind,
                    name: Some(item.label().to_owned()),
                    argv: Vec::new(),
                    env_overrides: BTreeMap::new(),
                };
                if let Some(herdr) = &self.herdr {
                    drop(herdr.send(HerdrCommand::StartSession(request)));
                }
                Ok(MiniHerdrDispatchOutcome::SessionLaunchRequested { active, item })
            }
            MiniHerdrHostCommand::SendPrompt {
                project_id,
                worktree_id,
                session_id,
                text,
            } => {
                self.validate_registered_worktree(&project_id, &worktree_id)?;
                if let Some(herdr) = &self.herdr {
                    drop(herdr.send(HerdrCommand::SendInput {
                        session_id: session_id.clone(),
                        text,
                        wait_ms: None,
                    }));
                }
                Ok(MiniHerdrDispatchOutcome::PromptSent {
                    project_id,
                    worktree_id,
                    session_id,
                })
            }
            MiniHerdrHostCommand::RespondBlocked {
                project_id,
                worktree_id,
                session_id,
                decision,
            } => self.respond_blocked_in_mini_herdr(project_id, worktree_id, session_id, decision),
            MiniHerdrHostCommand::OpenFileLink {
                project_id,
                worktree_id,
                path,
                line,
                column,
            } => {
                let (project_root, worktree_root) =
                    self.resolve_worktree_roots(&project_id, &worktree_id)?;
                let key = WorktreeContextKey::new(project_id, worktree_id.clone());
                let resolved =
                    resolve_path_and_line_in_worktree(&key, &worktree_root, &path, line, column)?;
                Ok(MiniHerdrDispatchOutcome::OpenFileInWorktree {
                    project_root,
                    worktree_root,
                    worktree_id,
                    absolute_path: resolved.absolute_path,
                    line: resolved.line,
                    column: resolved.column,
                })
            }
            MiniHerdrHostCommand::InterruptSession {
                project_id,
                worktree_id,
                session_id,
            } => {
                self.validate_registered_worktree(&project_id, &worktree_id)?;
                if let Some(herdr) = &self.herdr {
                    drop(herdr.send(HerdrCommand::StopInterrupt {
                        session_id: session_id.clone(),
                        timeout_ms: None,
                    }));
                }
                Ok(MiniHerdrDispatchOutcome::InterruptRequested {
                    project_id,
                    worktree_id,
                    session_id,
                })
            }
        }
    }

    /// Executes a [`BatchReviewHostCommand`] coming from the Diff Viewer's Batch Review
    /// (`KOVA-100`).
    ///
    /// Strict boundary invariants:
    /// - Only dispatches to an active, unblocked `SessionKind::Agent` session bound to the exact
    ///   `(project_id, worktree_id)` of the review basket (never `Shell`, never another worktree).
    /// - Re-sanitizes the prompt via [`sanitize_handoff_text`] before forwarding to Herdr.
    /// - Never returns an ambiguous error: any missing, finished, blocked, disconnected, or
    ///   unavailable session produces [`BatchReviewHandoffOutcome::Failed`] with a readable
    ///   message so the UI preserves all `N` review comments intact.
    #[must_use]
    pub fn handle_batch_review_command(
        &self,
        command: BatchReviewHostCommand,
    ) -> BatchReviewHandoffOutcome {
        let BatchReviewHostCommand::HandoffToAgent {
            project_id,
            worktree_id,
            preferred_session_id,
            comment_count,
            prompt,
        } = command;

        let fail = |reason: String| BatchReviewHandoffOutcome::Failed {
            project_id: project_id.clone(),
            worktree_id: worktree_id.clone(),
            reason: sanitize_handoff_text(&reason),
        };

        if comment_count == 0 || prompt.trim().is_empty() {
            return fail("Review comment basket is empty; nothing to send.".to_owned());
        }
        if let Err(err) = self.validate_registered_worktree(&project_id, &worktree_id) {
            return fail(format!(
                "Cannot send review comments: {err}. Review comments were kept."
            ));
        }

        let worktree_sessions = self
            .sessions
            .get(&(project_id.clone(), worktree_id.clone()))
            .map(Vec::as_slice)
            .unwrap_or_default();

        let target = if let Some(pref_id) = preferred_session_id.as_ref() {
            let Some(found) = worktree_sessions
                .iter()
                .find(|s| &s.binding.session_id == pref_id)
            else {
                return fail(format!(
                    "Agent session `{}` is not active in worktree `{worktree_id}`; review comments were kept.",
                    pref_id.as_str()
                ));
            };
            if !matches!(found.binding.kind, SessionKind::Agent(_)) {
                return fail(format!(
                    "Session `{}` is a Shell, not an Agent session; review comments were kept.",
                    pref_id.as_str()
                ));
            }
            found
        } else {
            let mut agents = worktree_sessions
                .iter()
                .filter(|s| matches!(s.binding.kind, SessionKind::Agent(_)));
            let ready = worktree_sessions.iter().find(|s| {
                matches!(s.binding.kind, SessionKind::Agent(_))
                    && is_agent_session_ready_for_handoff(s)
            });
            let Some(chosen) = ready.or_else(|| agents.next()) else {
                return fail(format!(
                    "No active agent session in worktree `{worktree_id}`. Start Claude, Codex, or Gemini in Mini-Herdr first; review comments were kept."
                ));
            };
            chosen
        };

        let session_id = target.binding.session_id.clone();
        if let Err(reason) = validate_agent_session_for_handoff(target) {
            return fail(reason);
        }

        let Some(herdr) = &self.herdr else {
            return fail(
                "Herdr agent service is unavailable; review comments were kept.".to_owned(),
            );
        };

        let sanitized_prompt = sanitize_handoff_text(&prompt);
        if let Err(err) = herdr.send(HerdrCommand::SendInput {
            session_id: session_id.clone(),
            text: sanitized_prompt,
            wait_ms: None,
        }) {
            return fail(format!(
                "Failed to deliver review comments to agent `{}`: {err}. Review comments were kept.",
                session_id.as_str()
            ));
        }

        BatchReviewHandoffOutcome::Delivered {
            project_id,
            worktree_id,
            session_id,
            comment_count,
        }
    }

    fn respond_blocked_in_mini_herdr(
        &mut self,
        project_id: ProjectId,
        worktree_id: WorktreeId,
        session_id: SessionId,
        decision: BlockedDecision,
    ) -> Result<MiniHerdrDispatchOutcome, WorktreeUiError> {
        self.validate_registered_worktree(&project_id, &worktree_id)?;
        if let Some(herdr) = &self.herdr {
            drop(herdr.send(HerdrCommand::SendInput {
                session_id: session_id.clone(),
                text: decision.wire_input().to_owned(),
                wait_ms: None,
            }));
        }
        let next_lifecycle = match decision {
            BlockedDecision::Approve => SessionLifecycle::Working,
            BlockedDecision::Deny => SessionLifecycle::Idle,
        };
        if let Some(list) = self
            .sessions
            .get_mut(&(project_id.clone(), worktree_id.clone()))
            && let Some(snap) = list.iter_mut().find(|s| s.binding.session_id == session_id)
        {
            snap.lifecycle = next_lifecycle.clone();
        }
        let blocked_snapshot = self.build_blocked_queue_snapshot();
        Ok(MiniHerdrDispatchOutcome::BlockedResolved {
            project_id,
            worktree_id,
            session_id,
            decision,
            next_lifecycle,
            blocked_snapshot,
        })
    }

    /// Delivers a confirmed Crash/Debug-to-Agent handoff (`KOVA-106`) strictly to the active
    /// `(ProjectId, WorktreeId)` live `Agent` session via Herdr without `force`.
    ///
    /// # Errors
    /// Returns [`AgentHandoffError`] on missing active worktree, cross-project attempt,
    /// wrong-worktree context, missing/shell-only/blocked agent, or Herdr delivery failure.
    pub fn dispatch_agent_handoff(
        &self,
        command: &kova_ui::AgentHandoffCommand,
    ) -> Result<AgentHandoffDelivery, AgentHandoffError> {
        let target = resolve_active_worktree_agent(
            self.contexts.active.as_ref(),
            &self.sessions,
            &command.payload,
        )?;
        let (redacted_prompt, _) = kova_ui::redact_handoff_text(&command.payload.formatted_prompt);
        let Some(herdr) = &self.herdr else {
            return Err(AgentHandoffError::HerdrDeliveryFailed {
                reason: "Herdr host service is not connected".to_owned(),
            });
        };
        herdr
            .send(HerdrCommand::SendInput {
                session_id: target.binding.session_id.clone(),
                text: redacted_prompt.clone(),
                wait_ms: None,
            })
            .map_err(|err| {
                let (clean_reason, _) = kova_ui::redact_handoff_text(&err.to_string());
                AgentHandoffError::HerdrDeliveryFailed {
                    reason: clean_reason,
                }
            })?;
        Ok(AgentHandoffDelivery {
            project_id: command.payload.project_id.clone(),
            worktree_id: command.payload.worktree_id.clone(),
            session_id: target.binding.session_id,
            mode: command.payload.mode,
            sent_prompt: redacted_prompt,
        })
    }

    fn validate_registered_worktree(
        &self,
        project_id: &ProjectId,
        worktree_id: &WorktreeId,
    ) -> Result<(), WorktreeUiError> {
        drop(self.resolve_worktree_roots(project_id, worktree_id)?);
        Ok(())
    }

    fn resolve_worktree_roots(
        &self,
        project_id: &ProjectId,
        worktree_id: &WorktreeId,
    ) -> Result<(PathBuf, PathBuf), WorktreeUiError> {
        let project = self.contexts.projects.get(project_id).ok_or_else(|| {
            ProjectError::InvalidWorkspaceContext {
                message: format!("project `{project_id}` is not registered"),
            }
        })?;
        let worktree = project.worktrees.get(worktree_id).ok_or_else(|| {
            ProjectError::InvalidWorkspaceContext {
                message: format!(
                    "worktree `{worktree_id}` is not registered in project `{project_id}`"
                ),
            }
        })?;
        Ok((project.root.clone(), worktree.root.clone()))
    }
}

fn launch_item_to_session_kind(item: MiniHerdrLaunchItem) -> SessionKind {
    match item {
        MiniHerdrLaunchItem::Shell => SessionKind::Shell,
        MiniHerdrLaunchItem::Claude => SessionKind::Agent(AgentProviderSpec {
            provider: AgentProviderKind::Claude,
            template: Some("claude".to_owned()),
            argv: vec!["claude".to_owned()],
            initial_task: None,
            verified_template: false,
        }),
        MiniHerdrLaunchItem::Codex => SessionKind::Agent(AgentProviderSpec {
            provider: AgentProviderKind::Codex,
            template: Some("codex".to_owned()),
            argv: vec!["codex".to_owned(), "--no-daemon".to_owned()],
            initial_task: None,
            verified_template: false,
        }),
        MiniHerdrLaunchItem::Gemini => SessionKind::Agent(AgentProviderSpec {
            provider: AgentProviderKind::Gemini,
            template: Some("gemini".to_owned()),
            argv: vec!["gemini".to_owned()],
            initial_task: None,
            verified_template: false,
        }),
    }
}

fn summarize_sessions(sessions: &[SessionSnapshot]) -> (&'static str, WorktreeAgentStatus, bool) {
    let mut glyph = "⌘";
    let mut status = WorktreeAgentStatus::Idle;
    let mut has_running = false;

    for snap in sessions {
        if let SessionKind::Agent(spec) = &snap.binding.kind {
            glyph = match spec.provider {
                AgentProviderKind::Claude => "◈",
                AgentProviderKind::Codex => "◇",
                AgentProviderKind::Gemini => "✦",
                AgentProviderKind::Custom(_) => "◆",
            };
        }

        let candidate = if snap.availability == SessionAvailability::Live {
            match &snap.lifecycle {
                SessionLifecycle::Blocked { .. } => WorktreeAgentStatus::Blocked,
                SessionLifecycle::Error { .. } => WorktreeAgentStatus::Error,
                SessionLifecycle::Working => {
                    has_running = true;
                    WorktreeAgentStatus::Working
                }
                SessionLifecycle::Done => WorktreeAgentStatus::Ready,
                SessionLifecycle::Idle | SessionLifecycle::Unknown | SessionLifecycle::Finished => {
                    WorktreeAgentStatus::Idle
                }
            }
        } else {
            WorktreeAgentStatus::Unavailable
        };

        if status_priority(candidate) > status_priority(status) {
            status = candidate;
        }
    }

    (glyph, status, has_running)
}

const fn status_priority(status: WorktreeAgentStatus) -> u8 {
    match status {
        WorktreeAgentStatus::Idle => 0,
        WorktreeAgentStatus::Unavailable => 1,
        WorktreeAgentStatus::Ready => 2,
        WorktreeAgentStatus::Working => 3,
        WorktreeAgentStatus::Error => 4,
        WorktreeAgentStatus::Blocked => 5,
    }
}

/// Computes a sanitized sibling directory for a newly created task worktree outside the main
/// checkout's working tree.
#[must_use]
pub fn default_task_worktree_path(project_root: &Path, branch: &str) -> PathBuf {
    let project_name = project_display_name(project_root);
    let safe_branch: String = branch
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let parent = project_root.parent().unwrap_or(project_root);
    parent
        .join(".kova-worktrees")
        .join(project_name)
        .join(safe_branch)
}

fn run_git_local_merge(main_root: &Path, branch: &str) -> Result<(), WorktreeUiError> {
    let env = ChildProcessEnvironment::from_process(&BTreeMap::new()).map_err(|err| {
        WorktreeUiError::FinishFailed {
            message: redact_sensitive_text(&format!("failed to sanitize process env: {err}")),
        }
    })?;
    let mut cmd = Command::new("git");
    cmd.current_dir(main_root)
        .arg("merge")
        .arg("--no-edit")
        .arg(branch)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.env_clear().envs(env.variables());

    let output = cmd.output().map_err(|err| WorktreeUiError::FinishFailed {
        message: redact_sensitive_text(&format!("failed to launch git merge: {err}")),
    })?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(WorktreeUiError::FinishFailed {
            message: redact_sensitive_text(&format!("git merge failed: {}", stderr.trim())),
        })
    }
}

const fn is_agent_session_ready_for_handoff(session: &SessionSnapshot) -> bool {
    matches!(session.availability, SessionAvailability::Live)
        && matches!(
            session.lifecycle,
            SessionLifecycle::Idle
                | SessionLifecycle::Working
                | SessionLifecycle::Done
                | SessionLifecycle::Unknown
        )
}

fn validate_agent_session_for_handoff(session: &SessionSnapshot) -> Result<(), String> {
    let id = session.binding.session_id.as_str();
    match session.availability {
        SessionAvailability::Live => {}
        SessionAvailability::TerminalMissing => {
            return Err(format!(
                "Agent session `{id}` is missing in Herdr Core; review comments were kept."
            ));
        }
        SessionAvailability::MachineUnavailable => {
            return Err(format!(
                "Agent session `{id}` host machine is unavailable; review comments were kept."
            ));
        }
        SessionAvailability::Stale => {
            return Err(format!(
                "Agent session `{id}` is stale/disconnected from Herdr Core; review comments were kept."
            ));
        }
    }
    match &session.lifecycle {
        SessionLifecycle::Idle
        | SessionLifecycle::Working
        | SessionLifecycle::Done
        | SessionLifecycle::Unknown => Ok(()),
        SessionLifecycle::Finished => Err(format!(
            "Agent session `{id}` has finished. Start a new agent session; review comments were kept."
        )),
        SessionLifecycle::Blocked { .. } => Err(format!(
            "Agent session `{id}` is blocked awaiting human approval. Resolve the blocked prompt first; review comments were kept."
        )),
        SessionLifecycle::Error { message } => {
            let detail = message
                .as_deref()
                .map_or_else(String::new, |m| format!(" ({m})"));
            Err(format!(
                "Agent session `{id}` is in an error state{detail}; review comments were kept."
            ))
        }
    }
}
