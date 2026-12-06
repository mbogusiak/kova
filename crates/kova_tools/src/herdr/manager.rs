//! Stateful per-worktree Herdr session manager (headless).
//!
//! Tracks Kova-owned `Agent` and `Shell` sessions keyed by `(ProjectId, WorktreeId)`, preserves
//! output buffers and unsent drafts across worktree switches, enforces ownership and `cwd`
//! boundaries before every operation, and never registers Run/Test/Debug processes.

use std::collections::BTreeMap;
use std::sync::Arc;

use kova_core::{ActiveWorkspaceContext, ProjectId, WorktreeId};

use super::adapter::HerdrAdapter;
use super::model::{
    CoreAvailability, CoreIdentity, HerdrError, KillConfirmation, OutputBuffer, PendingInputDraft,
    QualifiedTerminalRef, SendOutcome, SessionAvailability, SessionBinding, SessionId,
    SessionLifecycle, SessionRecord, SessionSnapshot, StartSessionRequest, StopOutcome,
};
use super::policy::{
    EnvIsolationPolicy, qualify_summary_address, validate_binding_ownership,
    validate_kill_confirmation, validate_start_policy,
};
use super::protocol::{
    CoreEventEnvelope, EventsSubscribeParams, TerminalInterruptParams, TerminalKeysParams,
    TerminalKillParams, TerminalListParams, TerminalReadParams, TerminalRunParams,
    TerminalSendParams, TerminalSummary, TerminalWaitParams, TerminalWaitResult,
};
use super::transport::HerdrTransport;

/// Discovery-hint label key for Kova's `ProjectId` (never an authorization boundary).
pub const LABEL_PROJECT_ID: &str = "kova.project_id";
/// Discovery-hint label key for Kova's `WorktreeId` (never an authorization boundary).
pub const LABEL_WORKTREE_ID: &str = "kova.worktree_id";
/// Discovery-hint label key for Kova's session kind (`shell` or `agent`).
pub const LABEL_SESSION_KIND: &str = "kova.session_kind";

/// Headless registry and lifecycle coordinator for Kova-owned Herdr sessions.
#[derive(Debug)]
pub struct HerdrSessionManager<T: HerdrTransport> {
    adapter: HerdrAdapter<T>,
    env_policy: EnvIsolationPolicy,
    availability: CoreAvailability,
    active_workspace: Option<ActiveWorkspaceContext>,
    sessions: BTreeMap<SessionId, SessionRecord>,
    next_session_seq: u64,
    last_event_seq: Option<u64>,
    last_inventory_snapshot: Vec<TerminalSummary>,
}

impl<T: HerdrTransport> HerdrSessionManager<T> {
    /// Creates a new manager starting in an explicit `Unavailable` state until [`Self::handshake`]
    /// succeeds.
    #[must_use]
    pub fn new(transport: Arc<T>, env_policy: EnvIsolationPolicy) -> Self {
        Self {
            adapter: HerdrAdapter::new(transport),
            env_policy,
            availability: CoreAvailability::Unavailable {
                reason: "Herdr Core handshake has not been completed".to_owned(),
                stale_snapshot: false,
            },
            active_workspace: None,
            sessions: BTreeMap::new(),
            next_session_seq: 1,
            last_event_seq: None,
            last_inventory_snapshot: Vec::new(),
        }
    }

    /// Creates a manager with a custom expected Core protocol generation.
    #[must_use]
    pub fn with_expected_generation(
        transport: Arc<T>,
        env_policy: EnvIsolationPolicy,
        expected_generation: u32,
    ) -> Self {
        Self {
            adapter: HerdrAdapter::with_expected_generation(transport, expected_generation),
            env_policy,
            availability: CoreAvailability::Unavailable {
                reason: "Herdr Core handshake has not been completed".to_owned(),
                stale_snapshot: false,
            },
            active_workspace: None,
            sessions: BTreeMap::new(),
            next_session_seq: 1,
            last_event_seq: None,
            last_inventory_snapshot: Vec::new(),
        }
    }

    /// Returns the underlying stateless protocol adapter.
    #[must_use]
    pub const fn adapter(&self) -> &HerdrAdapter<T> {
        &self.adapter
    }

    /// Returns the current Herdr Core boundary availability state.
    #[must_use]
    pub const fn availability(&self) -> &CoreAvailability {
        &self.availability
    }

    /// Returns the currently active workspace context, if set.
    #[must_use]
    pub const fn active_workspace(&self) -> Option<&ActiveWorkspaceContext> {
        self.active_workspace.as_ref()
    }

