//! Host-side SQL Console execution bridge and DB Results / EXPLAIN → Agent routing (`KOVA-109`).
//!
//! Responsibilities:
//! - Executes `DatabaseCommand::ExecuteSql` against `kova_tools::db::DatabaseEngine` while
//!   enforcing the 100-row preview cap (`DEFAULT_PREVIEW_ROW_LIMIT`) and KOVA-107 read-only /
//!   PROD write policy, preserving `WorktreeId` and `is_explain` on emitted `DatabaseEvent`s.
//! - Routes `DbResultAgentPayload` strictly to the active `(ProjectId, WorktreeId)` live
//!   Herdr `Agent` session without requiring an `@db` mention, re-verifying secret redaction
//!   before transmitting.

use std::collections::BTreeMap;
use std::time::Instant;

use kova_core::{ActiveWorkspaceContext, ProjectId, WorktreeId};
use kova_tools::db::{
    DEFAULT_PREVIEW_ROW_LIMIT, DatabaseEngine, DbError, QueryCancelHandle, ensure_read_only_sql,
    is_explain_sql,
};
use kova_tools::herdr::{
    HerdrSessionManager, HerdrTransport, SendOutcome, SessionAvailability, SessionId, SessionKind,
    SessionLifecycle, SessionSnapshot,
};
use kova_ui::{
    DatabaseCommand, DatabaseEvent, DbEngine, DbResultAgentKind, DbResultAgentPayload, Editability,
    EnvironmentTag, ResultSetPage, SqlErrorInfo, redact_handoff_text,
};

use crate::agent_handoff::AgentHandoffError;

/// Successful host-side delivery metadata returned after transmitting a DB Result / EXPLAIN payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbResultAgentDelivery {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Active worktree identity.
    pub worktree_id: WorktreeId,
    /// Target live `Agent` session identifier that received the prompt.
    pub session_id: SessionId,
    /// Whether this handoff carried tabular query results or an `EXPLAIN` query plan.
    pub kind: DbResultAgentKind,
    /// Originating result tab query identifier.
    pub query_id: u64,
    /// Defense-in-depth redacted prompt text actually sent to Herdr.
    pub sent_prompt: String,
}

/// Validates active `(ProjectId, WorktreeId)` invariants and selects the live `Agent` session
/// inside the active worktree for a [`DbResultAgentPayload`].
///
/// # Errors
/// Returns [`AgentHandoffError`] when there is no active worktree, the payload targets another
/// project or worktree, no live `Agent` session exists in the active worktree (including
/// shell-only worktrees), or the only live agent is blocked waiting for human input.
pub fn resolve_active_worktree_agent_for_db_result(
    active: Option<&ActiveWorkspaceContext>,
    sessions: &BTreeMap<(ProjectId, WorktreeId), Vec<SessionSnapshot>>,
    payload: &DbResultAgentPayload,
) -> Result<SessionSnapshot, AgentHandoffError> {
    let active = active.ok_or(AgentHandoffError::NoActiveWorktree)?;
    validate_active_target(active, &payload.project_id, &payload.worktree_id)?;

    let key = (active.project_id.clone(), active.worktree_id.clone());
    let worktree_sessions = sessions.get(&key).map_or(&[][..], Vec::as_slice);
    select_live_agent_session(active, worktree_sessions)
}

