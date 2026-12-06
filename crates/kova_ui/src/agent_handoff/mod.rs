//! Crash/Debug-to-Agent handoff (`KOVA-106`): single owner for Run failure and normal Debug
//! state payload assembly, secret redaction, and preview/confirmation UI state.
//!
//! Boundary invariants:
//! - `KOVA-104` only emits [`DebugStateHandoffRequest`]; all payload assembly, secret redaction,
//!   preview/confirmation, and Herdr delivery routing live exclusively in `KOVA-106`.
//! - Both [`HandoffMode::RunFailure`] and [`HandoffMode::DebugState`] target **only** the active
//!   `(ProjectId, WorktreeId)` agent.
//! - Environment values, command arguments, output logs, variable values, and DB credentials are
//!   redacted **before** preview rendering and **before** transmission.
//! - Delivery or validation errors keep the Run/Debug view intact and surface actionable messages.

pub mod redact;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use kova_core::{ProjectId, WorktreeId};

use crate::debugger::{DebugStateHandoffRequest, DebuggerModel, VariableRow};

pub use redact::{
    REDACTED_PLACEHOLDER, is_handoff_secret_env_key, redact_command_args, redact_env_map,
    redact_handoff_text,
};

/// Maximum number of trailing log lines included in a handoff payload.
pub const MAX_HANDOFF_LOG_LINES: usize = 80;

/// Maximum UTF-8 byte budget for the bounded log tail in a handoff payload.
pub const MAX_HANDOFF_LOG_BYTES: usize = 16_384;

/// Maximum number of trailing debug console lines included in a Debug State payload.
pub const MAX_DEBUG_CONSOLE_LINES: usize = 40;

/// Distinct action mode of a Crash/Debug-to-Agent handoff (`KOVA-106`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandoffMode {
    /// Run / Build / Test failure or crash handoff.
    RunFailure,
    /// Normal (non-crash) Debugger state handoff.
    DebugState,
}

impl HandoffMode {
    /// Human-readable title displayed in the preview/confirmation modal.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::RunFailure => "Send Run Failure to Agent",
            Self::DebugState => "Send Debug State to Agent",
        }
    }

    /// Short mode badge label distinguishing crash vs normal debug handoff.
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::RunFailure => "RUN FAILURE",
            Self::DebugState => "DEBUG STATE",
        }
    }
}

/// Raw Run/Build/Test failure input collected before redaction and payload assembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFailureInput {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Active worktree identity.
    pub worktree_id: WorktreeId,
    /// Project root directory.
    pub project_root: PathBuf,
    /// Active physical worktree root directory.
    pub worktree_root: PathBuf,
    /// Command or run profile name (e.g. `cargo test`, `Spring Boot: OrdersApp`).
    pub command_or_profile: String,
    /// Command arguments (redacted before preview/send).
    pub args: Vec<String>,
    /// Process exit code, when terminated normally with a status code.
    pub exit_code: Option<i32>,
    /// Terminating signal name (e.g. `SIGSEGV`, `SIGTERM`), when killed by signal.
    pub signal: Option<String>,
    /// Raw process output lines (bounded and redacted before preview/send).
    pub log_lines: Vec<String>,
    /// Active or configured worktree service port (`KOVA-105`), if known.
    pub port: Option<u16>,
    /// Process environment overrides (redacted before preview/send).
    pub env: BTreeMap<String, String>,
}

/// Stack frame metadata carried inside a Debug State handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffDebugFrame {
    /// DAP frame identifier.
    pub frame_id: i64,
    /// Method / frame display name.
    pub name: String,
    /// Source file path, if known.
    pub path: Option<PathBuf>,
    /// 1-based source line number.
    pub line: u32,
}

/// Variable entry carried inside a Debug State handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffDebugVariable {
    /// Variable or scope name.
    pub name: String,
    /// Redacted runtime value preview, when available.
    pub value: Option<String>,
    /// Optional runtime type name.
    pub type_name: Option<String>,
    /// Optional expression evaluating to this variable.
    pub evaluate_name: Option<String>,
}

