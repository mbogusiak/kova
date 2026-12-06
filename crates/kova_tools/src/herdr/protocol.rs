//! Wire-level JSON-RPC 2.0 contract for Herdr Core (`0.1.23`, ADR KOVA-101).
//!
//! Only confirmed Core methods are defined here. Undocumented or unsupported methods such as
//! `terminal.split`, `agent.*`, `terminal.keep`, and `outlive_parent` are intentionally excluded.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// JSON-RPC protocol version string.
pub const JSONRPC_VERSION: &str = "2.0";

/// Default confirmed Herdr Core protocol generation targeted by this adapter.
pub const SUPPORTED_PROTOCOL_GENERATION: u32 = 1;

/// Confirmed Core handshake method.
pub const METHOD_HELLO: &str = "hello";
/// Confirmed `OpenRPC` capability discovery method.
pub const METHOD_RPC_DISCOVER: &str = "rpc.discover";
/// Confirmed terminal listing method.
pub const METHOD_TERMINAL_LIST: &str = "terminal.list";
/// Confirmed terminal launch method.
pub const METHOD_TERMINAL_RUN: &str = "terminal.run";
/// Confirmed single-terminal inspection method.
pub const METHOD_TERMINAL_GET: &str = "terminal.get";
/// Confirmed terminal output reading method.
pub const METHOD_TERMINAL_READ: &str = "terminal.read";
/// Confirmed terminal text sending method (never uses `force`).
pub const METHOD_TERMINAL_SEND: &str = "terminal.send";
/// Confirmed terminal key sequence sending method.
pub const METHOD_TERMINAL_KEYS: &str = "terminal.keys";
/// Confirmed terminal wait/check-in method.
pub const METHOD_TERMINAL_WAIT: &str = "terminal.wait";
/// Confirmed non-escalating interrupt method.
pub const METHOD_TERMINAL_INTERRUPT: &str = "terminal.interrupt";
/// Confirmed destructive kill method (requires explicit confirmation).
pub const METHOD_TERMINAL_KILL: &str = "terminal.kill";
/// Confirmed event subscription / snapshot method.
pub const METHOD_EVENTS_SUBSCRIBE: &str = "events.subscribe";

/// Methods that must be exposed by `rpc.discover` for Kova's adapter to operate.
pub const REQUIRED_CORE_METHODS: &[&str] = &[
    METHOD_TERMINAL_LIST,
    METHOD_TERMINAL_RUN,
    METHOD_TERMINAL_GET,
    METHOD_TERMINAL_READ,
    METHOD_TERMINAL_SEND,
    METHOD_TERMINAL_INTERRUPT,
    METHOD_TERMINAL_KILL,
    METHOD_EVENTS_SUBSCRIBE,
];

/// Returns `true` when `method` is explicitly outside the confirmed Herdr Core contract
/// (for example `terminal.split`, `agent.*`, or `terminal.keep`).
#[must_use]
pub fn is_unsupported_contract_method(method: &str) -> bool {
    method == "terminal.split"
        || method == "terminal.keep"
        || method.starts_with("agent.")
        || !matches!(
            method,
            METHOD_HELLO
                | METHOD_RPC_DISCOVER
                | METHOD_TERMINAL_LIST
                | METHOD_TERMINAL_RUN
                | METHOD_TERMINAL_GET
                | METHOD_TERMINAL_READ
                | METHOD_TERMINAL_SEND
                | METHOD_TERMINAL_KEYS
                | METHOD_TERMINAL_WAIT
                | METHOD_TERMINAL_INTERRUPT
                | METHOD_TERMINAL_KILL
                | METHOD_EVENTS_SUBSCRIBE
        )
}

/// JSON-RPC 2.0 request envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// Monotonic request identifier.
    pub id: u64,
    /// Target RPC method name.
    pub method: String,
    /// Structured JSON parameter payload.
    pub params: Value,
}

