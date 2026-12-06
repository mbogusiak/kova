//! Headless domain model for Herdr sessions bound to Kova `(ProjectId, WorktreeId)` pairs.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

use kova_core::{ProjectId, WorktreeId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::protocol::OscStatusReport;

/// Default maximum retained output bytes per session buffer (256 KiB).
pub const DEFAULT_OUTPUT_BUFFER_MAX_BYTES: usize = 256 * 1024;

/// Stable Kova-local identifier of a managed Herdr session.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    /// Wraps a raw session identifier string.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the textual session identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Identity of the Herdr Core instance that owns a terminal.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CoreIdentity {
    /// Optional remote machine qualifier (e.g. `"buildbox"` for `"buildbox/t7"`).
    pub machine: Option<String>,
    /// Unique Core instance identifier returned by `hello`.
    pub core_id: String,
    /// Protocol generation confirmed during `hello`.
    pub generation: u32,
}

/// Qualified reference to a Herdr terminal, retaining machine/Core scope.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct QualifiedTerminalRef {
    /// Owning Core identity.
    pub core: CoreIdentity,
    /// Terminal address reported by Core (e.g. `"t7"` or `"machine/t7"`).
    pub address: String,
}

impl QualifiedTerminalRef {
    /// Returns the wire target address, preserving any machine qualifier.
    #[must_use]
    pub fn qualified_address(&self) -> String {
        match &self.core.machine {
            Some(machine) if !machine.is_empty() => {
                let prefix = format!("{machine}/");
                if self.address.starts_with(&prefix) {
                    self.address.clone()
                } else {
                    format!("{prefix}{}", self.address)
                }
            }
            _ => self.address.clone(),
        }
    }
}

/// Supported provider categories for `Agent` sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentProviderKind {
    /// Anthropic Claude CLI agent.
    Claude,
    /// `OpenAI` Codex CLI agent (requires `--no-daemon` per ADR KOVA-101).
    Codex,
    /// Google Gemini CLI agent.
    Gemini,
    /// Another explicitly named CLI provider.
    Custom(String),
}

impl AgentProviderKind {
    /// Returns a human-readable provider label.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Custom(name) => name.as_str(),
        }
    }
}

/// Specification for launching an `Agent` session.
///
/// Per ADR KOVA-101, agent starts remain blocked unless `verified_template` is `true`, a template
/// name is present, Codex passes `--no-daemon`, and the environment isolation gate is verified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProviderSpec {
    /// Target agent provider family.
    pub provider: AgentProviderKind,
    /// Verified Core template name, if available.
    pub template: Option<String>,
    /// Structured command vector.
    pub argv: Vec<String>,
    /// Optional initial task message for the template.
    pub initial_task: Option<String>,
    /// Whether the template/command mapping was verified in the target environment.
    pub verified_template: bool,
}

/// Unambiguous session type owned by Kova.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionKind {
    /// Interactive or command shell session.
    Shell,
    /// CLI AI coding agent session.
    Agent(AgentProviderSpec),
}

impl SessionKind {
    /// Returns `"shell"` or `"agent"` for discovery-hint labels.
    #[must_use]
    pub const fn label_value(&self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::Agent(_) => "agent",
        }
    }
}

/// Kind of human intervention requested when OSC 7501 reports `blocked`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockedKind {
    /// Permission / tool approval prompt.
    Permission,
    /// Interactive clarifying question.
    Question,
    /// Authentication / login prompt.
    Auth,
    /// Another provider-reported blocked category.
    Other(String),
}