/// Raw normal Debug State input collected before redaction and payload assembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugStateInput {
    /// Owning project identity.
    pub project_id: ProjectId,
    /// Active worktree identity.
    pub worktree_id: WorktreeId,
    /// Project root directory.
    pub project_root: PathBuf,
    /// Active physical worktree root directory.
    pub worktree_root: PathBuf,
    /// Active debug session identifier.
    pub session_id: u64,
    /// Selected thread identifier, if suspended.
    pub thread_id: Option<i64>,
    /// Selected source frame (execution point or user-selected stack frame).
    pub selected_source_frame: Option<HandoffDebugFrame>,
    /// User-selected stack frames.
    pub selected_frames: Vec<HandoffDebugFrame>,
    /// User-selected variables / scopes.
    pub selected_variables: Vec<HandoffDebugVariable>,
    /// Optional environment overrides (redacted before preview/send).
    pub env: BTreeMap<String, String>,
    /// Optional trailing debugger console output (bounded and redacted before preview/send).
    pub console_tail: Vec<String>,
}

impl DebugStateInput {
    /// Enriches a `KOVA-104` [`DebugStateHandoffRequest`] with runtime variable values and
    /// debugger console context from `debugger` for `KOVA-106` assembly.
    #[must_use]
    pub fn from_debugger_model(
        project_id: ProjectId,
        worktree_id: WorktreeId,
        project_root: PathBuf,
        worktree_root: PathBuf,
        debugger: &DebuggerModel,
        request: &DebugStateHandoffRequest,
    ) -> Self {
        let selected_frames: Vec<HandoffDebugFrame> = request
            .selected_frames
            .iter()
            .map(|frame| HandoffDebugFrame {
                frame_id: frame.frame_id,
                name: frame.name.clone(),
                path: frame.path.clone(),
                line: frame.line,
            })
            .collect();

        let selected_source_frame = selected_frames.first().cloned().or_else(|| {
            debugger.selected_frame().map(|frame| HandoffDebugFrame {
                frame_id: frame.id,
                name: frame.name.clone(),
                path: frame.path.clone(),
                line: frame.line,
            })
        });

        let selected_variables = request
            .selected_variables
            .iter()
            .map(|var_ref| {
                let value = debugger.variable_rows().iter().find_map(|row| match row {
                    VariableRow::Value { item, .. }
                        if item.name == var_ref.name
                            && item.reference == var_ref.variables_reference =>
                    {
                        Some(item.value.clone())
                    }
                    _ => None,
                });
                HandoffDebugVariable {
                    name: var_ref.name.clone(),
                    value,
                    type_name: var_ref.type_name.clone(),
                    evaluate_name: var_ref.evaluate_name.clone(),
                }
            })
            .collect();

        Self {
            project_id,
            worktree_id,
            project_root,
            worktree_root,
            session_id: request.session_id,
            thread_id: request.thread_id,
            selected_source_frame,
            selected_frames,
            selected_variables,
            env: BTreeMap::new(),
            console_tail: debugger.console().to_vec(),
        }
    }
}

/// Redacted, bounded Run Failure payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFailurePayload {
    /// Redacted command or profile label.
    pub command_or_profile: String,
    /// Redacted command arguments.
    pub args: Vec<String>,
    /// Exit code, if reported.
    pub exit_code: Option<i32>,
    /// Terminating signal, if reported.
    pub signal: Option<String>,
    /// Bounded, redacted trailing log lines.
    pub log_tail: Vec<String>,
    /// `true` when earlier log lines were omitted to fit the bounded tail budget.
    pub log_truncated: bool,
    /// Project root directory.
    pub project_root: PathBuf,
    /// Physical worktree root directory.
    pub worktree_root: PathBuf,
    /// Listening or configured port (`KOVA-105`), if known.
    pub port: Option<u16>,
    /// Redacted environment variables.
    pub env: BTreeMap<String, String>,
}

