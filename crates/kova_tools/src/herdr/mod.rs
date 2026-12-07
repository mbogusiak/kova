//! Headless Herdr Core adapter and per-worktree `Agent`/`Shell` session management (`KOVA-102`).
//!
//! Strictly implements the confirmed Herdr Core `0.1.23` contract documented in
//! `docs/adr/ADR-KOVA-101-herdr-core-contract.md`:
//! - Only confirmed RPC operations (`hello`, `rpc.discover`, `terminal.list/run/get/read/send/keys/wait/interrupt/kill`, `events.subscribe`).
//! - Bindings keyed by Kova `ProjectId` + `WorktreeId` + qualified `CoreIdentity`/`address` with
//!   canonical `worktree_root` and `cwd` validation.
//! - Zero UI dependency (Headless Core, `KOVA-003`) and zero registration of Run/Test/Debug child
//!   processes.

pub mod adapter;
pub mod hibernation;
pub mod manager;
pub mod model;
pub mod policy;
pub mod protocol;
pub mod transport;

pub use adapter::HerdrAdapter;
pub use hibernation::{
    ExplicitSuspendConfirmation, InteractiveHibernationOutcome, InteractiveSessionGuard,
    InteractiveSessionKind, InteractiveSessionPolicyConfig, InteractiveSessionState,
    InteractiveSuspendPolicy, TrackedInteractiveSession,
};
pub use manager::{HerdrSessionManager, LABEL_PROJECT_ID, LABEL_SESSION_KIND, LABEL_WORKTREE_ID};
pub use model::{
    AgentProviderKind, AgentProviderSpec, BlockedKind, CoreAvailability, CoreCapabilities,
    CoreIdentity, DEFAULT_OUTPUT_BUFFER_MAX_BYTES, HerdrError, KillConfirmation, OutputBuffer,
    PendingInputDraft, QualifiedTerminalRef, SendOutcome, SessionAvailability, SessionBinding,
    SessionId, SessionKind, SessionLifecycle, SessionRecord, SessionSnapshot, StartSessionRequest,
    StopOutcome,
};
pub use policy::{
    EnvIsolationPolicy, EnvIsolationStatus, ValidatedStartParams, qualify_summary_address,
    validate_binding_ownership, validate_kill_confirmation, validate_start_policy,
    validate_worktree_cwd,
};
pub use protocol::{
    CoreErrorCode, CoreEventEnvelope, DiscoverResult, EventsSubscribeParams, EventsSubscribeResult,
    FirstMessageReport, HelloParams, HelloResult, JSONRPC_VERSION, JsonRpcErrorObject,
    JsonRpcRequest, JsonRpcResponse, METHOD_EVENTS_SUBSCRIBE, METHOD_HELLO, METHOD_RPC_DISCOVER,
    METHOD_TERMINAL_GET, METHOD_TERMINAL_INTERRUPT, METHOD_TERMINAL_KEYS, METHOD_TERMINAL_KILL,
    METHOD_TERMINAL_LIST, METHOD_TERMINAL_READ, METHOD_TERMINAL_RUN, METHOD_TERMINAL_SEND,
    METHOD_TERMINAL_WAIT, OscStatusReport, REQUIRED_CORE_METHODS, SUPPORTED_PROTOCOL_GENERATION,
    TerminalGetParams, TerminalGetResult, TerminalInterruptParams, TerminalInterruptResult,
    TerminalKeysParams, TerminalKeysResult, TerminalKillParams, TerminalKillResult,
    TerminalListParams, TerminalListResult, TerminalReadParams, TerminalReadResult,
    TerminalRunParams, TerminalRunResult, TerminalSendParams, TerminalSendResult, TerminalSummary,
    TerminalWaitParams, TerminalWaitResult, is_unsupported_contract_method,
};
pub use transport::{
    DEFAULT_RPC_TIMEOUT, HerdrTransport, LocalCliTransport, LocalCliTransportConfig,
    TransportFuture, UnavailableTransport,
};