    /// Switches the active `(ProjectId, WorktreeId)` context.
    ///
    /// Existing sessions, output buffers, lifecycle states, and preserved drafts for all
    /// worktrees remain intact across switches.
    pub fn switch_worktree(&mut self, context: ActiveWorkspaceContext) {
        self.active_workspace = Some(context);
    }

    /// Returns a read-only view of a Kova-owned session record.
    #[must_use]
    pub fn session(&self, session_id: &SessionId) -> Option<&SessionRecord> {
        self.sessions.get(session_id)
    }

    /// Returns snapshots of all Kova-owned sessions belonging to `(project_id, worktree_id)`.
    #[must_use]
    pub fn list_worktree_sessions(
        &self,
        project_id: &ProjectId,
        worktree_id: &WorktreeId,
    ) -> Vec<SessionSnapshot> {
        self.sessions
            .values()
            .filter(|record| {
                &record.binding.project_id == project_id
                    && &record.binding.worktree_id == worktree_id
            })
            .map(SessionRecord::snapshot)
            .collect()
    }

    /// Returns the last observed raw Core terminal inventory snapshot (possibly stale when Core is
    /// unavailable).
    #[must_use]
    pub fn last_inventory_snapshot(&self) -> &[TerminalSummary] {
        &self.last_inventory_snapshot
    }

    /// Runs `hello` + `rpc.discover` and updates [`Self::availability`].
    ///
    /// On transport loss, existing session snapshots are retained as stale without discarding
    /// output buffers or pending drafts.
    pub async fn handshake(&mut self) -> CoreAvailability {
        let next = self.adapter.handshake().await;
        match next {
            CoreAvailability::Ready { .. } => {
                self.availability = next.clone();
            }
            CoreAvailability::Unavailable { reason, .. } => {
                self.mark_core_unavailable(reason);
            }
            CoreAvailability::Incompatible { .. } => {
                self.availability = next.clone();
                for record in self.sessions.values_mut() {
                    record.availability = SessionAvailability::Stale;
                }
            }
        }
        self.availability.clone()
    }

    /// Refreshes the shared Core terminal inventory via `terminal.list`.
    ///
    /// - An empty list returned by a healthy Core is `Ok(vec![])`, distinct from `CoreUnavailable`.
    /// - Unowned terminals from `terminal.list` are **never** registered as Kova sessions.
    /// - On transport loss, the previous inventory snapshot is kept as stale and
    ///   [`CoreAvailability::Unavailable`] is set with `stale_snapshot: true`.
    ///
    /// # Errors
    /// Returns [`HerdrError::CoreUnavailable`] or protocol errors when Core cannot be queried.
    pub async fn refresh_inventory(
        &mut self,
        include_finished: bool,
    ) -> Result<Vec<TerminalSummary>, HerdrError> {
        let active_core = self.require_ready_core()?;
        let params = TerminalListParams {
            labels: BTreeMap::new(),
            all: include_finished,
        };
        match self.adapter.list(&params).await {
            Ok(result) => {
                self.last_inventory_snapshot.clone_from(&result.terminals);
                self.reconcile_inventory(&active_core, &result.terminals);
                Ok(result.terminals)
            }
            Err(error) => {
                if matches!(error, HerdrError::CoreUnavailable { .. }) {
                    self.mark_core_unavailable(error.to_string());
                }
                Err(error)
            }
        }
    }