/// Redacted, bounded normal Debug State payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugStatePayload {
    /// Debug session identifier.
    pub session_id: u64,
    /// Selected thread identifier, if suspended.
    pub thread_id: Option<i64>,
    /// Selected source frame.
    pub selected_source_frame: Option<HandoffDebugFrame>,
    /// User-selected stack frames.
    pub selected_frames: Vec<HandoffDebugFrame>,
    /// User-selected variables with redacted values.
    pub selected_variables: Vec<HandoffDebugVariable>,
    /// Project root directory.
    pub project_root: PathBuf,
    /// Physical worktree root directory.
    pub worktree_root: PathBuf,
    /// Redacted environment variables.
    pub env: BTreeMap<String, String>,
    /// Bounded, redacted debug console lines.
    pub console_tail: Vec<String>,
    /// `true` when earlier console lines were omitted.
    pub console_truncated: bool,
}

/// Mode-specific structured payload inside [`HandoffPayload`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffPayloadKind {
    /// Crash / Run / Build / Test failure payload.
    RunFailure(RunFailurePayload),
    /// Normal (non-crash) Debug state payload.
    DebugState(DebugStatePayload),
}

/// Fully redacted, preview-ready Crash/Debug-to-Agent handoff payload (`KOVA-106`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffPayload {
    /// Owning project identity (must match active project on delivery).
    pub project_id: ProjectId,
    /// Target worktree identity (must match active worktree on delivery).
    pub worktree_id: WorktreeId,
    /// Distinct handoff mode (`RunFailure` vs `DebugState`).
    pub mode: HandoffMode,
    /// Structured mode-specific redacted payload.
    pub kind: HandoffPayloadKind,
    /// Fully redacted prompt text shown in the preview modal and sent to Herdr on confirmation.
    pub formatted_prompt: String,
    /// Total number of secret redactions applied during assembly.
    pub redaction_count: usize,
}

impl HandoffPayload {
    /// Assembles, bounds, and redacts a [`HandoffMode::RunFailure`] payload.
    #[must_use]
    pub fn assemble_run_failure(input: &RunFailureInput) -> Self {
        let mut redactions = 0usize;

        let (command_or_profile, c_n) = redact_handoff_text(&input.command_or_profile);
        redactions += c_n;

        let (args, a_n) = redact_command_args(&input.args);
        redactions += a_n;

        let (env, e_n) = redact_env_map(&input.env);
        redactions += e_n;

        let (bounded_raw, log_truncated) = bound_log_tail(
            &input.log_lines,
            MAX_HANDOFF_LOG_LINES,
            MAX_HANDOFF_LOG_BYTES,
        );
        let mut log_tail = Vec::with_capacity(bounded_raw.len());
        for line in bounded_raw {
            let (clean, n) = redact_handoff_text(&line);
            redactions += n;
            log_tail.push(clean);
        }

        let payload = RunFailurePayload {
            command_or_profile,
            args,
            exit_code: input.exit_code,
            signal: input.signal.clone(),
            log_tail,
            log_truncated,
            project_root: input.project_root.clone(),
            worktree_root: input.worktree_root.clone(),
            port: input.port,
            env,
        };

        let raw_prompt = format_run_failure_prompt(&input.worktree_id, &payload);
        let (formatted_prompt, final_n) = redact_handoff_text(&raw_prompt);
        redactions += final_n;

        Self {
            project_id: input.project_id.clone(),
            worktree_id: input.worktree_id.clone(),
            mode: HandoffMode::RunFailure,
            kind: HandoffPayloadKind::RunFailure(payload),
            formatted_prompt,
            redaction_count: redactions,
        }
    }

