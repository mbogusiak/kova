//! Asynchronous host service bridging [`kova_tools::herdr::HerdrSessionManager`] onto Kova's
//! `tokio` runtime (`kova-io`) without touching UI state or Run/Test/Debug child processes
//! (`KOVA-102`).
//!
//! Strict boundary invariants:
//! - All Herdr Core RPC calls run off the UI thread on the supplied `tokio::runtime::Handle`.
//! - Never registers or observes `test_runs`, `debug_sessions`, or `junit::run_launch` processes
//!   as Mini-Herdr sessions.

use std::sync::Arc;

use kova_core::{ActiveWorkspaceContext, ProjectId, WorktreeId};
use kova_tools::herdr::{
    BlockedKind, CoreAvailability, EnvIsolationPolicy, HerdrError, HerdrSessionManager,
    HerdrTransport, KillConfirmation, SendOutcome, SessionId, SessionLifecycle, SessionSnapshot,
    StartSessionRequest, StopOutcome, TerminalSummary,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

/// Commands dispatched asynchronously to [`HerdrHostService`].
#[derive(Debug)]
pub enum HerdrCommand {
    /// Runs `hello` + `rpc.discover` and emits [`HerdrEvent::AvailabilityChanged`].
    Handshake,
    /// Switches the active `(ProjectId, WorktreeId)` context without discarding output or drafts.
    SwitchWorktree(ActiveWorkspaceContext),
    /// Lists Kova-owned sessions for `(project_id, worktree_id)`.
    ListSessions {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
    },
    /// Refreshes Core's shared terminal inventory via `terminal.list`.
    RefreshInventory {
        /// Whether to include finished terminals.
        include_finished: bool,
    },
    /// Starts a new Kova-owned `Shell` or verified `Agent` session.
    StartSession(StartSessionRequest),
    /// Explicitly inspects a `spawn_pending` session via `terminal.get` (no duplicate `run`).
    InspectSpawnPending {
        /// Target session identifier.
        session_id: SessionId,
    },
    /// Reads incremental output for a Kova-owned session.
    ReadOutput {
        /// Target session identifier.
        session_id: SessionId,
        /// Optional maximum bytes to read.
        max_bytes: Option<usize>,
    },
    /// Sends input text without `force` and preserves unsent drafts on block/error.
    SendInput {
        /// Target session identifier.
        session_id: SessionId,
        /// User input text.
        text: String,
        /// Optional wait check-in timeout in milliseconds.
        wait_ms: Option<u64>,
    },
    /// Polls `events.subscribe` and emits updates / blocked prompts.
    PollEvents,
    /// Requests a non-escalating stop via `terminal.interrupt`.
    StopInterrupt {
        /// Target session identifier.
        session_id: SessionId,
        /// Optional observation timeout in milliseconds.
        timeout_ms: Option<u64>,
    },
    /// Executes `terminal.kill` after explicit user confirmation.
    StopKillConfirmed(KillConfirmation),
    /// Gracefully stops the background host task.
    Shutdown,
}

/// Events emitted by [`HerdrHostService`] back to headless subscribers or future UI hosts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HerdrEvent {
    /// Core availability changed after handshake or transport failure.
    AvailabilityChanged(CoreAvailability),
    /// Active workspace context changed.
    ActiveWorktreeChanged(ActiveWorkspaceContext),
    /// Kova-owned sessions for one `(ProjectId, WorktreeId)`.
    SessionsUpdated {
        /// Owning project identity.
        project_id: ProjectId,
        /// Owning worktree identity.
        worktree_id: WorktreeId,
        /// Current session snapshots for that worktree.
        sessions: Vec<SessionSnapshot>,
    },
    /// Raw Core inventory refresh completed.
    InventoryRefreshed(Result<Vec<TerminalSummary>, HerdrError>),
    /// Session start completed or was rejected/blocked.
    SessionStarted(Result<SessionSnapshot, HerdrError>),
    /// Explicit `spawn_pending` inspection completed.
    SpawnInspected {
        /// Target session identifier.
        session_id: SessionId,
        /// Inspection outcome.
        result: Result<SessionSnapshot, HerdrError>,
    },
    /// Retained output buffer updated for one session.
    OutputUpdated {
        /// Target session identifier.
        session_id: SessionId,
        /// Full retained output buffer content.
        output: String,
    },
    /// Input send attempt finished.
    SendCompleted {
        /// Target session identifier.
        session_id: SessionId,
        /// Delivery or draft-preserving rejection outcome.
        outcome: SendOutcome,
    },
    /// OSC 7501 `blocked` state observed, requiring human review.
    BlockedPromptObserved {
        /// Target session identifier.
        session_id: SessionId,
        /// Optional blocked category.
        kind: Option<BlockedKind>,
        /// Optional prompt summary.
        summary: Option<String>,
    },
    /// Stop (`interrupt` or confirmed `kill`) finished.
    StopCompleted {
        /// Target session identifier.
        session_id: SessionId,
        /// Stop outcome.
        outcome: Result<StopOutcome, HerdrError>,
    },
    /// Background operation failed with a typed boundary error.
    OperationFailed {
        /// Operation name.
        operation: String,
        /// Typed error.
        error: HerdrError,
    },
}