    /// Starts a new Kova-owned `Shell` or verified `Agent` session bound to
    /// `(request.project_id, request.worktree_id)`.
    ///
    /// Never falls back to a local shell or `PtySession` when Herdr Core or the agent provider is
    /// unavailable/blocked, and never auto-retries `terminal.run`.
    ///
    /// # Errors
    /// Returns policy, availability, or Core start errors.
    pub async fn start_session(
        &mut self,
        request: StartSessionRequest,
    ) -> Result<SessionSnapshot, HerdrError> {
        let active_core = self.require_ready_core()?;
        let validated = validate_start_policy(&request, &self.env_policy)?;

        let mut labels = BTreeMap::new();
        labels.insert(
            LABEL_PROJECT_ID.to_owned(),
            request.project_id.as_str().to_owned(),
        );
        labels.insert(
            LABEL_WORKTREE_ID.to_owned(),
            request.worktree_id.as_str().to_owned(),
        );
        labels.insert(
            LABEL_SESSION_KIND.to_owned(),
            request.kind.label_value().to_owned(),
        );

        let params = TerminalRunParams {
            argv: validated.argv,
            cwd: validated.canonical_cwd.clone(),
            env: validated.env,
            name: request.name.clone(),
            labels,
            template: validated.template,
            initial_task: validated.initial_task,
        };

        let result = match self.adapter.start(&params).await {
            Ok(result) => result,
            Err(error) => {
                if matches!(error, HerdrError::CoreUnavailable { .. }) {
                    self.mark_core_unavailable(error.to_string());
                }
                return Err(error);
            }
        };

        let session_id = self.allocate_session_id();
        let first_message_unconfirmed = result
            .first_message
            .as_ref()
            .is_some_and(|report| !report.sent);
        let binding = SessionBinding {
            session_id: session_id.clone(),
            project_id: request.project_id,
            worktree_id: request.worktree_id,
            worktree_root: validated.canonical_worktree_root,
            expected_cwd: validated.canonical_cwd,
            kind: request.kind,
            terminal: QualifiedTerminalRef {
                core: active_core,
                address: result.address,
            },
            name: result.name.or(request.name),
            spawn_pending: result.spawn_pending,
            first_message_unconfirmed,
        };

        let record = SessionRecord {
            binding,
            lifecycle: SessionLifecycle::Unknown,
            availability: SessionAvailability::Live,
            output: OutputBuffer::default(),
            pending_draft: None,
        };
        let snapshot = record.snapshot();
        self.sessions.insert(session_id, record);
        Ok(snapshot)
    }

    /// Explicit idempotency-aware inspection for a session whose `terminal.run` returned
    /// `spawn_pending`.
    ///
    /// Inspects the existing terminal via `terminal.get` instead of launching a duplicate
    /// `terminal.run`.
    ///
    /// # Errors
    /// Returns [`HerdrError::OwnershipDenied`] or Core/transport errors.
    pub async fn inspect_spawn_pending(
        &mut self,
        session_id: &SessionId,
    ) -> Result<SessionSnapshot, HerdrError> {
        let active_core = self.require_ready_core()?;
        let (target, binding) = self.owned_target_and_binding(session_id, &active_core)?;
        match self.adapter.get(&target).await {
            Ok(result) => {
                validate_binding_ownership(&binding, &active_core, Some(&result.terminal))?;
                let record = self.sessions.get_mut(session_id).ok_or_else(|| {
                    HerdrError::OwnershipDenied {
                        reason: format!("unknown session `{session_id}`"),
                    }
                })?;
                record.binding.spawn_pending = false;
                record.availability = SessionAvailability::Live;
                record.lifecycle = SessionLifecycle::from_osc_report(
                    result.terminal.status.as_ref(),
                    result.terminal.finished,
                );
                Ok(record.snapshot())
            }
            Err(error) => {
                self.apply_session_error(session_id, &error);
                Err(error)
            }
        }
    }

    /// Reads incremental output from a Kova-owned session and appends it to its retained
    /// [`OutputBuffer`].
    ///
    /// Preserves cached output on `not_found`, `machine_unknown`, or `CoreUnavailable`.
    ///
    /// # Errors
    /// Returns ownership, `cwd`, availability, or Core errors.
    pub async fn read_output(
        &mut self,
        session_id: &SessionId,
        max_bytes: Option<usize>,
    ) -> Result<String, HerdrError> {
        let active_core = self.require_ready_core()?;
        let (target, since_seq) = {
            let record =
                self.sessions
                    .get(session_id)
                    .ok_or_else(|| HerdrError::OwnershipDenied {
                        reason: format!("unknown session `{session_id}`"),
                    })?;
            validate_binding_ownership(&record.binding, &active_core, None)?;
            let since = (record.output.last_seq() > 0).then_some(record.output.last_seq());
            (record.binding.terminal.qualified_address(), since)
        };

        let params = TerminalReadParams {
            target,
            since_seq,
            max_bytes,
        };
        match self.adapter.read(&params).await {
            Ok(result) => {
                let record = self.sessions.get_mut(session_id).ok_or_else(|| {
                    HerdrError::OwnershipDenied {
                        reason: format!("unknown session `{session_id}`"),
                    }
                })?;
                record.output.append(&result.output, result.next_seq);
                record.availability = SessionAvailability::Live;
                if result.finished {
                    record.lifecycle = SessionLifecycle::Finished;
                }
                Ok(record.output.as_str().to_owned())
            }
            Err(error) => {
                self.apply_session_error(session_id, &error);
                Err(error)
            }
        }
    }