    /// Assembles, bounds, and redacts a [`HandoffMode::DebugState`] payload.
    #[must_use]
    pub fn assemble_debug_state(input: &DebugStateInput) -> Self {
        let mut redactions = 0usize;

        let (env, e_n) = redact_env_map(&input.env);
        redactions += e_n;

        let selected_source_frame = input.selected_source_frame.as_ref().map(|frame| {
            let (name, n) = redact_handoff_text(&frame.name);
            redactions += n;
            HandoffDebugFrame {
                frame_id: frame.frame_id,
                name,
                path: frame.path.clone(),
                line: frame.line,
            }
        });

        let selected_frames = input
            .selected_frames
            .iter()
            .map(|frame| {
                let (name, n) = redact_handoff_text(&frame.name);
                redactions += n;
                HandoffDebugFrame {
                    frame_id: frame.frame_id,
                    name,
                    path: frame.path.clone(),
                    line: frame.line,
                }
            })
            .collect();

        let selected_variables = input
            .selected_variables
            .iter()
            .map(|var| {
                let value = var.value.as_ref().map(|raw_val| {
                    if is_handoff_secret_env_key(&var.name) {
                        if !raw_val.is_empty() && raw_val != REDACTED_PLACEHOLDER {
                            redactions += 1;
                        }
                        REDACTED_PLACEHOLDER.to_owned()
                    } else {
                        let (clean, n) = redact_handoff_text(raw_val);
                        redactions += n;
                        clean
                    }
                });
                let evaluate_name = var.evaluate_name.as_ref().map(|expr| {
                    let (clean, n) = redact_handoff_text(expr);
                    redactions += n;
                    clean
                });
                HandoffDebugVariable {
                    name: var.name.clone(),
                    value,
                    type_name: var.type_name.clone(),
                    evaluate_name,
                }
            })
            .collect();

        let (bounded_console, console_truncated) = bound_log_tail(
            &input.console_tail,
            MAX_DEBUG_CONSOLE_LINES,
            MAX_HANDOFF_LOG_BYTES / 2,
        );
        let mut console_tail = Vec::with_capacity(bounded_console.len());
        for line in bounded_console {
            let (clean, n) = redact_handoff_text(&line);
            redactions += n;
            console_tail.push(clean);
        }

        let payload = DebugStatePayload {
            session_id: input.session_id,
            thread_id: input.thread_id,
            selected_source_frame,
            selected_frames,
            selected_variables,
            project_root: input.project_root.clone(),
            worktree_root: input.worktree_root.clone(),
            env,
            console_tail,
            console_truncated,
        };

        let raw_prompt = format_debug_state_prompt(&input.worktree_id, &payload);
        let (formatted_prompt, final_n) = redact_handoff_text(&raw_prompt);
        redactions += final_n;

        Self {
            project_id: input.project_id.clone(),
            worktree_id: input.worktree_id.clone(),
            mode: HandoffMode::DebugState,
            kind: HandoffPayloadKind::DebugState(payload),
            formatted_prompt,
            redaction_count: redactions,
        }
    }
}

/// Confirmed handoff command emitted to the host (`kova_app`) only after explicit user confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHandoffCommand {
    /// Fully redacted payload targeting the active worktree agent.
    pub payload: HandoffPayload,
}

/// Host callback delivering confirmed [`AgentHandoffCommand`]s to the active worktree agent.
pub type AgentHandoffSink = Arc<dyn Fn(AgentHandoffCommand) + Send + Sync>;

/// Result reported back from `kova_app` after attempting to deliver a handoff payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHandoffResult {
    /// Target project identity.
    pub project_id: ProjectId,
    /// Target worktree identity.
    pub worktree_id: WorktreeId,
    /// Handoff mode.
    pub mode: HandoffMode,
    /// `true` when Herdr accepted the prompt for the active worktree agent.
    pub succeeded: bool,
    /// Session ID of the receiving agent, when delivery succeeded.
    pub target_session_id: Option<String>,
    /// Redacted status or actionable error message.
    pub message: String,
}

/// Outcome of feeding a key press to [`AgentHandoffModalModel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentHandoffKeyOutcome {
    /// Dismiss the preview modal without sending.
    Cancel,
    /// User confirmed delivery; emit the command to `kova_app`.
    Confirm(Box<AgentHandoffCommand>),
    /// Key was consumed by the modal.
    Consumed,
    /// Key was ignored.
    Ignored,
}

/// Headless preview/confirmation modal state for Crash/Debug-to-Agent handoff (`KOVA-106`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentHandoffModalModel {
    payload: Option<HandoffPayload>,
    target_agent_label: Option<String>,
    error_message: Option<String>,
    sending: bool,
}