impl BlockedKind {
    /// Parses an optional OSC 7501 blocked kind string.
    #[must_use]
    pub fn from_osc_kind(kind: &str) -> Self {
        match kind.trim().to_ascii_lowercase().as_str() {
            "permission" => Self::Permission,
            "question" => Self::Question,
            "auth" => Self::Auth,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// Session lifecycle derived strictly from OSC 7501 reports (never screen-text scraping).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionLifecycle {
    /// Terminal has not reported OSC 7501 status (`null`).
    Unknown,
    /// Program is idle and ready for input.
    Idle,
    /// Program is actively processing.
    Working,
    /// Program is blocked waiting for human review (auto Y/N and `force` are prohibited).
    Blocked {
        /// Optional blocked category.
        kind: Option<BlockedKind>,
        /// Optional human-readable prompt summary.
        summary: Option<String>,
    },
    /// Program reported completion of its current task.
    Done,
    /// Program reported an error state.
    Error {
        /// Optional error message.
        message: Option<String>,
    },
    /// Underlying terminal process has exited.
    Finished,
}

impl SessionLifecycle {
    /// Maps an optional OSC 7501 status report and `finished` flag into a [`SessionLifecycle`].
    #[must_use]
    pub fn from_osc_report(report: Option<&OscStatusReport>, finished: bool) -> Self {
        if finished {
            return Self::Finished;
        }
        let Some(report) = report else {
            return Self::Unknown;
        };
        match report.state.trim().to_ascii_lowercase().as_str() {
            "idle" => Self::Idle,
            "working" => Self::Working,
            "blocked" => Self::Blocked {
                kind: report.kind.as_deref().map(BlockedKind::from_osc_kind),
                summary: report.summary.clone(),
            },
            "done" => Self::Done,
            "error" => Self::Error {
                message: report.message.clone(),
            },
            _ => Self::Unknown,
        }
    }

    /// Returns `true` when the session is in [`Self::Blocked`].
    #[must_use]
    pub const fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked { .. })
    }
}

/// Capabilities confirmed via `rpc.discover`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreCapabilities {
    /// Confirmed method names advertised by Core.
    pub methods: BTreeSet<String>,
    /// Always `false` for Core 0.1.23 unless Core explicitly adds `terminal.split`.
    pub supports_split: bool,
    /// Always `false` for Core 0.1.23 unless Core explicitly adds `agent.*`.
    pub supports_agent_api: bool,
    /// Kept disabled (`false`) until agent-specific OSC 7577 resume is verified.
    pub supports_resume: bool,
}

/// Explicit boundary availability state of Herdr Core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoreAvailability {
    /// Handshake and capability discovery succeeded.
    Ready {
        /// Observed Herdr Core version string.
        version: String,
        /// Confirmed protocol generation.
        generation: u32,
        /// Owning Core identity.
        core: CoreIdentity,
        /// Confirmed capability flags.
        capabilities: CoreCapabilities,
    },
    /// Core transport is missing, disconnected, or returned an unavailability error.
    Unavailable {
        /// Human-readable reason for unavailability.
        reason: String,
        /// `true` when prior session snapshots are retained as stale.
        stale_snapshot: bool,
    },
    /// Core responded with an incompatible protocol generation or missing required methods.
    Incompatible {
        /// Observed Core version, when known.
        observed_version: Option<String>,
        /// Observed protocol generation, when known.
        observed_generation: Option<u32>,
        /// Explanation of the incompatibility.
        reason: String,
    },
}

impl CoreAvailability {
    /// Returns the active [`CoreIdentity`] when Core is [`Self::Ready`].
    #[must_use]
    pub const fn core_identity(&self) -> Option<&CoreIdentity> {
        match self {
            Self::Ready { core, .. } => Some(core),
            Self::Unavailable { .. } | Self::Incompatible { .. } => None,
        }
    }

    /// Returns `true` when Core is [`Self::Ready`].
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// Per-session connectivity / liveness state within Kova's registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionAvailability {
    /// Bound terminal is live and reachable.
    Live,
    /// Core reported `not_found`; metadata and output cache are preserved.
    TerminalMissing,
    /// Core reported `machine_unknown`; metadata and output cache are preserved.
    MachineUnavailable,
    /// Core became unavailable; last observed state is retained as stale.
    Stale,
}

