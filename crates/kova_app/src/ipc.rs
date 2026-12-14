//! Local IPC server and client over a Unix Domain Socket (`~/.cache/kova/kova.sock`, `KOVA-142`).
//!
//! Powers single-instance CLI commands (`kova <path:line:col>`, `kova diff`, `kova notify`,
//! `kova status`) and will serve as the live bridge for `kova mcp` (`KOVA-144`).

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::AppEvent;

/// Environment variable pointing to the active Kova IPC socket (injected into PTY terminals).
pub const KOVA_SOCKET_ENV: &str = "KOVA_SOCKET";
/// Environment variable holding the active project root (injected into PTY terminals).
pub const KOVA_PROJECT_ROOT_ENV: &str = "KOVA_PROJECT_ROOT";
/// Environment variable holding the active worktree identifier (injected into PTY terminals).
pub const KOVA_WORKTREE_ID_ENV: &str = "KOVA_WORKTREE_ID";

/// Client connect / read / write timeout for local IPC calls.
const IPC_CLIENT_TIMEOUT: Duration = Duration::from_secs(2);

/// Request sent from the `kova` CLI or `kova mcp` bridge to a running Kova IDE instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum IpcRequest {
    /// Health check verifying that a live Kova process owns the socket.
    Ping,
    /// Open a file or project directory in the running Kova window.
    Open {
        /// Absolute path to the file or project directory.
        path: PathBuf,
        /// Optional 1-based line number.
        line: Option<usize>,
        /// Optional 1-based column number.
        column: Option<usize>,
    },
    /// Open the Git diff view for an optional file path (or the active file).
    Diff {
        /// Optional path to diff; when `None`, diffs the active file or opens Git changes.
        path: Option<PathBuf>,
    },
    /// Explicitly raise an agent attention notification in the IDE (ideal for CLI hooks).
    Notify {
        /// Short human-readable reason (for example `"Waiting for migration approval"`).
        message: String,
        /// Optional project root from `KOVA_PROJECT_ROOT`.
        project_root: Option<PathBuf>,
        /// Optional worktree id from `KOVA_WORKTREE_ID`.
        worktree_id: Option<String>,
    },
    /// Query live workspace status (active project, worktree, tabs, modules, running/blocked).
    Status,
    /// Query current LSP/compiler diagnostics from the Problems panel (`KOVA-144`, `KOVA-147`).
    Diagnostics {
        /// Optional file path substring filter.
        file: Option<String>,
    },
    /// Fetch recent lines from the Run/Build output panel (`KOVA-144`, `KOVA-147`).
    RunLogs {
        /// Maximum number of trailing lines to return.
        tail: usize,
        /// When `true`, return only stderr / error lines.
        only_errors: bool,
    },
    /// Execute a named (or default) Run Configuration (`KOVA-144`, `KOVA-147`).
    RunConfig {
        /// Optional configuration name or substring; `None` runs the default/last configuration.
        name: Option<String>,
    },
    /// List worktrees in the active project (`KOVA-147`).
    Worktrees,
    /// Switch to a worktree matching `branch` (`KOVA-147`).
    SwitchWorktree {
        /// Target branch name or substring.
        branch: String,
    },
    /// List available Run Configurations for the active project (`KOVA-146`).
    ListRunConfigs,
    /// Run all project tests or a specific test class/method target (`KOVA-146`).
    RunTests {
        /// Optional test target (class or `Class#method`); `None` runs all tests.
        target: Option<String>,
    },
    /// List configured database datasources in Kova's Database Explorer (`KOVA-146`).
    ListDataSources,
    /// Fetch SQL DDL for a datasource table (or all loaded tables) (`KOVA-146`).
    GetSchemaDdl {
        /// Datasource name or id.
        datasource: String,
        /// Optional table name or substring filter.
        table: Option<String>,
    },
    /// Preview or apply a whole-word identifier rename (`KOVA-148`).
    RenameSymbol {
        /// Absolute or project-relative file path.
        path: PathBuf,
        /// Existing identifier name.
        old_name: String,
        /// Replacement identifier name.
        new_name: String,
        /// When `false`, returns a preview without writing to disk.
        apply: bool,
    },
    /// Query live DAP debugger status, frames, and local variables (`KOVA-149`).
    DebugState,
    /// Query pending Batch Review comments for the active worktree (`KOVA-149`).
    ReviewComments,
    /// Validate and run a strictly read-only SQL query against a datasource (`KOVA-149`).
    RunReadOnlySql {
        /// Datasource name or id.
        datasource: String,
        /// Read-only SQL query text.
        sql: String,
    },
    /// Search workspace symbol declarations matching `query` (`KOVA-145`).
    FindSymbol {
        /// Case-insensitive symbol query.
        query: String,
        /// Maximum number of matches to return.
        limit: usize,
    },
    /// Search workspace source files for whole-word references to `symbol` (`KOVA-145`).
    FindReferences {
        /// Exact identifier to search for.
        symbol: String,
        /// Maximum number of matches to return.
        limit: usize,
    },
    /// Resolve declaration locations for exact `symbol` name (`KOVA-145`).
    GoToDefinition {
        /// Exact symbol identifier.
        symbol: String,
    },
}