impl JsonRpcRequest {
    /// Constructs a new JSON-RPC 2.0 request envelope.
    #[must_use]
    pub fn new(id: u64, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 error object returned by Herdr Core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcErrorObject {
    /// Numeric JSON-RPC error code.
    pub code: i64,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured error details (often carrying Core error code string).
    #[serde(default)]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 response envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    /// Protocol version string (expected `"2.0"`).
    pub jsonrpc: String,
    /// Correlated request identifier, when present.
    #[serde(default)]
    pub id: Option<u64>,
    /// Successful result payload.
    #[serde(default)]
    pub result: Option<Value>,
    /// Error payload on failure.
    #[serde(default)]
    pub error: Option<JsonRpcErrorObject>,
}

impl JsonRpcResponse {
    /// Builds a successful JSON-RPC 2.0 response envelope.
    #[must_use]
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    /// Builds an error JSON-RPC 2.0 response envelope with a typed Core error code.
    #[must_use]
    pub fn err(id: u64, code: i64, core_code: &str, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(id),
            result: None,
            error: Some(JsonRpcErrorObject {
                code,
                message: message.into(),
                data: Some(serde_json::json!({ "code": core_code })),
            }),
        }
    }
}

/// Documented Herdr Core 0.1.23 error codes from ADR KOVA-101.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreErrorCode {
    /// Protocol generation mismatch (`unsupported_generation`).
    UnsupportedGeneration,
    /// Malformed or rejected method parameters (`invalid_params`).
    InvalidParams,
    /// Terminal name already taken (`name_taken`).
    NameTaken,
    /// OS process failed to spawn (`spawn_failed`).
    SpawnFailed,
    /// Core or subsystem temporarily unavailable (`unavailable`).
    Unavailable,
    /// Requested template does not exist or is invalid (`invalid_template`).
    InvalidTemplate,
    /// Target terminal address not found (`not_found`).
    NotFound,
    /// Remote machine qualifier is unknown or unreachable (`machine_unknown`).
    MachineUnknown,
    /// Core configuration error (`config`).
    Config,
    /// Target terminal has already finished (`finished`).
    Finished,
    /// Target terminal is blocked waiting for human intervention (`blocked`).
    Blocked,
    /// Expected OSC 7501 status did not match observed status (`status_mismatch`).
    StatusMismatch,
    /// Operation was cancelled before completion (`cancelled`).
    Cancelled,
    /// `terminal.wait` requires a target (`needs_target`).
    NeedsTarget,
    /// Operation requires a framed streaming connection (`needs_framed`).
    NeedsFramed,
    /// Any other unrecognized Core error code string.
    Unknown(String),
}

impl CoreErrorCode {
    /// Parses a Core error code from a JSON-RPC error object.
    #[must_use]
    pub fn from_rpc_error(error: &JsonRpcErrorObject) -> Self {
        let raw = error
            .data
            .as_ref()
            .and_then(|data| {
                data.as_str().or_else(|| {
                    data.get("code")
                        .or_else(|| data.get("error"))
                        .and_then(Value::as_str)
                })
            })
            .unwrap_or(error.message.as_str());

        Self::parse_token(raw)
    }

    /// Parses a canonical Core error token string.
    #[must_use]
    pub fn parse_token(token: &str) -> Self {
        let normalized = token.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "unsupported_generation" => Self::UnsupportedGeneration,
            "invalid_params" => Self::InvalidParams,
            "name_taken" => Self::NameTaken,
            "spawn_failed" => Self::SpawnFailed,
            "unavailable" => Self::Unavailable,
            "invalid_template" => Self::InvalidTemplate,
            "not_found" => Self::NotFound,
            "machine_unknown" => Self::MachineUnknown,
            "config" => Self::Config,
            "finished" => Self::Finished,
            "blocked" => Self::Blocked,
            "status_mismatch" => Self::StatusMismatch,
            "cancelled" => Self::Cancelled,
            "needs_target" => Self::NeedsTarget,
            "needs_framed" => Self::NeedsFramed,
            _ => Self::Unknown(token.to_owned()),
        }
    }

    /// Returns the wire token string for diagnostics.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::UnsupportedGeneration => "unsupported_generation",
            Self::InvalidParams => "invalid_params",
            Self::NameTaken => "name_taken",
            Self::SpawnFailed => "spawn_failed",
            Self::Unavailable => "unavailable",
            Self::InvalidTemplate => "invalid_template",
            Self::NotFound => "not_found",
            Self::MachineUnknown => "machine_unknown",
            Self::Config => "config",
            Self::Finished => "finished",
            Self::Blocked => "blocked",
            Self::StatusMismatch => "status_mismatch",
            Self::Cancelled => "cancelled",
            Self::NeedsTarget => "needs_target",
            Self::NeedsFramed => "needs_framed",
            Self::Unknown(raw) => raw.as_str(),
        }
    }
}

/// Parameters for `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloParams {
    /// Client identifier (`"kova"`).
    pub client: String,
    /// Protocol generation expected by Kova.
    pub generation: u32,
}

