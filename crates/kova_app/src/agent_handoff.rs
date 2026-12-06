//! Host-side Crash/Debug-to-Agent routing and Herdr delivery (`KOVA-106`).
//!
//! Enforces strict active-worktree destination invariants:
//! - Payloads target **only** the active `(ProjectId, WorktreeId)` agent session.
//! - Cross-project or wrong-worktree delivery is rejected with an actionable error.
//! - Shell-only worktrees or missing/unavailable agent sessions produce an actionable error
//!   without mutating or clearing the Run/Debug view.
//! - Secret redaction is re-verified before transmitting to Herdr without `force`.

use std::collections::BTreeMap;

use kova_core::{ActiveWorkspaceContext, ProjectId, WorktreeId};
use kova_tools::herdr::{
    HerdrSessionManager, HerdrTransport, SendOutcome, SessionAvailability, SessionId, SessionKind,
    SessionLifecycle, SessionSnapshot,
};
use kova_ui::{
    AgentHandoffCommand, AgentHandoffResult, HandoffMode, HandoffPayload, redact_handoff_text,
};

/// Actionable host-side errors when routing or delivering a Crash/Debug handoff (`KOVA-106`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentHandoffError {
    /// No active workspace/worktree context is selected.
    #[error(
        "No active worktree selected. Switch to a project worktree with a live agent session before sending."
    )]
    NoActiveWorktree,
    /// Payload targets a different project than the currently active project.
    #[error(
        "Blocked cross-project handoff: active project is `{active_project_id}` but payload targets `{requested_project_id}`. Switch to the target project first."
    )]
    CrossProjectDeliveryBlocked {
        /// Currently active project identity.
        active_project_id: ProjectId,
        /// Project identity requested by the payload.
        requested_project_id: ProjectId,
    },
    /// Payload targets a different worktree than the currently active worktree.
    #[error(
        "Blocked wrong-worktree handoff: active worktree is `{active_worktree_id}` but payload targets `{requested_worktree_id}`. Switch to `{requested_worktree_id}` or re-open handoff from the active worktree."
    )]
    WrongWorktreeContext {
        /// Currently active worktree identity.
        active_worktree_id: WorktreeId,
        /// Worktree identity requested by the payload.
        requested_worktree_id: WorktreeId,
    },
    /// Active worktree has no live `Agent` session (empty, shell-only, finished, or unavailable).
    #[error(
        "No live Agent session found in active worktree `{worktree_id}`. Start Claude, Codex, or Gemini in Mini-Herdr for this worktree and retry."
    )]
    NoActiveAgentInWorktree {
        /// Active worktree identity lacking a live agent.
        worktree_id: WorktreeId,
    },
    /// Active agent session is blocked awaiting explicit human `Y/N` input.
    #[error(
        "Active agent `{session_id}` is waiting for human input ({summary}). Resolve the blocked prompt in Mini-Herdr before sending handoff context."
    )]
    AgentBlockedForHuman {
        /// Blocked agent session identifier.
        session_id: SessionId,
        /// Redacted blocked prompt summary.
        summary: String,
    },
    /// Herdr Core was unavailable or rejected the delivery.
    #[error(
        "Failed to deliver handoff to Herdr agent: {reason}. Your Run/Debug view was left intact."
    )]
    HerdrDeliveryFailed {
        /// Redacted failure reason.
        reason: String,
    },
}

/// Successful host-side delivery metadata returned after transmitting a handoff payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHandoffDelivery {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Active worktree identity.
    pub worktree_id: WorktreeId,
    /// Target live `Agent` session identifier that received the prompt.
    pub session_id: SessionId,
    /// Handoff mode (`RunFailure` vs `DebugState`).
    pub mode: HandoffMode,
    /// Defense-in-depth redacted prompt text actually sent to Herdr.
    pub sent_prompt: String,
}

/// Validates active `(ProjectId, WorktreeId)` invariants and selects the live `Agent` session
/// inside the active worktree.
///
/// # Errors
/// Returns [`AgentHandoffError`] when there is no active worktree, the payload targets another
/// project or worktree, no live `Agent` session exists in the active worktree, or the only live
/// agent is blocked waiting for human input.
pub fn resolve_active_worktree_agent(
    active: Option<&ActiveWorkspaceContext>,
    sessions: &BTreeMap<(ProjectId, WorktreeId), Vec<SessionSnapshot>>,
    payload: &HandoffPayload,
) -> Result<SessionSnapshot, AgentHandoffError> {
    let active = active.ok_or(AgentHandoffError::NoActiveWorktree)?;
    validate_active_target(active, payload)?;

    let key = (active.project_id.clone(), active.worktree_id.clone());
    let worktree_sessions = sessions.get(&key).map_or(&[][..], Vec::as_slice);
    select_live_agent_session(active, worktree_sessions)
}