/// Immutable ownership binding linking a Kova `(ProjectId, WorktreeId)` to a Herdr terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBinding {
    /// Stable Kova-local session identifier.
    pub session_id: SessionId,
    /// Owning project identity (KOVA-092).
    pub project_id: ProjectId,
    /// Owning worktree identity (KOVA-092).
    pub worktree_id: WorktreeId,
    /// Canonical physical root of the owning worktree.
    pub worktree_root: PathBuf,
    /// Canonical expected working directory inside `worktree_root`.
    pub expected_cwd: PathBuf,
    /// Session type (`Shell` or `Agent`).
    pub kind: SessionKind,
    /// Qualified Core and terminal address reference.
    pub terminal: QualifiedTerminalRef,
    /// Optional terminal name returned by Core.
    pub name: Option<String>,
    /// `true` when `terminal.run` timed out with `spawn_pending` and awaits inspection.
    pub spawn_pending: bool,
    /// `true` when a template's `first_message.sent` was `false` (delivery unconfirmed).
    pub first_message_unconfirmed: bool,
}

/// Bounded UTF-8 output buffer preserved across worktree switches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputBuffer {
    content: String,
    max_bytes: usize,
    total_bytes_appended: u64,
    truncated: bool,
    last_seq: u64,
}

impl Default for OutputBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_OUTPUT_BUFFER_MAX_BYTES)
    }
}

impl OutputBuffer {
    /// Creates an empty output buffer capped at `max_bytes`.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            content: String::new(),
            max_bytes: max_bytes.max(1),
            total_bytes_appended: 0,
            truncated: false,
            last_seq: 0,
        }
    }

    /// Appends a UTF-8 output chunk and advances the stored sequence cursor.
    pub fn append(&mut self, chunk: &str, next_seq: u64) {
        if !chunk.is_empty() {
            self.total_bytes_appended =
                self.total_bytes_appended.saturating_add(chunk.len() as u64);
            self.content.push_str(chunk);
            if self.content.len() > self.max_bytes {
                let excess = self.content.len() - self.max_bytes;
                let mut cut = excess;
                while cut < self.content.len() && !self.content.is_char_boundary(cut) {
                    cut += 1;
                }
                self.content.drain(..cut);
                self.truncated = true;
            }
        }
        if next_seq > self.last_seq {
            self.last_seq = next_seq;
        }
    }

    /// Returns the retained output text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.content
    }

    /// Returns `true` when no output has been buffered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    /// Returns whether older bytes had to be evicted due to the buffer cap.
    #[must_use]
    pub const fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Returns the last observed output sequence number.
    #[must_use]
    pub const fn last_seq(&self) -> u64 {
        self.last_seq
    }
}

/// Unsent user input draft preserved whenever delivery is blocked, cancelled, or Core is unavailable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInputDraft {
    /// Original unsent text.
    pub text: String,
    /// Diagnostic reason explaining why the draft was preserved.
    pub preserved_reason: Option<String>,
}

/// Full in-memory state of one Kova-owned Herdr session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    /// Ownership binding.
    pub binding: SessionBinding,
    /// Latest OSC 7501 lifecycle state.
    pub lifecycle: SessionLifecycle,
    /// Connectivity / liveness state of the bound terminal.
    pub availability: SessionAvailability,
    /// Cached terminal output preserved across worktree switches.
    pub output: OutputBuffer,
    /// Unsent input draft preserved on blocked / unavailable / cancelled sends.
    pub pending_draft: Option<PendingInputDraft>,
}

impl SessionRecord {
    /// Produces a lightweight snapshot of this session record.
    #[must_use]
    pub fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            binding: self.binding.clone(),
            lifecycle: self.lifecycle.clone(),
            availability: self.availability,
            output_len: self.output.as_str().len(),
            pending_draft: self.pending_draft.clone(),
        }
    }
}