    /// Sends text input to a Kova-owned session without ever using `force: true` and without
    /// losing unsent user input on failure, cancellation, unavailability, or `blocked`.
    ///
    /// Before sending, validates ownership and the terminal's live `cwd` against the canonical
    /// worktree root.
    pub async fn send_input(
        &mut self,
        session_id: &SessionId,
        text: String,
        wait_ms: Option<u64>,
    ) -> SendOutcome {
        let target = match self.verify_send_preconditions(session_id, &text).await {
            Ok(target) => target,
            Err(outcome) => return outcome,
        };

        let params = TerminalSendParams {
            target: target.clone(),
            text: text.clone(),
            wait_ms,
            expected_status: None,
        };
        match self.adapter.send(&params).await {
            Ok(result) => {
                if let Some(record) = self.sessions.get_mut(session_id) {
                    if let Some(status) = result.status.as_ref() {
                        record.lifecycle = SessionLifecycle::from_osc_report(Some(status), false);
                    }
                    record.availability = SessionAvailability::Live;
                }
                if result.timed_out || !result.delivered {
                    self.preserve_draft(
                        session_id,
                        text,
                        "send check-in timed out; delivery pending".to_owned(),
                    );
                    return SendOutcome::PendingCheckIn {
                        draft_preserved: true,
                    };
                }
                if let Some(record) = self.sessions.get_mut(session_id) {
                    record.pending_draft = None;
                }
                SendOutcome::Delivered
            }
            Err(HerdrError::BlockedForHuman { kind, summary }) => {
                if let Some(record) = self.sessions.get_mut(session_id) {
                    record.lifecycle = SessionLifecycle::Blocked {
                        kind: kind.clone(),
                        summary: summary.clone(),
                    };
                }
                self.preserve_draft(
                    session_id,
                    text,
                    "session is blocked waiting for human intervention".to_owned(),
                );
                SendOutcome::BlockedForHuman {
                    kind,
                    summary,
                    draft_preserved: true,
                }
            }
            Err(HerdrError::StatusMismatch { reason }) => {
                // Refresh observed status without auto-resending, preserving the draft.
                if let Ok(refreshed) = self.adapter.get(&target).await
                    && let Some(record) = self.sessions.get_mut(session_id)
                {
                    record.lifecycle = SessionLifecycle::from_osc_report(
                        refreshed.terminal.status.as_ref(),
                        refreshed.terminal.finished,
                    );
                }
                let error = HerdrError::StatusMismatch { reason };
                self.preserve_draft(session_id, text, error.to_string());
                SendOutcome::Rejected {
                    reason: error,
                    draft_preserved: true,
                }
            }
            Err(error) => {
                self.apply_session_error(session_id, &error);
                self.preserve_draft(session_id, text, error.to_string());
                SendOutcome::Rejected {
                    reason: error,
                    draft_preserved: true,
                }
            }
        }
    }

    async fn verify_send_preconditions(
        &mut self,
        session_id: &SessionId,
        text: &str,
    ) -> Result<String, SendOutcome> {
        let active_core = match self.require_ready_core() {
            Ok(core) => core,
            Err(error) => {
                self.preserve_draft(session_id, text.to_owned(), error.to_string());
                return Err(SendOutcome::Rejected {
                    reason: error,
                    draft_preserved: self.sessions.contains_key(session_id),
                });
            }
        };

        let (target, binding, current_lifecycle) = {
            let Some(record) = self.sessions.get(session_id) else {
                return Err(SendOutcome::Rejected {
                    reason: HerdrError::OwnershipDenied {
                        reason: format!("unknown session `{session_id}`"),
                    },
                    draft_preserved: false,
                });
            };
            (
                record.binding.terminal.qualified_address(),
                record.binding.clone(),
                record.lifecycle.clone(),
            )
        };

        if let SessionLifecycle::Blocked { kind, summary } = current_lifecycle {
            self.preserve_draft(
                session_id,
                text.to_owned(),
                "session is blocked waiting for human intervention".to_owned(),
            );
            return Err(SendOutcome::BlockedForHuman {
                kind,
                summary,
                draft_preserved: true,
            });
        }

        match self.adapter.get(&target).await {
            Ok(get_result) => {
                if let Err(error) =
                    validate_binding_ownership(&binding, &active_core, Some(&get_result.terminal))
                {
                    self.preserve_draft(session_id, text.to_owned(), error.to_string());
                    return Err(SendOutcome::Rejected {
                        reason: error,
                        draft_preserved: true,
                    });
                }
                let live_lifecycle = SessionLifecycle::from_osc_report(
                    get_result.terminal.status.as_ref(),
                    get_result.terminal.finished,
                );
                if let Some(record) = self.sessions.get_mut(session_id) {
                    record.lifecycle = live_lifecycle.clone();
                    record.availability = SessionAvailability::Live;
                }
                if let SessionLifecycle::Blocked { kind, summary } = live_lifecycle {
                    self.preserve_draft(
                        session_id,
                        text.to_owned(),
                        "session is blocked waiting for human intervention".to_owned(),
                    );
                    return Err(SendOutcome::BlockedForHuman {
                        kind,
                        summary,
                        draft_preserved: true,
                    });
                }
                if matches!(live_lifecycle, SessionLifecycle::Finished) {
                    let error = HerdrError::TerminalFinished { address: target };
                    self.preserve_draft(session_id, text.to_owned(), error.to_string());
                    return Err(SendOutcome::Rejected {
                        reason: error,
                        draft_preserved: true,
                    });
                }
                Ok(target)
            }
            Err(error) => {
                self.apply_session_error(session_id, &error);
                self.preserve_draft(session_id, text.to_owned(), error.to_string());
                Err(SendOutcome::Rejected {
                    reason: error,
                    draft_preserved: true,
                })
            }
        }
    }

