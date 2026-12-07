//! Explicit suspend/resume policy for active Herdr agents, Herdr shells, and PTY terminals
//! during project hibernation (`KOVA-112`, extending `KOVA-102`).
//!
//! Safety invariants:
//! - By default ([`InteractiveSuspendPolicy::NeverImplicit`]), project hibernation **never**
//!   kills or pauses active Herdr agents, Herdr shells, or PTY terminals.
//! - Hibernation **never** kills an interactive session (`killed_count` is always `0`); stopping
//!   a Herdr session still requires explicit [`crate::herdr::KillConfirmation`] (`KOVA-102`).
//! - Suspending a session is opt-in and explicit, and preserves all retained output/scrollback
//!   and pending user input drafts across suspend/resume cycles.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

/// Category of interactive terminal/agent session governed by hibernation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractiveSessionKind {
    /// Managed AI agent running via Herdr Core (Claude, Codex, Gemini, etc.).
    HerdrAgent,
    /// Interactive shell running via Herdr Core.
    HerdrShell,
    /// Local pseudo-terminal (`PtySession`) tab.
    PtyTerminal,
}

/// Explicit policy controlling how interactive sessions behave when a project hibernates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractiveSuspendPolicy {
    /// Never implicitly kill or pause active sessions during project hibernation (default).
    #[default]
    NeverImplicit,
    /// Automatic hibernation leaves sessions running; only an explicit user-confirmed
    /// [`ExplicitSuspendConfirmation`] may suspend (pause) them.
    ExplicitSuspendOnly,
    /// Opt-in policy permitting automatic hibernation to suspend (pause, never kill) sessions
    /// marked idle while preserving their output and draft buffers.
    AllowIdleSuspend,
}

/// Per-kind policy configuration for interactive sessions during project hibernation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractiveSessionPolicyConfig {
    /// Policy for active Herdr AI agents (defaults to [`InteractiveSuspendPolicy::NeverImplicit`]).
    pub herdr_agent: InteractiveSuspendPolicy,
    /// Policy for active Herdr shells (defaults to [`InteractiveSuspendPolicy::NeverImplicit`]).
    pub herdr_shell: InteractiveSuspendPolicy,
    /// Policy for local PTY terminals (defaults to [`InteractiveSuspendPolicy::NeverImplicit`]).
    pub pty_terminal: InteractiveSuspendPolicy,
}

impl InteractiveSessionPolicyConfig {
    /// Returns the configured [`InteractiveSuspendPolicy`] for `kind`.
    #[must_use]
    pub const fn policy_for(self, kind: InteractiveSessionKind) -> InteractiveSuspendPolicy {
        match kind {
            InteractiveSessionKind::HerdrAgent => self.herdr_agent,
            InteractiveSessionKind::HerdrShell => self.herdr_shell,
            InteractiveSessionKind::PtyTerminal => self.pty_terminal,
        }
    }
}

/// Explicit user confirmation token required to suspend sessions under
/// [`InteractiveSuspendPolicy::ExplicitSuspendOnly`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplicitSuspendConfirmation {
    /// Explicit set of session IDs authorized for suspend.
    pub session_ids: BTreeSet<String>,
    /// Human-readable reason for auditability.
    pub reason: String,
}

impl ExplicitSuspendConfirmation {
    /// Creates a confirmation token for the given `session_ids` and `reason`.
    #[must_use]
    pub fn new(
        session_ids: impl IntoIterator<Item = impl Into<String>>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            session_ids: session_ids.into_iter().map(Into::into).collect(),
            reason: reason.into(),
        }
    }
}

/// Lifecycle state of a tracked interactive session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractiveSessionState {
    /// Process is actively running and untouched.
    Running,
    /// Session was explicitly suspended (paused, not killed) with buffers preserved.
    Suspended {
        /// UNIX timestamp (seconds) when suspended.
        suspended_at_unix_s: u64,
        /// Retained output buffer byte length at suspend time.
        preserved_output_bytes: usize,
    },
    /// Process exited naturally or via explicit kill outside hibernation.
    Exited,
}