/// Lightweight cloneable view of a Kova-owned session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Ownership binding.
    pub binding: SessionBinding,
    /// Current OSC 7501 lifecycle state.
    pub lifecycle: SessionLifecycle,
    /// Connectivity / liveness state.
    pub availability: SessionAvailability,
    /// Current byte length of the cached output buffer.
    pub output_len: usize,
    /// Preserved unsent draft, if any.
    pub pending_draft: Option<PendingInputDraft>,
}

/// Request to start a new Kova-owned session inside a specific worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartSessionRequest {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Owning worktree identity.
    pub worktree_id: WorktreeId,
    /// Physical worktree root (canonicalized and validated).
    pub worktree_root: PathBuf,
    /// Optional working directory inside `worktree_root` (defaults to `worktree_root`).
    pub cwd: Option<PathBuf>,
    /// Session type (`Shell` or `Agent`).
    pub kind: SessionKind,
    /// Structured `argv` for `Shell` launches (for `Agent`, `AgentProviderSpec::argv` is used).
    pub argv: Vec<String>,
    /// Minimal non-secret environment overrides.
    pub env_overrides: BTreeMap<String, String>,
    /// Optional human-readable terminal name.
    pub name: Option<String>,
}

/// Result of attempting to send input to a session without silently losing the user's draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// Input was delivered and confirmed by Core.
    Delivered,
    /// Wait check-in timed out (`Pending`, not success or failure); draft is preserved.
    PendingCheckIn {
        /// Always `true` when draft text was kept.
        draft_preserved: bool,
    },
    /// Terminal is `blocked` waiting for human review; input was not forced and draft is preserved.
    BlockedForHuman {
        /// Optional blocked category.
        kind: Option<BlockedKind>,
        /// Optional blocked prompt summary.
        summary: Option<String>,
        /// Always `true` when draft text was kept.
        draft_preserved: bool,
    },
    /// Send was rejected or Core was unavailable; draft preservation is reported explicitly.
    Rejected {
        /// Underlying boundary or protocol error.
        reason: HerdrError,
        /// `true` when unsent text was kept in `pending_draft`.
        draft_preserved: bool,
    },
}

/// Result of a `stop_interrupt` or `stop_kill_confirmed` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopOutcome {
    /// Interrupt or kill was accepted by Core.
    StopRequested,
    /// Stop could not be confirmed (e.g. Core unavailable or timeout); binding is retained.
    StopUnconfirmed {
        /// Human-readable explanation.
        reason: String,
    },
    /// Target process had already exited.
    AlreadyFinished,
}

/// Explicit user confirmation token required before invoking `terminal.kill`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KillConfirmation {
    /// Target Kova session identifier.
    pub session_id: SessionId,
    /// Exact qualified terminal address confirmed by the user.
    pub terminal_address: String,
}