    /// Sends explicit key sequences to a Kova-owned session without auto-replay.
    ///
    /// Refuses while `Blocked` so automated Y/N keystrokes cannot bypass human review.
    ///
    /// # Errors
    /// Returns ownership, blocked, or Core errors.
    pub async fn send_keys(
        &mut self,
        session_id: &SessionId,
        keys: Vec<String>,
    ) -> Result<(), HerdrError> {
        let active_core = self.require_ready_core()?;
        let (target, binding) = self.owned_target_and_binding(session_id, &active_core)?;
        if let Some(record) = self.sessions.get(session_id)
            && let SessionLifecycle::Blocked { kind, summary } = &record.lifecycle
        {
            return Err(HerdrError::BlockedForHuman {
                kind: kind.clone(),
                summary: summary.clone(),
            });
        }
        let get_result = match self.adapter.get(&target).await {
            Ok(result) => result,
            Err(error) => {
                self.apply_session_error(session_id, &error);
                return Err(error);
            }
        };
        validate_binding_ownership(&binding, &active_core, Some(&get_result.terminal))?;
        let live_lifecycle = SessionLifecycle::from_osc_report(
            get_result.terminal.status.as_ref(),
            get_result.terminal.finished,
        );
        if let SessionLifecycle::Blocked { kind, summary } = live_lifecycle {
            if let Some(record) = self.sessions.get_mut(session_id) {
                record.lifecycle = SessionLifecycle::Blocked {
                    kind: kind.clone(),
                    summary: summary.clone(),
                };
            }
            return Err(HerdrError::BlockedForHuman { kind, summary });
        }

        let params = TerminalKeysParams { target, keys };
        match self.adapter.keys(&params).await {
            Ok(_) => Ok(()),
            Err(error) => {
                self.apply_session_error(session_id, &error);
                Err(error)
            }
        }
    }

    /// Performs a non-blocking check-in wait via `terminal.wait`.
    ///
    /// A timeout returns `ended: false` (`Pending`), never interpreted as `Done`.
    ///
    /// # Errors
    /// Returns ownership or Core errors.
    pub async fn wait_session(
        &mut self,
        session_id: &SessionId,
        timeout_ms: Option<u64>,
    ) -> Result<TerminalWaitResult, HerdrError> {
        let active_core = self.require_ready_core()?;
        let (target, _) = self.owned_target_and_binding(session_id, &active_core)?;
        let params = TerminalWaitParams { target, timeout_ms };
        match self.adapter.wait(&params).await {
            Ok(result) => {
                if let Some(record) = self.sessions.get_mut(session_id) {
                    record.lifecycle =
                        SessionLifecycle::from_osc_report(result.status.as_ref(), result.ended);
                    record.availability = SessionAvailability::Live;
                }
                Ok(result)
            }
            Err(error) => {
                self.apply_session_error(session_id, &error);
                Err(error)
            }
        }
    }