/// Snapshot of a tracked Herdr agent/shell or PTY session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedInteractiveSession {
    /// Stable session identifier.
    pub session_id: String,
    /// Owning project identifier.
    pub project_id: String,
    /// Session kind (`HerdrAgent`, `HerdrShell`, or `PtyTerminal`).
    pub kind: InteractiveSessionKind,
    /// Current running/suspended/exited state.
    pub state: InteractiveSessionState,
    /// Whether the session is currently idle (no active output/tool turn).
    pub is_idle: bool,
    /// Retained output/scrollback buffer preserved across suspend/resume.
    pub preserved_output: String,
    /// Retained unsent user input draft preserved across suspend/resume.
    pub preserved_draft: String,
}

/// Outcome of applying interactive-session hibernation policy to a project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InteractiveHibernationOutcome {
    /// Sessions kept running untouched (never killed or paused).
    pub preserved_running: Vec<String>,
    /// Sessions explicitly suspended (paused, buffers preserved).
    pub suspended: Vec<String>,
    /// Sessions where an explicit suspend was requested but rejected by policy.
    pub rejected_suspend: Vec<(String, String)>,
    /// Number of sessions killed by hibernation (invariant: always `0`).
    pub killed_count: usize,
}

#[derive(Debug)]
struct GuardInner {
    policy: InteractiveSessionPolicyConfig,
    sessions: BTreeMap<String, TrackedInteractiveSession>,
}

/// Thread-safe guard enforcing explicit suspend/resume policy for Herdr agents and PTYs.
#[derive(Debug, Clone)]
pub struct InteractiveSessionGuard {
    inner: Arc<Mutex<GuardInner>>,
}

impl Default for InteractiveSessionGuard {
    fn default() -> Self {
        Self::new(InteractiveSessionPolicyConfig::default())
    }
}