/// Thin asynchronous host handle owning a [`HerdrSessionManager`] task on `tokio`.
#[derive(Debug, Clone)]
pub struct HerdrHostService {
    tx: mpsc::UnboundedSender<HerdrCommand>,
}

impl HerdrHostService {
    /// Spawns a background host task on `runtime` and returns the command handle plus event stream.
    #[must_use]
    pub fn spawn<T: HerdrTransport + 'static>(
        runtime: &Handle,
        transport: Arc<T>,
        env_policy: EnvIsolationPolicy,
    ) -> (Self, mpsc::UnboundedReceiver<HerdrEvent>) {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<HerdrCommand>();
        let (evt_tx, evt_rx) = mpsc::unbounded_channel::<HerdrEvent>();

        runtime.spawn(async move {
            let mut manager = HerdrSessionManager::new(transport, env_policy);
            while let Some(command) = cmd_rx.recv().await {
                if matches!(command, HerdrCommand::Shutdown) {
                    break;
                }
                handle_command(&mut manager, command, &evt_tx).await;
            }
        });

        (Self { tx: cmd_tx }, evt_rx)
    }

    /// Enqueues a [`HerdrCommand`] for asynchronous execution.
    ///
    /// # Errors
    /// Returns [`HerdrError::CoreUnavailable`] if the background host task has shut down.
    pub fn send(&self, command: HerdrCommand) -> Result<(), HerdrError> {
        self.tx
            .send(command)
            .map_err(|_| HerdrError::CoreUnavailable {
                reason: "Herdr host service channel is closed".to_owned(),
            })
    }

    /// Requests graceful shutdown of the background host task.
    pub fn shutdown(&self) {
        drop(self.tx.send(HerdrCommand::Shutdown));
    }
}