    /// Polls `events.subscribe` and applies status/output/finish transitions to existing Kova
    /// bindings.
    ///
    /// On a `Missed` event gap, resnapshots existing bindings via `terminal.list` without ever
    /// creating new sessions.
    ///
    /// # Errors
    /// Returns [`HerdrError`] on transport loss or protocol failure.
    pub async fn poll_events(&mut self) -> Result<Vec<SessionId>, HerdrError> {
        let active_core = self.require_ready_core()?;
        let params = EventsSubscribeParams {
            target: None,
            since_seq: self.last_event_seq,
        };
        let result = match self.adapter.subscribe_events(&params).await {
            Ok(result) => result,
            Err(error) => {
                if matches!(error, HerdrError::CoreUnavailable { .. }) {
                    self.mark_core_unavailable(error.to_string());
                }
                return Err(error);
            }
        };

        self.last_event_seq = Some(result.next_seq);
        let mut updated = Vec::new();
        let mut needs_resnapshot = false;

        for event in result.events {
            match event {
                CoreEventEnvelope::Snapshot { terminals } => {
                    self.last_inventory_snapshot.clone_from(&terminals);
                    let changed = self.reconcile_inventory(&active_core, &terminals);
                    for id in changed {
                        if !updated.contains(&id) {
                            updated.push(id);
                        }
                    }
                }
                CoreEventEnvelope::StatusChanged { target, status } => {
                    if let Some(id) = self.find_owned_session_by_target(&active_core, &target) {
                        if let Some(record) = self.sessions.get_mut(&id) {
                            record.lifecycle =
                                SessionLifecycle::from_osc_report(status.as_ref(), false);
                            record.availability = SessionAvailability::Live;
                        }
                        if !updated.contains(&id) {
                            updated.push(id);
                        }
                    }
                }
                CoreEventEnvelope::Output { target, chunk, seq } => {
                    if let Some(id) = self.find_owned_session_by_target(&active_core, &target) {
                        if let Some(record) = self.sessions.get_mut(&id) {
                            record.output.append(&chunk, seq);
                            record.availability = SessionAvailability::Live;
                        }
                        if !updated.contains(&id) {
                            updated.push(id);
                        }
                    }
                }
                CoreEventEnvelope::Finished { target, .. } => {
                    if let Some(id) = self.find_owned_session_by_target(&active_core, &target) {
                        if let Some(record) = self.sessions.get_mut(&id) {
                            record.lifecycle = SessionLifecycle::Finished;
                        }
                        if !updated.contains(&id) {
                            updated.push(id);
                        }
                    }
                }
                CoreEventEnvelope::Heartbeat => {}
                CoreEventEnvelope::Missed { .. } => {
                    needs_resnapshot = true;
                }
            }
        }

        if needs_resnapshot {
            let terminals = self.refresh_inventory(true).await?;
            for id in self.reconcile_inventory(&active_core, &terminals) {
                if !updated.contains(&id) {
                    updated.push(id);
                }
            }
        }

        Ok(updated)
    }

    /// Requests a non-escalating stop via `terminal.interrupt` (Esc or Ctrl+C).
    ///
    /// Never escalates automatically to `terminal.kill`, and retains the binding on transport
    /// failure (`StopOutcome::StopUnconfirmed`).
    ///
    /// # Errors
    /// Returns ownership or `cwd` validation errors before dispatching to Core.
    pub async fn stop_interrupt(
        &mut self,
        session_id: &SessionId,
        timeout_ms: Option<u64>,
    ) -> Result<StopOutcome, HerdrError> {
        let active_core = match self.require_ready_core() {
            Ok(core) => core,
            Err(error) => {
                return Ok(StopOutcome::StopUnconfirmed {
                    reason: error.to_string(),
                });
            }
        };
        let (target, binding) = self.owned_target_and_binding(session_id, &active_core)?;

        match self.adapter.get(&target).await {
            Ok(get_result) => {
                validate_binding_ownership(&binding, &active_core, Some(&get_result.terminal))?;
                if get_result.terminal.finished {
                    if let Some(record) = self.sessions.get_mut(session_id) {
                        record.lifecycle = SessionLifecycle::Finished;
                    }
                    return Ok(StopOutcome::AlreadyFinished);
                }
            }
            Err(HerdrError::TerminalFinished { .. }) => {
                if let Some(record) = self.sessions.get_mut(session_id) {
                    record.lifecycle = SessionLifecycle::Finished;
                }
                return Ok(StopOutcome::AlreadyFinished);
            }
            Err(error @ HerdrError::CoreUnavailable { .. }) => {
                self.apply_session_error(session_id, &error);
                return Ok(StopOutcome::StopUnconfirmed {
                    reason: error.to_string(),
                });
            }
            Err(error) => {
                self.apply_session_error(session_id, &error);
                return Err(error);
            }
        }

        let params = TerminalInterruptParams { target, timeout_ms };
        match self.adapter.interrupt(&params).await {
            Ok(result) => {
                if let Some(record) = self.sessions.get_mut(session_id)
                    && let Some(status) = result.status.as_ref()
                {
                    record.lifecycle = SessionLifecycle::from_osc_report(Some(status), false);
                }
                if result.requested {
                    Ok(StopOutcome::StopRequested)
                } else {
                    Ok(StopOutcome::StopUnconfirmed {
                        reason: "interrupt was not confirmed by Core".to_owned(),
                    })
                }
            }
            Err(HerdrError::TerminalFinished { .. }) => {
                if let Some(record) = self.sessions.get_mut(session_id) {
                    record.lifecycle = SessionLifecycle::Finished;
                }
                Ok(StopOutcome::AlreadyFinished)
            }
            Err(error @ HerdrError::CoreUnavailable { .. }) => {
                self.apply_session_error(session_id, &error);
                Ok(StopOutcome::StopUnconfirmed {
                    reason: error.to_string(),
                })
            }
            Err(error) => {
                self.apply_session_error(session_id, &error);
                Err(error)
            }
        }
    }