/// Boundary, policy, and protocol errors returned by the Herdr adapter.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HerdrError {
    /// Herdr Core is not running, unreachable, or returned `unavailable`.
    #[error("Herdr Core unavailable: {reason}")]
    CoreUnavailable {
        /// Underlying transport or Core reason.
        reason: String,
    },
    /// Herdr Core protocol generation or capability set is incompatible.
    #[error(
        "Herdr Core incompatible (version={observed_version:?}, generation={observed_generation:?}): {reason}"
    )]
    IncompatibleCore {
        /// Observed Core version.
        observed_version: Option<String>,
        /// Observed protocol generation.
        observed_generation: Option<u32>,
        /// Reason for incompatibility.
        reason: String,
    },
    /// Requested RPC method is outside the confirmed Core contract (e.g. `terminal.split`, `agent.*`).
    #[error("unsupported Herdr Core operation `{method}`: {reason}")]
    UnsupportedOperation {
        /// Unsupported method name.
        method: String,
        /// Reason why the method is unsupported.
        reason: String,
    },
    /// Agent provider launch is blocked pending verified template/command mapping.
    #[error("agent provider `{provider}` is blocked: {reason}")]
    ProviderBlocked {
        /// Provider name.
        provider: String,
        /// Explanation of what verification is missing.
        reason: String,
    },
    /// Child environment isolation gate has not passed or an override variable is disallowed.
    #[error("environment isolation gate blocked launch: {reason}")]
    EnvIsolationFailed {
        /// Reason for failure.
        reason: String,
    },
    /// Operation attempted on an unknown, unowned, or mismatched-Core terminal.
    #[error("terminal ownership check failed: {reason}")]
    OwnershipDenied {
        /// Reason why ownership was denied.
        reason: String,
    },
    /// Terminal or requested `cwd` resolved outside the owning canonical worktree root.
    #[error("working directory `{observed_cwd}` is outside worktree root `{worktree_root}`")]
    CwdOutOfWorktree {
        /// Canonical worktree root.
        worktree_root: PathBuf,
        /// Observed or requested working directory.
        observed_cwd: PathBuf,
    },
    /// Invalid request parameters rejected locally or by Core (`invalid_params` / `config`).
    #[error("invalid Herdr request: {reason}")]
    InvalidRequest {
        /// Validation error message.
        reason: String,
    },
    /// Terminal name already exists in Core (`name_taken`).
    #[error("terminal name `{name}` is already taken")]
    NameConflict {
        /// Colliding terminal name.
        name: String,
    },
    /// Core failed to spawn the requested process (`spawn_failed`).
    #[error("failed to start terminal process: {reason}")]
    StartFailed {
        /// Underlying spawn error.
        reason: String,
    },
    /// Core rejected the requested template (`invalid_template`).
    #[error("unsupported Herdr template `{template}`")]
    UnsupportedTemplate {
        /// Rejected template name.
        template: String,
    },
    /// Target terminal address was not found in Core (`not_found`).
    #[error("terminal `{address}` was not found")]
    TerminalMissing {
        /// Missing terminal address.
        address: String,
    },
    /// Remote machine qualifier is unknown or unreachable (`machine_unknown`).
    #[error("remote machine `{machine}` is unavailable")]
    MachineUnavailable {
        /// Machine name or qualified target.
        machine: String,
    },
    /// Target terminal has already finished (`finished`).
    #[error("terminal `{address}` has already finished")]
    TerminalFinished {
        /// Finished terminal address.
        address: String,
    },
    /// Target terminal is blocked waiting for human intervention (`blocked`).
    #[error("terminal is blocked waiting for human intervention")]
    BlockedForHuman {
        /// Optional blocked category.
        kind: Option<BlockedKind>,
        /// Optional prompt summary.
        summary: Option<String>,
    },
    /// Expected OSC 7501 status did not match Core's current status (`status_mismatch`).
    #[error("terminal status mismatch: {reason}")]
    StatusMismatch {
        /// Diagnostic detail.
        reason: String,
    },
    /// Operation was cancelled (`cancelled`).
    #[error("Herdr operation cancelled: {reason}")]
    Cancelled {
        /// Cancellation detail.
        reason: String,
    },
    /// `terminal.wait` was invoked without a target (`needs_target`).
    #[error("Herdr operation requires a target: {reason}")]
    NeedsTarget {
        /// Detail.
        reason: String,
    },
    /// Streaming operation requires a framed connection (`needs_framed`).
    #[error("Herdr operation requires a framed connection: {reason}")]
    NeedsFramed {
        /// Detail.
        reason: String,
    },
    /// Explicit kill confirmation did not match the bound session/terminal.
    #[error("kill confirmation mismatch for session `{expected_session}` (`{expected_address}`)")]
    KillConfirmationMismatch {
        /// Expected session identifier.
        expected_session: SessionId,
        /// Expected qualified terminal address.
        expected_address: String,
    },
    /// Core returned malformed JSON or an invalid JSON-RPC envelope.
    #[error("malformed Herdr Core response: {reason}")]
    MalformedResponse {
        /// Parsing detail.
        reason: String,
    },
    /// Unrecognized Core protocol error.
    #[error("Herdr Core protocol error `{code}`: {message}")]
    ProtocolError {
        /// Raw Core error code.
        code: String,
        /// Error message.
        message: String,
    },
}