/// Serializable symbol / reference match returned by `KOVA-145` IPC/MCP requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcSymbolMatchDto {
    /// Matched symbol name.
    pub name: String,
    /// Kind label (`"class"`, `"fn"`, `"reference"`, etc.).
    pub kind: String,
    /// Project-relative file path.
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub col: usize,
    /// Trimmed source line preview.
    pub preview: String,
}

/// Serializable debugger stack frame returned by [`IpcRequest::DebugState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcDebugFrameDto {
    /// Method or frame display name.
    pub name: String,
    /// Optional source file path.
    pub file: Option<PathBuf>,
    /// 1-based line number.
    pub line: u32,
}

/// Serializable debugger variable returned by [`IpcRequest::DebugState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcDebugVariableDto {
    /// Variable name.
    pub name: String,
    /// Formatted value string.
    pub value: String,
    /// Optional type label.
    pub type_name: Option<String>,
}

/// Serializable DAP debugger state snapshot returned by [`IpcRequest::DebugState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcDebugStateDto {
    /// Human-readable status.
    pub status: String,
    /// Stack frames.
    pub frames: Vec<IpcDebugFrameDto>,
    /// Visible variables.
    pub variables: Vec<IpcDebugVariableDto>,
}

/// Serializable Batch Review comment returned by [`IpcRequest::ReviewComments`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcReviewCommentDto {
    /// Repository-relative file path.
    pub path: String,
    /// Line range label.
    pub location: String,
    /// Comment text.
    pub body: String,
    /// Redacted diff excerpt.
    pub excerpt: String,
    /// Whether the anchor is stale.
    pub stale: bool,
}

/// Serializable run configuration summary returned by [`IpcRequest::ListRunConfigs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcRunConfig {
    /// Display name.
    pub name: String,
    /// Runner kind label.
    pub kind: String,
    /// Optional module working directory relative to project root.
    pub working_dir: Option<String>,
    /// Optional task/script/goal string.
    pub task: Option<String>,
}

/// Serializable database datasource summary returned by [`IpcRequest::ListDataSources`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcDataSource {
    /// Stable datasource identifier.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Engine label.
    pub engine: String,
    /// Environment tag.
    pub environment: String,
    /// Whether the datasource is marked read-only.
    pub read_only: bool,
    /// Whether a live connection is currently established.
    pub connected: bool,
    /// Loaded schema names.
    pub schemas: Vec<String>,
}

/// Serializable diagnostic entry returned by [`IpcRequest::Diagnostics`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcDiagnostic {
    /// File path or name.
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub col: usize,
    /// Severity string (`"error"`, `"warning"`, `"info"`).
    pub severity: String,
    /// Diagnostic message.
    pub message: String,
}