/// Result returned by `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    /// Reported Herdr Core semantic version (e.g. `"0.1.23"`).
    pub version: String,
    /// Protocol generation reported by Core.
    pub generation: u32,
    /// Unique identifier of this Core instance.
    pub core_id: String,
    /// Optional remote machine qualifier when targeting a remote Core.
    #[serde(default)]
    pub machine: Option<String>,
}

/// Capability inventory extracted from `rpc.discover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverResult {
    /// Set of method names advertised by Core.
    pub methods: BTreeSet<String>,
}

impl DiscoverResult {
    /// Parses either `OpenRPC` (`{"methods": [{"name": "..."}]}`) or a plain string array
    /// (`{"methods": ["..."]}`).
    ///
    /// # Errors
    /// Returns a diagnostic string when `methods` is missing or malformed.
    pub fn from_json_value(value: &Value) -> Result<Self, String> {
        let Some(entries) = value.get("methods").and_then(Value::as_array) else {
            return Err("rpc.discover response missing `methods` array".to_owned());
        };
        let mut methods = BTreeSet::new();
        for entry in entries {
            if let Some(name) = entry.as_str() {
                methods.insert(name.to_owned());
            } else if let Some(name) = entry.get("name").and_then(Value::as_str) {
                methods.insert(name.to_owned());
            } else {
                return Err("rpc.discover contains a method entry without a name".to_owned());
            }
        }
        Ok(Self { methods })
    }
}

/// Program-reported OSC 7501 status payload (never inferred from terminal screen text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OscStatusReport {
    /// OSC 7501 state string (`idle`, `working`, `blocked`, `done`, `error`).
    pub state: String,
    /// Optional blocked kind (`permission`, `question`, `auth`).
    #[serde(default)]
    pub kind: Option<String>,
    /// Optional human-readable summary for blocked prompts.
    #[serde(default)]
    pub summary: Option<String>,
    /// Optional error message when `state == "error"`.
    #[serde(default)]
    pub message: Option<String>,
}

/// Summary of one live or finished terminal reported by Core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSummary {
    /// Terminal address (e.g. `"t7"` or `"machine/t7"`).
    pub address: String,
    /// Optional human-readable terminal name.
    #[serde(default)]
    pub name: Option<String>,
    /// Reported working directory of the terminal, when known.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Program-owned OSC 7501 status (`None` means unreported / `Unknown`).
    #[serde(default)]
    pub status: Option<OscStatusReport>,
    /// Whether the process inside the terminal has exited.
    #[serde(default)]
    pub finished: bool,
    /// Free-form discovery labels (never trusted as an authorization boundary).
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Optional machine qualifier reported by Core.
    #[serde(default)]
    pub machine: Option<String>,
}

/// Parameters for `terminal.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalListParams {
    /// Optional label filter hints.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Whether to include finished terminals.
    #[serde(default)]
    pub all: bool,
}

/// Result returned by `terminal.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalListResult {
    /// Observed terminals in Core's shared inventory.
    #[serde(default)]
    pub terminals: Vec<TerminalSummary>,
}

/// Parameters for `terminal.run`.
///
/// Intentionally uses structured `argv` and explicit `cwd`, and omits `outlive_parent` / `keep`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalRunParams {
    /// Structured command vector (never a shell command string).
    pub argv: Vec<String>,
    /// Explicit canonical working directory inside the worktree root.
    pub cwd: PathBuf,
    /// Minimal sanitized environment overrides (never IDE secrets).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Optional unique terminal name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Discovery-hint labels (e.g. `kova.project_id`, `kova.worktree_id`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Verified provider template name, when launching an `Agent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Optional initial task prompt for a verified template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_task: Option<String>,
}

/// Delivery status of a template's initial message returned by `terminal.run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstMessageReport {
    /// `true` only when Core confirmed the first message was sent.
    pub sent: bool,
    /// Optional reason when delivery is unconfirmed.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Result returned by `terminal.run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalRunResult {
    /// Assigned terminal address (local or machine-qualified).
    pub address: String,
    /// Assigned terminal name, if any.
    #[serde(default)]
    pub name: Option<String>,
    /// `true` when spawn wait timed out and Core may still finish spawning.
    #[serde(default)]
    pub spawn_pending: bool,
    /// Optional report for template initial message delivery.
    #[serde(default)]
    pub first_message: Option<FirstMessageReport>,
}

/// Parameters for `terminal.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalGetParams {
    /// Qualified terminal address.
    pub target: String,
}

/// Result returned by `terminal.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalGetResult {
    /// Live or finished terminal summary.
    pub terminal: TerminalSummary,
}

/// Parameters for `terminal.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalReadParams {
    /// Qualified terminal address.
    pub target: String,
    /// Optional cursor sequence number for incremental reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<u64>,
    /// Optional byte cap for returned output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
}