    /// Executes destructive `terminal.kill` **only** after verifying ownership, canonical `cwd`,
    /// and an exact [`KillConfirmation`].
    ///
    /// On transport unavailability, returns [`StopOutcome::StopUnconfirmed`] and retains the
    /// binding intact.
    ///
    /// # Errors
    /// Returns ownership, `cwd`, confirmation mismatch, or non-transport Core errors.
    pub async fn stop_kill_confirmed(
        &mut self,
        confirmation: &KillConfirmation,
    ) -> Result<StopOutcome, HerdrError> {
        let active_core = match self.require_ready_core() {
            Ok(core) => core,
            Err(error) => {
                return Ok(StopOutcome::StopUnconfirmed {
                    reason: error.to_string(),
                });
            }
        };
        let (target, binding) =
            self.owned_target_and_binding(&confirmation.session_id, &active_core)?;
        validate_kill_confirmation(&binding, confirmation)?;

        match self.adapter.get(&target).await {
            Ok(get_result) => {
                validate_binding_ownership(&binding, &active_core, Some(&get_result.terminal))?;
                if get_result.terminal.finished {
                    if let Some(record) = self.sessions.get_mut(&confirmation.session_id) {
                        record.lifecycle = SessionLifecycle::Finished;
                    }
                    return Ok(StopOutcome::AlreadyFinished);
                }
            }
            Err(HerdrError::TerminalFinished { .. }) => {
                if let Some(record) = self.sessions.get_mut(&confirmation.session_id) {
                    record.lifecycle = SessionLifecycle::Finished;
                }
                return Ok(StopOutcome::AlreadyFinished);
            }
            Err(error @ HerdrError::CoreUnavailable { .. }) => {
                self.apply_session_error(&confirmation.session_id, &error);
                return Ok(StopOutcome::StopUnconfirmed {
                    reason: error.to_string(),
                });
            }
            Err(error) => {
                self.apply_session_error(&confirmation.session_id, &error);
                return Err(error);
            }
        }

        let params = TerminalKillParams { target };
        match self.adapter.kill(&params).await {
            Ok(result) => {
                if result.killed {
                    if let Some(record) = self.sessions.get_mut(&confirmation.session_id) {
                        record.lifecycle = SessionLifecycle::Finished;
                    }
                    Ok(StopOutcome::StopRequested)
                } else {
                    Ok(StopOutcome::StopUnconfirmed {
                        reason: "Core did not confirm terminal kill".to_owned(),
                    })
                }
            }
            Err(HerdrError::TerminalFinished { .. }) => {
                if let Some(record) = self.sessions.get_mut(&confirmation.session_id) {
                    record.lifecycle = SessionLifecycle::Finished;
                }
                Ok(StopOutcome::AlreadyFinished)
            }
            Err(error @ HerdrError::CoreUnavailable { .. }) => {
                self.apply_session_error(&confirmation.session_id, &error);
                Ok(StopOutcome::StopUnconfirmed {
                    reason: error.to_string(),
                })
            }
            Err(error) => {
                self.apply_session_error(&confirmation.session_id, &error);
                Err(error)
            }
        }
    }