impl AgentHandoffModalModel {
    /// Creates a closed handoff modal.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            payload: None,
            target_agent_label: None,
            error_message: None,
            sending: false,
        }
    }

    /// Whether the preview/confirmation modal is currently open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.payload.is_some()
    }

    /// Redacted payload currently being previewed.
    #[must_use]
    pub const fn payload(&self) -> Option<&HandoffPayload> {
        self.payload.as_ref()
    }

    /// Display label of the target active worktree agent, if known.
    #[must_use]
    pub fn target_agent_label(&self) -> Option<&str> {
        self.target_agent_label.as_deref()
    }

    /// Actionable redacted error message from the last failed delivery attempt, if any.
    #[must_use]
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// Whether a confirmed delivery is currently in flight.
    #[must_use]
    pub const fn is_sending(&self) -> bool {
        self.sending
    }

    /// Opens the preview/confirmation modal with a redacted [`HandoffPayload`].
    pub fn open_preview(&mut self, payload: HandoffPayload, target_agent_label: Option<String>) {
        self.payload = Some(payload);
        self.target_agent_label = target_agent_label;
        self.error_message = None;
        self.sending = false;
    }

    /// Cancels and closes the modal without mutating any Run/Debug state.
    pub fn cancel(&mut self) {
        self.payload = None;
        self.target_agent_label = None;
        self.error_message = None;
        self.sending = false;
    }

    /// Confirms delivery of the previewed payload and produces an [`AgentHandoffCommand`].
    pub fn confirm(&mut self) -> Option<AgentHandoffCommand> {
        if self.sending {
            return None;
        }
        let payload = self.payload.clone()?;
        self.error_message = None;
        self.sending = true;
        Some(AgentHandoffCommand { payload })
    }

    /// Applies the host delivery result. Closes on success; preserves the modal with an actionable
    /// redacted error on failure.
    pub fn apply_result(&mut self, result: &AgentHandoffResult) {
        self.sending = false;
        if result.succeeded {
            self.payload = None;
            self.target_agent_label = None;
            self.error_message = None;
        } else {
            let (redacted_msg, _) = redact_handoff_text(&result.message);
            self.error_message = Some(redacted_msg);
        }
    }

    /// Handles a key name inside the modal (`escape` cancels, `enter` confirms).
    pub fn handle_key(&mut self, key: &str) -> AgentHandoffKeyOutcome {
        if !self.is_open() {
            return AgentHandoffKeyOutcome::Ignored;
        }
        match key {
            "escape" => {
                self.cancel();
                AgentHandoffKeyOutcome::Cancel
            }
            "enter" => self
                .confirm()
                .map_or(AgentHandoffKeyOutcome::Consumed, |cmd| {
                    AgentHandoffKeyOutcome::Confirm(Box::new(cmd))
                }),
            _ => AgentHandoffKeyOutcome::Consumed,
        }
    }
}

/// Keeps only the trailing lines fitting within `max_lines` and `max_bytes`.
///
/// Returns `(tail_lines, was_truncated)`.
#[must_use]
pub fn bound_log_tail(lines: &[String], max_lines: usize, max_bytes: usize) -> (Vec<String>, bool) {
    if lines.is_empty() || max_lines == 0 || max_bytes == 0 {
        return (Vec::new(), !lines.is_empty());
    }

    let start_by_count = lines.len().saturating_sub(max_lines);
    let slice = &lines[start_by_count..];
    let mut truncated = start_by_count > 0;

    let mut selected_rev = Vec::with_capacity(slice.len());
    let mut used_bytes = 0usize;

    for line in slice.iter().rev() {
        let line_bytes = line.len().saturating_add(1);
        if used_bytes.saturating_add(line_bytes) > max_bytes {
            if selected_rev.is_empty() {
                // Single trailing line exceeds max_bytes: take its trailing UTF-8 valid slice.
                let tail = truncate_utf8_tail(line, max_bytes);
                selected_rev.push(tail);
            }
            truncated = true;
            break;
        }
        used_bytes += line_bytes;
        selected_rev.push(line.clone());
    }

    selected_rev.reverse();
    (selected_rev, truncated)
}

fn truncate_utf8_tail(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_owned();
    }
    let mut start = line.len().saturating_sub(max_bytes);
    while start < line.len() && !line.is_char_boundary(start) {
        start += 1;
    }
    line[start..].to_owned()
}