/// Delivers a confirmed [`HandoffPayload`] directly through [`HerdrSessionManager`] to the active
/// worktree's live `Agent` session without `force`.
///
/// # Errors
/// Returns [`AgentHandoffError`] on context mismatch, missing/blocked agent, or Herdr API error.
pub async fn deliver_handoff_via_manager<T: HerdrTransport>(
    manager: &mut HerdrSessionManager<T>,
    active: Option<&ActiveWorkspaceContext>,
    payload: &HandoffPayload,
) -> Result<AgentHandoffDelivery, AgentHandoffError> {
    let active = active.ok_or(AgentHandoffError::NoActiveWorktree)?;
    validate_active_target(active, payload)?;

    let worktree_sessions = manager.list_worktree_sessions(&active.project_id, &active.worktree_id);
    let target = select_live_agent_session(active, &worktree_sessions)?;

    let (redacted_prompt, _) = redact_handoff_text(&payload.formatted_prompt);
    let outcome = manager
        .send_input(&target.binding.session_id, redacted_prompt.clone(), None)
        .await;

    match outcome {
        SendOutcome::Delivered => Ok(AgentHandoffDelivery {
            project_id: active.project_id.clone(),
            worktree_id: active.worktree_id.clone(),
            session_id: target.binding.session_id,
            mode: payload.mode,
            sent_prompt: redacted_prompt,
        }),
        SendOutcome::PendingCheckIn { .. } => Err(AgentHandoffError::HerdrDeliveryFailed {
            reason: "Herdr check-in timed out while delivering handoff".to_owned(),
        }),
        SendOutcome::BlockedForHuman { summary, .. } => {
            let clean_summary = summary.map_or_else(
                || "approval required".to_owned(),
                |text| redact_handoff_text(&text).0,
            );
            Err(AgentHandoffError::AgentBlockedForHuman {
                session_id: target.binding.session_id,
                summary: clean_summary,
            })
        }
        SendOutcome::Rejected { reason, .. } => {
            let (clean_reason, _) = redact_handoff_text(&reason.to_string());
            Err(AgentHandoffError::HerdrDeliveryFailed {
                reason: clean_reason,
            })
        }
    }
}

/// Converts a host delivery outcome into a UI-ready [`AgentHandoffResult`].
#[must_use]
pub fn to_ui_result(
    command: &AgentHandoffCommand,
    outcome: &Result<AgentHandoffDelivery, AgentHandoffError>,
) -> AgentHandoffResult {
    match outcome {
        Ok(delivery) => AgentHandoffResult {
            project_id: delivery.project_id.clone(),
            worktree_id: delivery.worktree_id.clone(),
            mode: delivery.mode,
            succeeded: true,
            target_session_id: Some(delivery.session_id.as_str().to_owned()),
            message: format!(
                "{} delivered to active worktree agent `{}`",
                delivery.mode.title(),
                delivery.session_id.as_str()
            ),
        },
        Err(err) => {
            let (clean_msg, _) = redact_handoff_text(&err.to_string());
            AgentHandoffResult {
                project_id: command.payload.project_id.clone(),
                worktree_id: command.payload.worktree_id.clone(),
                mode: command.payload.mode,
                succeeded: false,
                target_session_id: None,
                message: clean_msg,
            }
        }
    }
}

fn validate_active_target(
    active: &ActiveWorkspaceContext,
    payload: &HandoffPayload,
) -> Result<(), AgentHandoffError> {
    if payload.project_id != active.project_id {
        return Err(AgentHandoffError::CrossProjectDeliveryBlocked {
            active_project_id: active.project_id.clone(),
            requested_project_id: payload.project_id.clone(),
        });
    }
    if payload.worktree_id != active.worktree_id {
        return Err(AgentHandoffError::WrongWorktreeContext {
            active_worktree_id: active.worktree_id.clone(),
            requested_worktree_id: payload.worktree_id.clone(),
        });
    }
    Ok(())
}

fn select_live_agent_session(
    active: &ActiveWorkspaceContext,
    worktree_sessions: &[SessionSnapshot],
) -> Result<SessionSnapshot, AgentHandoffError> {
    let mut blocked_candidate: Option<(SessionId, String)> = None;

    for snap in worktree_sessions {
        if !matches!(snap.binding.kind, SessionKind::Agent(_)) {
            continue;
        }
        if snap.binding.project_id != active.project_id
            || snap.binding.worktree_id != active.worktree_id
        {
            continue;
        }
        if snap.availability != SessionAvailability::Live
            || matches!(snap.lifecycle, SessionLifecycle::Finished)
        {
            continue;
        }
        if let SessionLifecycle::Blocked { summary, .. } = &snap.lifecycle {
            if blocked_candidate.is_none() {
                let clean = summary.as_deref().map_or_else(
                    || "approval required".to_owned(),
                    |text| redact_handoff_text(text).0,
                );
                blocked_candidate = Some((snap.binding.session_id.clone(), clean));
            }
            continue;
        }
        return Ok(snap.clone());
    }

    if let Some((session_id, summary)) = blocked_candidate {
        return Err(AgentHandoffError::AgentBlockedForHuman {
            session_id,
            summary,
        });
    }

    Err(AgentHandoffError::NoActiveAgentInWorktree {
        worktree_id: active.worktree_id.clone(),
    })
}