impl InteractiveSessionGuard {
    /// Creates a new guard with the given `policy`.
    #[must_use]
    pub fn new(policy: InteractiveSessionPolicyConfig) -> Self {
        Self {
            inner: Arc::new(Mutex::new(GuardInner {
                policy,
                sessions: BTreeMap::new(),
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, GuardInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the active [`InteractiveSessionPolicyConfig`].
    #[must_use]
    pub fn policy(&self) -> InteractiveSessionPolicyConfig {
        self.lock().policy
    }

    /// Updates the [`InteractiveSessionPolicyConfig`].
    pub fn set_policy(&self, policy: InteractiveSessionPolicyConfig) {
        self.lock().policy = policy;
    }

    /// Registers an active Herdr agent, Herdr shell, or PTY terminal for `project_id`.
    pub fn register_session(
        &self,
        project_id: impl Into<String>,
        session_id: impl Into<String>,
        kind: InteractiveSessionKind,
    ) {
        let session_id = session_id.into();
        let entry = TrackedInteractiveSession {
            session_id: session_id.clone(),
            project_id: project_id.into(),
            kind,
            state: InteractiveSessionState::Running,
            is_idle: false,
            preserved_output: String::new(),
            preserved_draft: String::new(),
        };
        self.lock().sessions.insert(session_id, entry);
    }

    /// Updates the idle flag of a tracked session.
    pub fn set_idle(&self, session_id: &str, is_idle: bool) {
        if let Some(session) = self.lock().sessions.get_mut(session_id) {
            session.is_idle = is_idle;
        }
    }

    /// Updates the retained output/scrollback and pending draft for a tracked session.
    pub fn update_buffers(
        &self,
        session_id: &str,
        output: impl Into<String>,
        draft: impl Into<String>,
    ) {
        if let Some(session) = self.lock().sessions.get_mut(session_id) {
            session.preserved_output = output.into();
            session.preserved_draft = draft.into();
        }
    }

    /// Marks a tracked session as exited.
    pub fn mark_exited(&self, session_id: &str) {
        if let Some(session) = self.lock().sessions.get_mut(session_id) {
            session.state = InteractiveSessionState::Exited;
        }
    }

    /// Returns a snapshot of `session_id`, if registered.
    #[must_use]
    pub fn session(&self, session_id: &str) -> Option<TrackedInteractiveSession> {
        self.lock().sessions.get(session_id).cloned()
    }

    /// Lists all tracked sessions belonging to `project_id`.
    #[must_use]
    pub fn project_sessions(&self, project_id: &str) -> Vec<TrackedInteractiveSession> {
        self.lock()
            .sessions
            .values()
            .filter(|s| s.project_id == project_id)
            .cloned()
            .collect()
    }

    /// Counts currently running sessions for `project_id`.
    #[must_use]
    pub fn running_session_count(&self, project_id: &str) -> usize {
        self.lock()
            .sessions
            .values()
            .filter(|s| {
                s.project_id == project_id && matches!(s.state, InteractiveSessionState::Running)
            })
            .count()
    }

    /// Counts currently suspended sessions for `project_id`.
    #[must_use]
    pub fn suspended_session_count(&self, project_id: &str) -> usize {
        self.lock()
            .sessions
            .values()
            .filter(|s| {
                s.project_id == project_id
                    && matches!(s.state, InteractiveSessionState::Suspended { .. })
            })
            .count()
    }

    /// Evaluates the hibernation policy for all running sessions of `project_id`.
    ///
    /// Guarantees that active Herdr agents and PTY terminals are **never** implicitly killed
    /// or paused. Only sessions explicitly allowed by policy (and confirmed when required)
    /// transition to [`InteractiveSessionState::Suspended`].
    #[must_use]
    pub fn on_project_hibernate(
        &self,
        project_id: &str,
        explicit_confirmation: Option<&ExplicitSuspendConfirmation>,
        now_unix_s: u64,
    ) -> InteractiveHibernationOutcome {
        let mut inner = self.lock();
        let policy = inner.policy;
        let mut outcome = InteractiveHibernationOutcome::default();

        for session in inner.sessions.values_mut() {
            if session.project_id != project_id
                || !matches!(session.state, InteractiveSessionState::Running)
            {
                continue;
            }
            let kind_policy = policy.policy_for(session.kind);
            let explicitly_confirmed = explicit_confirmation
                .is_some_and(|confirm| confirm.session_ids.contains(&session.session_id));

            match kind_policy {
                InteractiveSuspendPolicy::NeverImplicit => {
                    if explicitly_confirmed {
                        outcome.rejected_suspend.push((
                            session.session_id.clone(),
                            "policy is NeverImplicit; suspend requires changing session policy"
                                .to_owned(),
                        ));
                    }
                    outcome.preserved_running.push(session.session_id.clone());
                }
                InteractiveSuspendPolicy::ExplicitSuspendOnly => {
                    if explicitly_confirmed {
                        session.state = InteractiveSessionState::Suspended {
                            suspended_at_unix_s: now_unix_s,
                            preserved_output_bytes: session.preserved_output.len(),
                        };
                        outcome.suspended.push(session.session_id.clone());
                    } else {
                        outcome.preserved_running.push(session.session_id.clone());
                    }
                }
                InteractiveSuspendPolicy::AllowIdleSuspend => {
                    if explicitly_confirmed || session.is_idle {
                        session.state = InteractiveSessionState::Suspended {
                            suspended_at_unix_s: now_unix_s,
                            preserved_output_bytes: session.preserved_output.len(),
                        };
                        outcome.suspended.push(session.session_id.clone());
                    } else {
                        outcome.preserved_running.push(session.session_id.clone());
                    }
                }
            }
        }
        outcome
    }

    /// Resumes all suspended interactive sessions for `project_id`, returning their IDs.
    ///
    /// Preserved output and input draft buffers remain completely intact.
    #[must_use]
    pub fn resume_project_sessions(&self, project_id: &str) -> Vec<String> {
        let mut inner = self.lock();
        let mut resumed = Vec::new();
        for session in inner.sessions.values_mut() {
            if session.project_id == project_id
                && matches!(session.state, InteractiveSessionState::Suspended { .. })
            {
                session.state = InteractiveSessionState::Running;
                resumed.push(session.session_id.clone());
            }
        }
        resumed
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    #[test]
    fn default_policy_never_implicitly_kills_or_pauses_herdr_or_pty() {
        let guard = InteractiveSessionGuard::default();
        guard.register_session("proj-a", "agent-1", InteractiveSessionKind::HerdrAgent);
        guard.register_session("proj-a", "pty-1", InteractiveSessionKind::PtyTerminal);
        guard.set_idle("agent-1", true);
        guard.set_idle("pty-1", true);
        guard.update_buffers("agent-1", "streaming plan...", "continue");
        guard.update_buffers("pty-1", "$ cargo test\nok", "git status");

        let outcome = guard.on_project_hibernate("proj-a", None, 1_700_000_000);
        assert_eq!(outcome.killed_count, 0);
        assert_eq!(outcome.suspended, Vec::<String>::new());
        assert_eq!(
            outcome.preserved_running,
            vec!["agent-1".to_owned(), "pty-1".to_owned()]
        );
        assert_eq!(guard.running_session_count("proj-a"), 2);
        assert_eq!(guard.suspended_session_count("proj-a"), 0);
    }

    #[test]
    fn explicit_suspend_policy_requires_confirmation_and_preserves_buffers_on_resume() {
        let guard = InteractiveSessionGuard::new(InteractiveSessionPolicyConfig {
            herdr_agent: InteractiveSuspendPolicy::ExplicitSuspendOnly,
            herdr_shell: InteractiveSuspendPolicy::NeverImplicit,
            pty_terminal: InteractiveSuspendPolicy::AllowIdleSuspend,
        });
        guard.register_session("proj-a", "agent-1", InteractiveSessionKind::HerdrAgent);
        guard.register_session("proj-a", "pty-active", InteractiveSessionKind::PtyTerminal);
        guard.register_session("proj-a", "pty-idle", InteractiveSessionKind::PtyTerminal);
        guard.set_idle("pty-idle", true);
        guard.update_buffers("agent-1", "agent output", "unsent prompt");
        guard.update_buffers("pty-idle", "idle shell scrollback", "draft cmd");

        // Automatic hibernation without explicit confirmation:
        // - agent-1 stays running (ExplicitSuspendOnly)
        // - pty-active stays running (not idle)
        // - pty-idle suspends (AllowIdleSuspend + idle)
        let auto_outcome = guard.on_project_hibernate("proj-a", None, 1_700_000_100);
        assert_eq!(auto_outcome.killed_count, 0);
        assert_eq!(auto_outcome.suspended, vec!["pty-idle".to_owned()]);
        assert_eq!(
            auto_outcome.preserved_running,
            vec!["agent-1".to_owned(), "pty-active".to_owned()]
        );

        // Explicit confirmation suspends agent-1 without killing it.
        let confirm = ExplicitSuspendConfirmation::new(["agent-1"], "user clicked hibernate");
        let explicit_outcome = guard.on_project_hibernate("proj-a", Some(&confirm), 1_700_000_200);
        assert_eq!(explicit_outcome.killed_count, 0);
        assert_eq!(explicit_outcome.suspended, vec!["agent-1".to_owned()]);
        assert_eq!(guard.suspended_session_count("proj-a"), 2);

        // Resuming restores both suspended sessions with buffers intact.
        let resumed = guard.resume_project_sessions("proj-a");
        assert_eq!(resumed, vec!["agent-1".to_owned(), "pty-idle".to_owned()]);
        assert_eq!(guard.running_session_count("proj-a"), 3);
        let agent = guard.session("agent-1").unwrap();
        assert_eq!(agent.preserved_output, "agent output");
        assert_eq!(agent.preserved_draft, "unsent prompt");
        let pty = guard.session("pty-idle").unwrap();
        assert_eq!(pty.preserved_output, "idle shell scrollback");
        assert_eq!(pty.preserved_draft, "draft cmd");
    }
}