/// Serializable worktree entry returned by [`IpcRequest::Worktrees`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcWorktree {
    /// Checked-out branch name.
    pub branch: String,
    /// Whether this is the primary `main BASE` checkout.
    pub is_main_base: bool,
    /// Number of modified files.
    pub changed_count: usize,
    /// Whether this worktree is currently active.
    pub is_active: bool,
}

/// Snapshot of live workspace state returned by [`IpcRequest::Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceStatusSnapshot {
    /// Running Kova application version.
    pub version: String,
    /// OS process ID of the running Kova GUI instance.
    pub pid: u32,
    /// Display name of the active project, if any.
    pub active_project: Option<String>,
    /// Root path of the active project/worktree, if any.
    pub active_project_root: Option<PathBuf>,
    /// Active Git branch / worktree label, if any.
    pub active_worktree_branch: Option<String>,
    /// Currently focused editor file, if any.
    pub active_file: Option<PathBuf>,
    /// Open file tabs in the active editor pane.
    pub open_tabs: Vec<PathBuf>,
    /// All projects currently listed in the Project Rail.
    pub open_projects: Vec<String>,
    /// Discovered monorepo modules in the active project (if any).
    pub modules: Vec<String>,
    /// Whether a Run / Build / Test process is currently active.
    pub is_running: bool,
    /// Number of agents currently awaiting attention across projects.
    pub blocked_count: usize,
}

/// Response returned by a running Kova IDE instance over the local IPC socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    /// Reply to [`IpcRequest::Ping`].
    Pong {
        /// Running Kova version.
        version: String,
        /// OS process ID of the Kova server.
        pid: u32,
    },
    /// Command executed successfully.
    Ok {
        /// Human-readable confirmation message.
        message: String,
    },
    /// Reply to [`IpcRequest::Status`].
    Status {
        /// Live workspace status snapshot.
        snapshot: WorkspaceStatusSnapshot,
    },
    /// Reply to [`IpcRequest::Diagnostics`].
    Diagnostics {
        /// Matching diagnostics from the active workspace.
        items: Vec<IpcDiagnostic>,
    },
    /// Reply to [`IpcRequest::RunLogs`].
    RunLogs {
        /// Trailing log lines from the Run/Build panel.
        lines: Vec<String>,
    },
    /// Reply to [`IpcRequest::Worktrees`].
    Worktrees {
        /// Worktrees attached to the active project.
        items: Vec<IpcWorktree>,
    },
    /// Reply to [`IpcRequest::ListRunConfigs`].
    RunConfigs {
        /// Available Run Configurations in the active project.
        items: Vec<IpcRunConfig>,
    },
    /// Reply to [`IpcRequest::ListDataSources`].
    DataSources {
        /// Configured database datasources.
        items: Vec<IpcDataSource>,
    },
    /// Reply to [`IpcRequest::GetSchemaDdl`].
    SchemaDdl {
        /// Generated SQL DDL text.
        ddl: String,
    },
    /// Reply to [`IpcRequest::DebugState`].
    DebugState {
        /// Live debugger state snapshot.
        state: IpcDebugStateDto,
    },
    /// Reply to [`IpcRequest::ReviewComments`].
    ReviewComments {
        /// Pending Batch Review comments.
        items: Vec<IpcReviewCommentDto>,
    },
    /// Reply to [`IpcRequest::FindSymbol`], [`IpcRequest::FindReferences`], and
    /// [`IpcRequest::GoToDefinition`].
    Symbols {
        /// Matching symbol locations.
        items: Vec<IpcSymbolMatchDto>,
    },
    /// Request failed with an actionable error message.
    Error {
        /// Human-readable error explanation.
        message: String,
    },
}