/// Delivers a redacted [`DbResultAgentPayload`] directly through [`HerdrSessionManager`] to the
/// active worktree's live `Agent` session without `force` and without requiring an `@db` mention.
///
/// # Errors
/// Returns [`AgentHandoffError`] on context mismatch, missing/blocked agent, or Herdr API error.
pub async fn deliver_db_result_handoff_via_manager<T: HerdrTransport>(
    manager: &mut HerdrSessionManager<T>,
    active: Option<&ActiveWorkspaceContext>,
    payload: &DbResultAgentPayload,
) -> Result<DbResultAgentDelivery, AgentHandoffError> {
    let active = active.ok_or(AgentHandoffError::NoActiveWorktree)?;
    validate_active_target(active, &payload.project_id, &payload.worktree_id)?;

    let worktree_sessions = manager.list_worktree_sessions(&active.project_id, &active.worktree_id);
    let target = select_live_agent_session(active, &worktree_sessions)?;

    // Defense-in-depth secret redaction before Herdr transmission.
    let (redacted_prompt, _) = redact_handoff_text(&payload.formatted_prompt);
    let outcome = manager
        .send_input(&target.binding.session_id, redacted_prompt.clone(), None)
        .await;

    match outcome {
        SendOutcome::Delivered => Ok(DbResultAgentDelivery {
            project_id: active.project_id.clone(),
            worktree_id: active.worktree_id.clone(),
            session_id: target.binding.session_id,
            kind: payload.kind,
            query_id: payload.query_id,
            sent_prompt: redacted_prompt,
        }),
        SendOutcome::PendingCheckIn { .. } => Err(AgentHandoffError::HerdrDeliveryFailed {
            reason: "Herdr check-in timed out while delivering DB result handoff".to_owned(),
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

/// Executes a [`DatabaseCommand::ExecuteSql`] against [`DatabaseEngine`], enforcing:
/// - preview row cap `<= DEFAULT_PREVIEW_ROW_LIMIT` (`100` rows)
/// - KOVA-107 read-only / `PROD` write policy (`ensure_read_only_sql`)
/// - `WorktreeId` and `is_explain` propagation onto emitted [`DatabaseEvent`]s.
///
/// Non-`ExecuteSql` commands return an empty event list.
#[allow(
    clippy::too_many_lines,
    reason = "executes console SQL with KOVA-107 read-only check, 100-row preview cap, and full event lifecycle mapping"
)]
pub async fn execute_console_sql_command(
    engine: &DatabaseEngine,
    command: &DatabaseCommand,
    cancel: &QueryCancelHandle,
) -> Vec<DatabaseEvent> {
    let DatabaseCommand::ExecuteSql {
        console_id,
        execution_id,
        worktree_id,
        source_id,
        schema,
        sql,
        transaction_mode: _,
        max_rows,
        is_explain,
    } = command
    else {
        return Vec::new();
    };

    let effective_limit = (*max_rows).clamp(1, DEFAULT_PREVIEW_ROW_LIMIT);
    let effective_explain = *is_explain || is_explain_sql(sql);
    let tab_title = if effective_explain {
        format!("EXPLAIN #{execution_id}")
    } else {
        format!("Query #{execution_id}")
    };

    let Some(profile) = engine.profile(source_id.as_str()).await else {
        let err = DbError::query(format!("Data source `{}` not found", source_id.0));
        return vec![
            DatabaseEvent::QueryStarted {
                query_id: *execution_id,
                console_id: Some(*console_id),
                worktree_id: worktree_id.clone(),
                tab_title,
                source_id: source_id.clone(),
                source_name: source_id.0.clone(),
                engine: DbEngine::PostgreSql,
                environment: EnvironmentTag::None,
                sql: sql.clone(),
                editable_target: None,
                is_explain: effective_explain,
            },
            DatabaseEvent::QueryFailed {
                query_id: *execution_id,
                console_id: Some(*console_id),
                error: SqlErrorInfo::from_db_error(&err, sql.clone(), 0),
            },
        ];
    };

    let ui_engine = DbEngine::from_dialect(profile.dialect);
    let ui_env = EnvironmentTag::from(profile.environment);
    let source_name = if profile.name.trim().is_empty() {
        profile.id.clone()
    } else {
        profile.name.clone()
    };

    let mut events = vec![DatabaseEvent::QueryStarted {
        query_id: *execution_id,
        console_id: Some(*console_id),
        worktree_id: worktree_id.clone(),
        tab_title,
        source_id: source_id.clone(),
        source_name,
        engine: ui_engine,
        environment: ui_env,
        sql: sql.clone(),
        editable_target: None,
        is_explain: effective_explain,
    }];

    // Enforce KOVA-107 read-only / PROD write policy before dispatching to worker.
    if let Err(err) = ensure_read_only_sql(profile.effective_read_only(), sql) {
        events.push(DatabaseEvent::QueryFailed {
            query_id: *execution_id,
            console_id: Some(*console_id),
            error: SqlErrorInfo::from_db_error(&err, sql.clone(), 0),
        });
        return events;
    }

    let started = Instant::now();
    match engine
        .execute(
            source_id.as_str(),
            sql,
            effective_limit,
            schema.as_deref(),
            None,
            cancel,
        )
        .await
    {
        Ok(result) => {
            let fetch_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if result.columns.is_empty() && result.rows.is_empty() {
                events.push(DatabaseEvent::StatementExecuted {
                    query_id: *execution_id,
                    affected_rows: result.rows_affected.unwrap_or(0),
                    execution_ms: result.execution_time_ms,
                    message: "Statement executed".to_owned(),
                });
            } else {
                let editability = if profile.effective_read_only() {
                    Editability::ReadOnly {
                        reason: if ui_env == EnvironmentTag::Prod {
                            "PROD data source enforces read-only policy (KOVA-107).".to_owned()
                        } else {
                            "Data source is configured as read-only.".to_owned()
                        },
                    }
                } else if effective_explain {
                    Editability::ReadOnly {
                        reason: "EXPLAIN output is read-only.".to_owned(),
                    }
                } else {
                    Editability::ReadOnly {
                        reason: "Ad-hoc SQL console query results are read-only.".to_owned(),
                    }
                };
                let page = ResultSetPage::from_query_result_set(
                    result,
                    1,
                    effective_limit,
                    fetch_ms,
                    sql.clone(),
                    editability,
                );
                events.push(DatabaseEvent::QuerySucceeded {
                    query_id: *execution_id,
                    page,
                });
            }
        }
        Err(DbError::Cancelled) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            events.push(DatabaseEvent::QueryCancelled {
                query_id: *execution_id,
                execution_ms: elapsed_ms,
            });
        }
        Err(err) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            events.push(DatabaseEvent::QueryFailed {
                query_id: *execution_id,
                console_id: Some(*console_id),
                error: SqlErrorInfo::from_db_error(&err, sql.clone(), elapsed_ms),
            });
        }
    }

    events
}

fn validate_active_target(
    active: &ActiveWorkspaceContext,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
) -> Result<(), AgentHandoffError> {
    if project_id != &active.project_id {
        return Err(AgentHandoffError::CrossProjectDeliveryBlocked {
            active_project_id: active.project_id.clone(),
            requested_project_id: project_id.clone(),
        });
    }
    if worktree_id != &active.worktree_id {
        return Err(AgentHandoffError::WrongWorktreeContext {
            active_worktree_id: active.worktree_id.clone(),
            requested_worktree_id: worktree_id.clone(),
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