async fn handle_command<T: HerdrTransport>(
    manager: &mut HerdrSessionManager<T>,
    command: HerdrCommand,
    events: &mpsc::UnboundedSender<HerdrEvent>,
) {
    match command {
        HerdrCommand::Handshake => {
            let availability = manager.handshake().await;
            drop(events.send(HerdrEvent::AvailabilityChanged(availability)));
        }
        HerdrCommand::SwitchWorktree(context) => {
            let project_id = context.project_id.clone();
            let worktree_id = context.worktree_id.clone();
            manager.switch_worktree(context.clone());
            drop(events.send(HerdrEvent::ActiveWorktreeChanged(context)));
            let sessions = manager.list_worktree_sessions(&project_id, &worktree_id);
            drop(events.send(HerdrEvent::SessionsUpdated {
                project_id,
                worktree_id,
                sessions,
            }));
        }
        HerdrCommand::ListSessions {
            project_id,
            worktree_id,
        } => {
            let sessions = manager.list_worktree_sessions(&project_id, &worktree_id);
            drop(events.send(HerdrEvent::SessionsUpdated {
                project_id,
                worktree_id,
                sessions,
            }));
        }
        HerdrCommand::RefreshInventory { include_finished } => {
            let prev_avail = manager.availability().clone();
            let result = manager.refresh_inventory(include_finished).await;
            if manager.availability() != &prev_avail {
                drop(events.send(HerdrEvent::AvailabilityChanged(
                    manager.availability().clone(),
                )));
            }
            drop(events.send(HerdrEvent::InventoryRefreshed(result)));
        }
        HerdrCommand::StartSession(request) => {
            let project_id = request.project_id.clone();
            let worktree_id = request.worktree_id.clone();
            let result = manager.start_session(request).await;
            let ok = result.is_ok();
            drop(events.send(HerdrEvent::SessionStarted(result)));
            if ok {
                let sessions = manager.list_worktree_sessions(&project_id, &worktree_id);
                drop(events.send(HerdrEvent::SessionsUpdated {
                    project_id,
                    worktree_id,
                    sessions,
                }));
            }
        }
        HerdrCommand::InspectSpawnPending { session_id } => {
            let result = manager.inspect_spawn_pending(&session_id).await;
            drop(events.send(HerdrEvent::SpawnInspected { session_id, result }));
        }
        HerdrCommand::ReadOutput {
            session_id,
            max_bytes,
        } => match manager.read_output(&session_id, max_bytes).await {
            Ok(output) => {
                drop(events.send(HerdrEvent::OutputUpdated { session_id, output }));
            }
            Err(error) => {
                drop(events.send(HerdrEvent::OperationFailed {
                    operation: "read_output".to_owned(),
                    error,
                }));
            }
        },
        HerdrCommand::SendInput {
            session_id,
            text,
            wait_ms,
        } => handle_send_input(manager, session_id, text, wait_ms, events).await,
        HerdrCommand::PollEvents => handle_poll_events(manager, events).await,
        HerdrCommand::StopInterrupt {
            session_id,
            timeout_ms,
        } => {
            let outcome = manager.stop_interrupt(&session_id, timeout_ms).await;
            drop(events.send(HerdrEvent::StopCompleted {
                session_id,
                outcome,
            }));
        }
        HerdrCommand::StopKillConfirmed(confirmation) => {
            let session_id = confirmation.session_id.clone();
            let outcome = manager.stop_kill_confirmed(&confirmation).await;
            drop(events.send(HerdrEvent::StopCompleted {
                session_id,
                outcome,
            }));
        }
        HerdrCommand::Shutdown => {}
    }
}

async fn handle_send_input<T: HerdrTransport>(
    manager: &mut HerdrSessionManager<T>,
    session_id: SessionId,
    text: String,
    wait_ms: Option<u64>,
    events: &mpsc::UnboundedSender<HerdrEvent>,
) {
    let outcome = manager.send_input(&session_id, text, wait_ms).await;
    if let SendOutcome::BlockedForHuman {
        ref kind,
        ref summary,
        ..
    } = outcome
    {
        drop(events.send(HerdrEvent::BlockedPromptObserved {
            session_id: session_id.clone(),
            kind: kind.clone(),
            summary: summary.clone(),
        }));
    }
    drop(events.send(HerdrEvent::SendCompleted {
        session_id,
        outcome,
    }));
}

async fn handle_poll_events<T: HerdrTransport>(
    manager: &mut HerdrSessionManager<T>,
    events: &mpsc::UnboundedSender<HerdrEvent>,
) {
    match manager.poll_events().await {
        Ok(updated_ids) => {
            for session_id in updated_ids {
                if let Some(record) = manager.session(&session_id) {
                    if let SessionLifecycle::Blocked { kind, summary } = &record.lifecycle {
                        drop(events.send(HerdrEvent::BlockedPromptObserved {
                            session_id: session_id.clone(),
                            kind: kind.clone(),
                            summary: summary.clone(),
                        }));
                    }
                    if !record.output.is_empty() {
                        drop(events.send(HerdrEvent::OutputUpdated {
                            session_id: session_id.clone(),
                            output: record.output.as_str().to_owned(),
                        }));
                    }
                }
            }
        }
        Err(error) => {
            drop(events.send(HerdrEvent::OperationFailed {
                operation: "poll_events".to_owned(),
                error,
            }));
        }
    }
}