    fn require_ready_core(&self) -> Result<CoreIdentity, HerdrError> {
        match &self.availability {
            CoreAvailability::Ready { core, .. } => Ok(core.clone()),
            CoreAvailability::Unavailable { reason, .. } => Err(HerdrError::CoreUnavailable {
                reason: reason.clone(),
            }),
            CoreAvailability::Incompatible {
                observed_version,
                observed_generation,
                reason,
            } => Err(HerdrError::IncompatibleCore {
                observed_version: observed_version.clone(),
                observed_generation: *observed_generation,
                reason: reason.clone(),
            }),
        }
    }

    fn owned_target_and_binding(
        &self,
        session_id: &SessionId,
        active_core: &CoreIdentity,
    ) -> Result<(String, SessionBinding), HerdrError> {
        let record = self
            .sessions
            .get(session_id)
            .ok_or_else(|| HerdrError::OwnershipDenied {
                reason: format!("unknown session `{session_id}`"),
            })?;
        validate_binding_ownership(&record.binding, active_core, None)?;
        Ok((
            record.binding.terminal.qualified_address(),
            record.binding.clone(),
        ))
    }

    fn allocate_session_id(&mut self) -> SessionId {
        let seq = self.next_session_seq;
        self.next_session_seq = self.next_session_seq.saturating_add(1);
        SessionId::new(format!("herdr-session-{seq}"))
    }

    fn mark_core_unavailable(&mut self, reason: String) {
        let stale_snapshot = !self.sessions.is_empty() || !self.last_inventory_snapshot.is_empty();
        self.availability = CoreAvailability::Unavailable {
            reason,
            stale_snapshot,
        };
        for record in self.sessions.values_mut() {
            record.availability = SessionAvailability::Stale;
        }
    }

    fn apply_session_error(&mut self, session_id: &SessionId, error: &HerdrError) {
        match error {
            HerdrError::CoreUnavailable { reason } => {
                self.mark_core_unavailable(reason.clone());
            }
            HerdrError::TerminalMissing { .. } => {
                if let Some(record) = self.sessions.get_mut(session_id) {
                    record.availability = SessionAvailability::TerminalMissing;
                }
            }
            HerdrError::MachineUnavailable { .. } => {
                if let Some(record) = self.sessions.get_mut(session_id) {
                    record.availability = SessionAvailability::MachineUnavailable;
                }
            }
            HerdrError::TerminalFinished { .. } => {
                if let Some(record) = self.sessions.get_mut(session_id) {
                    record.lifecycle = SessionLifecycle::Finished;
                }
            }
            _ => {}
        }
    }

    fn preserve_draft(&mut self, session_id: &SessionId, text: String, reason: String) {
        if let Some(record) = self.sessions.get_mut(session_id) {
            record.pending_draft = Some(PendingInputDraft {
                text,
                preserved_reason: Some(reason),
            });
        }
    }

    fn find_owned_session_by_target(
        &self,
        active_core: &CoreIdentity,
        target: &str,
    ) -> Option<SessionId> {
        self.sessions.iter().find_map(|(id, record)| {
            if &record.binding.terminal.core != active_core {
                return None;
            }
            let qualified = record.binding.terminal.qualified_address();
            if record.binding.terminal.address == target || qualified == target {
                Some(id.clone())
            } else {
                None
            }
        })
    }

    fn reconcile_inventory(
        &mut self,
        active_core: &CoreIdentity,
        terminals: &[TerminalSummary],
    ) -> Vec<SessionId> {
        let mut updated = Vec::new();
        for (session_id, record) in &mut self.sessions {
            if &record.binding.terminal.core != active_core {
                continue;
            }
            let expected_qualified = record.binding.terminal.qualified_address();
            let matched = terminals.iter().find(|summary| {
                let qualified = qualify_summary_address(summary);
                summary.address == record.binding.terminal.address
                    || summary.address == expected_qualified
                    || qualified == expected_qualified
            });
            if let Some(summary) = matched {
                record.lifecycle =
                    SessionLifecycle::from_osc_report(summary.status.as_ref(), summary.finished);
                record.availability = SessionAvailability::Live;
                record.binding.spawn_pending = false;
                updated.push(session_id.clone());
            } else {
                record.availability = SessionAvailability::TerminalMissing;
                updated.push(session_id.clone());
            }
        }
        updated
    }
}