/// Result returned by `terminal.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalReadResult {
    /// UTF-8 terminal output chunk.
    #[serde(default)]
    pub output: String,
    /// Next sequence cursor for subsequent incremental reads.
    #[serde(default)]
    pub next_seq: u64,
    /// Whether older bytes were truncated by Core.
    #[serde(default)]
    pub truncated: bool,
    /// Whether the process has finished.
    #[serde(default)]
    pub finished: bool,
}

/// Parameters for `terminal.send`.
///
/// By design this struct contains **no `force` field**, making it impossible for the adapter to
/// serialize `force: true` and bypass a `blocked` permission prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSendParams {
    /// Qualified terminal address.
    pub target: String,
    /// Input text to deliver.
    pub text: String,
    /// Optional wait check-in timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// Optional expected OSC 7501 status precondition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_status: Option<String>,
}

/// Result returned by `terminal.send`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSendResult {
    /// Whether Core confirmed delivery.
    #[serde(default)]
    pub delivered: bool,
    /// Whether an optional wait check-in timed out (`Pending`, not success or failure).
    #[serde(default)]
    pub timed_out: bool,
    /// Latest observed OSC 7501 status, if any.
    #[serde(default)]
    pub status: Option<OscStatusReport>,
}

/// Parameters for `terminal.keys`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalKeysParams {
    /// Qualified terminal address.
    pub target: String,
    /// Key names/sequences to transmit.
    pub keys: Vec<String>,
}

/// Result returned by `terminal.keys`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalKeysResult {
    /// Whether Core confirmed delivery.
    #[serde(default)]
    pub delivered: bool,
}

/// Parameters for `terminal.wait`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalWaitParams {
    /// Qualified terminal address.
    pub target: String,
    /// Optional check-in timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Result returned by `terminal.wait`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalWaitResult {
    /// `false` on timeout check-in; `true` when the terminal exited.
    #[serde(default)]
    pub ended: bool,
    /// Current OSC 7501 status at check-in or exit.
    #[serde(default)]
    pub status: Option<OscStatusReport>,
}

/// Parameters for `terminal.interrupt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalInterruptParams {
    /// Qualified terminal address.
    pub target: String,
    /// Optional observation timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Result returned by `terminal.interrupt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalInterruptResult {
    /// Whether Core dispatched Esc / Ctrl+C.
    #[serde(default)]
    pub requested: bool,
    /// Whether Core observed the process react within `timeout_ms`.
    #[serde(default)]
    pub confirmed: bool,
    /// Latest observed OSC 7501 status.
    #[serde(default)]
    pub status: Option<OscStatusReport>,
}

/// Parameters for `terminal.kill`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalKillParams {
    /// Qualified terminal address.
    pub target: String,
}

/// Result returned by `terminal.kill`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalKillResult {
    /// Whether Core terminated the process.
    #[serde(default)]
    pub killed: bool,
}

/// Parameters for `events.subscribe`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsSubscribeParams {
    /// Optional single target filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Optional last observed sequence cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<u64>,
}

/// One ordered event delivered by `events.subscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoreEventEnvelope {
    /// Full or resynchronized snapshot of terminal summaries.
    Snapshot {
        /// Current terminals known to Core.
        terminals: Vec<TerminalSummary>,
    },
    /// OSC 7501 status transition for one terminal.
    StatusChanged {
        /// Terminal address.
        target: String,
        /// New OSC 7501 status (`None` clears to `Unknown`).
        status: Option<OscStatusReport>,
    },
    /// Output chunk appended to one terminal.
    Output {
        /// Terminal address.
        target: String,
        /// Output text chunk.
        chunk: String,
        /// Monotonic output sequence number.
        seq: u64,
    },
    /// Process exited.
    Finished {
        /// Terminal address.
        target: String,
        /// Exit code when available.
        #[serde(default)]
        exit_code: Option<i32>,
    },
    /// Liveness heartbeat.
    Heartbeat,
    /// Event stream gap requiring a resnapshot of existing bindings.
    Missed {
        /// First sequence number that was missed.
        expected_seq: u64,
        /// Latest available sequence number.
        current_seq: u64,
    },
}

/// Result returned by `events.subscribe`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsSubscribeResult {
    /// Ordered events returned by Core.
    #[serde(default)]
    pub events: Vec<CoreEventEnvelope>,
    /// Cursor for subsequent subscription polls.
    #[serde(default)]
    pub next_seq: u64,
}