fn format_run_failure_prompt(worktree_id: &WorktreeId, p: &RunFailurePayload) -> String {
    let mut out = String::with_capacity(512);
    let _ = writeln!(out, "## Run Failure Handoff");
    let _ = writeln!(out, "- Worktree: `{worktree_id}`");
    let _ = writeln!(out, "- Project root: `{}`", p.project_root.display());
    let _ = writeln!(out, "- Worktree root: `{}`", p.worktree_root.display());
    let _ = writeln!(out, "- Command/Profile: `{}`", p.command_or_profile);
    if !p.args.is_empty() {
        let _ = writeln!(out, "- Args: `{}`", p.args.join(" "));
    }
    match (p.exit_code, p.signal.as_deref()) {
        (Some(code), Some(sig)) => {
            let _ = writeln!(out, "- Exit status: code `{code}` (signal `{sig}`)");
        }
        (Some(code), None) => {
            let _ = writeln!(out, "- Exit status: code `{code}`");
        }
        (None, Some(sig)) => {
            let _ = writeln!(out, "- Exit status: signal `{sig}`");
        }
        (None, None) => {
            let _ = writeln!(out, "- Exit status: unknown");
        }
    }
    if let Some(port) = p.port {
        let _ = writeln!(out, "- Port: `{port}`");
    }
    if !p.env.is_empty() {
        let _ = writeln!(out, "- Environment (redacted):");
        for (k, v) in &p.env {
            let _ = writeln!(out, "  - `{k}={v}`");
        }
    }
    if !p.log_tail.is_empty() {
        let _ = writeln!(out);
        if p.log_truncated {
            let _ = writeln!(out, "### Bounded Log Tail (truncated)");
        } else {
            let _ = writeln!(out, "### Bounded Log Tail");
        }
        let _ = writeln!(out, "```text");
        for line in &p.log_tail {
            let _ = writeln!(out, "{line}");
        }
        let _ = writeln!(out, "```");
    }
    out
}

fn format_debug_state_prompt(worktree_id: &WorktreeId, p: &DebugStatePayload) -> String {
    let mut out = String::with_capacity(512);
    let _ = writeln!(out, "## Debug State Handoff");
    let _ = writeln!(out, "- Worktree: `{worktree_id}`");
    let _ = writeln!(out, "- Project root: `{}`", p.project_root.display());
    let _ = writeln!(out, "- Worktree root: `{}`", p.worktree_root.display());
    let _ = writeln!(out, "- Session: `{}`", p.session_id);
    if let Some(tid) = p.thread_id {
        let _ = writeln!(out, "- Thread: `{tid}`");
    }
    if let Some(frame) = &p.selected_source_frame {
        let loc = frame.path.as_ref().map_or_else(
            || "<unknown>".to_owned(),
            |path| format!("{}:{}", path.display(), frame.line),
        );
        let _ = writeln!(out, "- Selected source frame: `{}` at `{loc}`", frame.name);
    }
    if !p.selected_frames.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "### Selected Frames");
        for frame in &p.selected_frames {
            let loc = frame.path.as_ref().map_or_else(
                || format!("line {}", frame.line),
                |path| format!("{}:{}", path.display(), frame.line),
            );
            let _ = writeln!(out, "- `{}` (`{loc}`)", frame.name);
        }
    }
    if !p.selected_variables.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "### Selected Variables");
        for var in &p.selected_variables {
            let ty = var
                .type_name
                .as_deref()
                .map_or(String::new(), |t| format!(" ({t})"));
            let val = var.value.as_deref().unwrap_or("<unavailable>");
            let _ = writeln!(out, "- `{}`{ty} = `{val}`", var.name);
        }
    }
    if !p.env.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "### Environment (redacted)");
        for (k, v) in &p.env {
            let _ = writeln!(out, "- `{k}={v}`");
        }
    }
    if !p.console_tail.is_empty() {
        let _ = writeln!(out);
        if p.console_truncated {
            let _ = writeln!(out, "### Debug Console Tail (truncated)");
        } else {
            let _ = writeln!(out, "### Debug Console Tail");
        }
        let _ = writeln!(out, "```text");
        for line in &p.console_tail {
            let _ = writeln!(out, "{line}");
        }
        let _ = writeln!(out, "```");
    }
    out
}