/// Resolves the IPC socket path (`$KOVA_SOCKET` or `~/.cache/kova/kova.sock`).
///
/// # Errors
///
/// Returns an error if [`kova_config::KovaPaths::resolve`] fails and `KOVA_SOCKET` is unset.
pub fn default_socket_path() -> Result<PathBuf, String> {
    if let Some(raw) = std::env::var_os(KOVA_SOCKET_ENV)
        && !raw.is_empty()
    {
        return Ok(PathBuf::from(raw));
    }
    let paths = kova_config::KovaPaths::resolve().map_err(|err| err.to_string())?;
    Ok(paths.cache_dir().join("kova.sock"))
}

/// Sends a single synchronous IPC request to `socket_path` and returns the parsed response.
///
/// # Errors
///
/// Returns an error when no Kova instance is listening on `socket_path`, on I/O timeout, or
/// when the response cannot be decoded.
#[cfg(unix)]
pub fn send_request(socket_path: &Path, request: &IpcRequest) -> Result<IpcResponse, String> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path).map_err(|err| {
        format!(
            "Could not connect to running Kova instance at {}: {err}",
            socket_path.display()
        )
    })?;
    drop(stream.set_read_timeout(Some(IPC_CLIENT_TIMEOUT)));
    drop(stream.set_write_timeout(Some(IPC_CLIENT_TIMEOUT)));

    let mut payload = serde_json::to_string(request)
        .map_err(|err| format!("Failed to encode IPC request: {err}"))?;
    payload.push('\n');
    stream
        .write_all(payload.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|err| format!("Failed to send IPC request: {err}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let bytes = reader
        .read_line(&mut line)
        .map_err(|err| format!("Failed to read IPC response: {err}"))?;
    if bytes == 0 {
        return Err("Kova IPC closed the connection without a response".to_owned());
    }
    serde_json::from_str(line.trim()).map_err(|err| format!("Failed to decode IPC response: {err}"))
}

/// Starts the background Unix Domain Socket IPC server on `runtime` (`KOVA-142`).
///
/// If a stale socket file exists (no live process answers [`IpcRequest::Ping`]), it is removed
/// before binding. The socket file permissions are restricted to `0600` (owner-only).
#[cfg(unix)]
pub fn start_ipc_server(
    runtime: &tokio::runtime::Handle,
    socket_path: &Path,
    events: mpsc::UnboundedSender<AppEvent>,
) {
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = socket_path.parent() {
        drop(std::fs::create_dir_all(parent));
    }

    if socket_path.exists() {
        // Only remove the existing socket when no live Kova process responds to Ping.
        if matches!(
            send_request(socket_path, &IpcRequest::Ping),
            Ok(IpcResponse::Pong { .. })
        ) {
            return;
        }
        drop(std::fs::remove_file(socket_path));
    }

    let Ok(listener) = std::os::unix::net::UnixListener::bind(socket_path) else {
        return;
    };
    drop(std::fs::set_permissions(
        socket_path,
        std::fs::Permissions::from_mode(0o600),
    ));
    if listener.set_nonblocking(true).is_err() {
        return;
    }

    runtime.spawn(async move {
        let Ok(listener) = tokio::net::UnixListener::from_std(listener) else {
            return;
        };
        loop {
            let Ok((stream, _addr)) = listener.accept().await else {
                break;
            };
            let events_tx = events.clone();
            tokio::spawn(async move {
                handle_client_stream(stream, events_tx).await;
            });
        }
    });
}

#[cfg(unix)]
async fn handle_client_stream(
    stream: tokio::net::UnixStream,
    events: mpsc::UnboundedSender<AppEvent>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(read_half);
    let mut line = String::new();
    let Ok(bytes) = reader.read_line(&mut line).await else {
        return;
    };
    if bytes == 0 {
        return;
    }

    let response = match serde_json::from_str::<IpcRequest>(line.trim()) {
        Ok(IpcRequest::Ping) => IpcResponse::Pong {
            version: option_env!("KOVA_APP_VERSION")
                .unwrap_or(env!("CARGO_PKG_VERSION"))
                .to_owned(),
            pid: std::process::id(),
        },
        Ok(request) => {
            let (reply_tx, reply_rx) = oneshot::channel();
            if events
                .send(AppEvent::IpcRequest {
                    request,
                    reply: reply_tx,
                })
                .is_err()
            {
                IpcResponse::Error {
                    message: "Kova UI event loop is no longer running".to_owned(),
                }
            } else {
                match tokio::time::timeout(IPC_CLIENT_TIMEOUT, reply_rx).await {
                    Ok(Ok(resp)) => resp,
                    Ok(Err(_)) => IpcResponse::Error {
                        message: "Kova window dropped the IPC request".to_owned(),
                    },
                    Err(_) => IpcResponse::Error {
                        message: "Timed out waiting for Kova window response".to_owned(),
                    },
                }
            }
        }
        Err(err) => IpcResponse::Error {
            message: format!("Invalid IPC request: {err}"),
        },
    };

    if let Ok(mut encoded) = serde_json::to_string(&response) {
        encoded.push('\n');
        drop(write_half.write_all(encoded.as_bytes()).await);
        drop(write_half.flush().await);
    }
}

/// Formats a [`WorkspaceStatusSnapshot`] as a concise human-readable summary for `kova status`.
#[must_use]
pub fn format_status_human(snapshot: &WorkspaceStatusSnapshot) -> String {
    let mut lines = Vec::new();
    lines.push(format!("Kova v{} (pid {})", snapshot.version, snapshot.pid));
    match (&snapshot.active_project, &snapshot.active_project_root) {
        (Some(name), Some(root)) => {
            lines.push(format!("Project:   {name} ({})", root.display()));
        }
        (Some(name), None) => lines.push(format!("Project:   {name}")),
        _ => lines.push("Project:   (none)".to_owned()),
    }
    if let Some(branch) = &snapshot.active_worktree_branch
        && !branch.is_empty()
    {
        lines.push(format!("Worktree:  {branch}"));
    }
    if !snapshot.modules.is_empty() {
        lines.push(format!("Modules:   {}", snapshot.modules.join(", ")));
    }
    if let Some(file) = &snapshot.active_file {
        lines.push(format!("Active:    {}", file.display()));
    }
    lines.push(format!(
        "State:     {} | {} open tab(s) | {} project(s) | {} attention alert(s)",
        if snapshot.is_running {
            "Running"
        } else {
            "Idle"
        },
        snapshot.open_tabs.len(),
        snapshot.open_projects.len(),
        snapshot.blocked_count,
    ));
    lines.join("\n")
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn unique_socket_path(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!(
            "kova_ipc_{label}_{}_{nanos}.sock",
            std::process::id()
        ))
    }

    #[test]
    fn ipc_server_handles_ping_and_dispatches_requests_with_owner_only_permissions() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let socket_path = unique_socket_path("roundtrip");
        let (tx, mut rx) = mpsc::unbounded_channel();

        start_ipc_server(runtime.handle(), &socket_path, tx);

        // Verify socket file mode is 0600.
        let mode = std::fs::metadata(&socket_path)
            .expect("socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        // Ping is answered directly by the IPC server.
        let pong = send_request(&socket_path, &IpcRequest::Ping).expect("ping");
        assert!(matches!(pong, IpcResponse::Pong { .. }));

        // Spawn a mock UI handler for Notify.
        let handler = runtime.spawn(async move {
            if let Some(AppEvent::IpcRequest { request, reply }) = rx.recv().await {
                assert!(matches!(request, IpcRequest::Notify { .. }));
                drop(reply.send(IpcResponse::Ok {
                    message: "notified".to_owned(),
                }));
            }
        });

        let notify_resp = send_request(
            &socket_path,
            &IpcRequest::Notify {
                message: "Need approval".to_owned(),
                project_root: None,
                worktree_id: None,
            },
        )
        .expect("notify");
        assert_eq!(
            notify_resp,
            IpcResponse::Ok {
                message: "notified".to_owned(),
            }
        );

        runtime.block_on(handler).expect("handler join");
        drop(std::fs::remove_file(&socket_path));
    }
}
