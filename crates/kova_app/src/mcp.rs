//! Model Context Protocol (MCP) `stdio` server bridging AI CLI agents to the running Kova IDE
//! over the local IPC Unix socket (`KOVA-144`).
//!
//! Register with Claude Code, Codex CLI, or Gemini CLI using the command `kova mcp`.

use std::io::{BufRead, Write};
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::ipc::{self, IpcRequest, IpcResponse};

/// Supported MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Runs the blocking MCP JSON-RPC 2.0 loop over `stdin` / `stdout` until EOF (`KOVA-144`).
///
/// # Errors
///
/// Returns an error if reading `stdin` or writing `stdout` fails.
pub fn run_stdio_server() -> Result<(), String> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    run_stdio_loop(&mut reader, &mut writer, |req| {
        let socket = ipc::default_socket_path()?;
        #[cfg(unix)]
        {
            ipc::send_request(&socket, req)
        }
        #[cfg(not(unix))]
        {
            let _ = (socket, req);
            Err("Kova MCP local IPC is supported on Unix platforms only".to_owned())
        }
    })
}

/// Pure, testable JSON-RPC 2.0 MCP message loop with an injected IPC transport.
///
/// # Errors
///
/// Returns an error on stream I/O failure.
pub fn run_stdio_loop<R, W, F>(
    reader: &mut R,
    writer: &mut W,
    mut transport: F,
) -> Result<(), String>
where
    R: BufRead,
    W: Write,
    F: FnMut(&IpcRequest) -> Result<IpcResponse, String>,
{
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader
            .read_line(&mut line)
            .map_err(|err| format!("MCP stdin read error: {err}"))?;
        if bytes == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            let err_resp = jsonrpc_error(&Value::Null, -32700, "Parse error");
            write_json_line(writer, &err_resp)?;
            continue;
        };
        if let Some(response) = handle_mcp_message(&msg, &mut transport) {
            write_json_line(writer, &response)?;
        }
    }
    Ok(())
}

/// Handles a single JSON-RPC 2.0 MCP request or notification.
///
/// Returns `None` for notifications (messages without an `"id"` field).
pub fn handle_mcp_message<F>(msg: &Value, transport: &mut F) -> Option<Value>
where
    F: FnMut(&IpcRequest) -> Result<IpcResponse, String>,
{
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");

    // Notifications do not expect a response.
    if id.is_none() || method == "notifications/initialized" {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => Some(jsonrpc_ok(
            &id,
            &json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "kova-mcp",
                    "version": option_env!("KOVA_APP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
                }
            }),
        )),
        "ping" => Some(jsonrpc_ok(&id, &json!({}))),
        "tools/list" => Some(jsonrpc_ok(&id, &json!({ "tools": tool_definitions() }))),
        "tools/call" => {
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = execute_tool_call(tool_name, &args, transport);
            Some(jsonrpc_ok(&id, &result))
        }
        other => Some(jsonrpc_error(
            &id,
            -32601,
            &format!("Method not found: {other}"),
        )),
    }
}

/// Returns the MCP tool manifest exposed by `kova mcp` (`KOVA-144`).
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "declarative JSON schema manifest of all Kova MCP tools"
)]
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "get_active_context",
            "description": "Returns live Kova IDE context: active project, worktree branch, detected monorepo modules, active file, open tabs, running state, and attention count.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_diagnostics",
            "description": "Returns current compiler/LSP diagnostics (errors, warnings) from Kova's Problems panel without running a full CLI build.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Optional file path or substring to filter diagnostics."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "open_file",
            "description": "Opens a file (or switches to a project directory) in the running Kova IDE window and optionally jumps to a 1-based line and column.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute or project-relative file path."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based line number."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based column number."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_run_logs",
            "description": "Returns trailing output lines from Kova's Run / Build panel (useful for inspecting server logs or stack traces without copy-pasting).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tail": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 2000,
                        "description": "Number of trailing lines to return (default 100)."
                    },
                    "only_errors": {
                        "type": "boolean",
                        "description": "When true, filter to stderr / error / exception lines."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "request_attention",
            "description": "Raises an explicit amber attention alert in Kova IDE (Project Rail badge, Worktree queue, and status notice) when the agent needs user input or approval.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message": {
                        "type": "string",
                        "description": "Short explanation of what the user needs to review or approve."
                    }
                },
                "required": ["message"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "run_config",
            "description": "Executes a named (or default) Kova Run Configuration (for example 'backend · bootRun' or 'storefront · pnpm dev').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Optional run configuration name or substring; omit to run the default configuration."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_run_configs",
            "description": "Lists all available Run Configurations in the active Kova project (including auto-discovered monorepo module runners).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "run_tests",
            "description": "Runs all project tests or a specific test class / method target inside Kova's Test Runner.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Optional test target (e.g. 'OrderServiceTest' or 'OrderServiceTest#createsOrder'). Omit to run all tests."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_datasources",
            "description": "Lists configured database datasources in Kova's Database Explorer along with environment tags, read-only status, and loaded schemas.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_schema_ddl",
            "description": "Returns SQL DDL (CREATE TABLE with columns, types, nullability, and primary keys) from a connected Kova datasource.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "datasource": {
                        "type": "string",
                        "description": "Datasource name or id (see list_datasources)."
                    },
                    "table": {
                        "type": "string",
                        "description": "Optional table name or substring filter."
                    }
                },
                "required": ["datasource"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "open_diff",
            "description": "Opens the Git diff view for a file (or the active file) in the running Kova IDE window.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Optional file path to diff; omit to diff the active file."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rename_symbol",
            "description": "Previews or applies a whole-word identifier rename in a file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path." },
                    "old_name": { "type": "string", "description": "Existing identifier." },
                    "new_name": { "type": "string", "description": "New identifier." },
                    "apply": { "type": "boolean", "description": "When true, writes the change to disk; default false (preview only)." }
                },
                "required": ["path", "old_name", "new_name"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_debug_state",
            "description": "Returns live DAP debugger status, call stack frames, and visible local variables when stopped at a breakpoint.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_review_comments",
            "description": "Returns all pending Batch Review inline comments collected by the developer for the active worktree.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "run_readonly_sql",
            "description": "Validates and runs a strictly read-only SQL query (SELECT/WITH/EXPLAIN/SHOW/DESCRIBE) against a Kova datasource, enforcing the PROD READ-ONLY guardrail.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "datasource": { "type": "string", "description": "Datasource name or id." },
                    "sql": { "type": "string", "description": "Read-only SQL statement." }
                },
                "required": ["datasource", "sql"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "find_symbol",
            "description": "Searches workspace source files (Java, Kotlin, TypeScript/React, Dart/Flutter, Rust) for symbol declarations matching a query.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Symbol name or substring." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Max results (default 50)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "find_references",
            "description": "Finds whole-word references to an identifier across workspace source files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string", "description": "Exact identifier name." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Max results (default 50)." }
                },
                "required": ["symbol"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "go_to_definition",
            "description": "Locates declaration(s) of an exact symbol identifier across the workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string", "description": "Exact symbol name." }
                },
                "required": ["symbol"],
                "additionalProperties": false
            }
        }),
    ]
}

#[allow(
    clippy::too_many_lines,
    reason = "central MCP tool dispatch table mapping JSON arguments to local IPC requests"
)]
fn execute_tool_call<F>(tool_name: &str, args: &Value, transport: &mut F) -> Value
where
    F: FnMut(&IpcRequest) -> Result<IpcResponse, String>,
{
    let request = match tool_name {
        "get_active_context" => IpcRequest::Status,
        "get_diagnostics" => IpcRequest::Diagnostics {
            file: args.get("file").and_then(Value::as_str).map(str::to_owned),
        },
        "open_file" => {
            let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'path'");
            };
            let path = PathBuf::from(raw_path);
            let line = args
                .get("line")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok());
            let column = args
                .get("column")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok());
            IpcRequest::Open { path, line, column }
        }
        "get_run_logs" => {
            let tail = args
                .get("tail")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(100);
            let only_errors = args
                .get("only_errors")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            IpcRequest::RunLogs { tail, only_errors }
        }
        "request_attention" => {
            let Some(message) = args.get("message").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'message'");
            };
            let project_root = std::env::var_os(ipc::KOVA_PROJECT_ROOT_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            let worktree_id = std::env::var(ipc::KOVA_WORKTREE_ID_ENV)
                .ok()
                .filter(|v| !v.is_empty());
            IpcRequest::Notify {
                message: message.to_owned(),
                project_root,
                worktree_id,
            }
        }
        "run_config" => IpcRequest::RunConfig {
            name: args.get("name").and_then(Value::as_str).map(str::to_owned),
        },
        "list_run_configs" => IpcRequest::ListRunConfigs,
        "run_tests" => IpcRequest::RunTests {
            target: args
                .get("target")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        "list_datasources" => IpcRequest::ListDataSources,
        "get_schema_ddl" => {
            let Some(datasource) = args.get("datasource").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'datasource'");
            };
            IpcRequest::GetSchemaDdl {
                datasource: datasource.to_owned(),
                table: args.get("table").and_then(Value::as_str).map(str::to_owned),
            }
        }
        "open_diff" => IpcRequest::Diff {
            path: args.get("path").and_then(Value::as_str).map(PathBuf::from),
        },
        "rename_symbol" => {
            let Some(path) = args.get("path").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'path'");
            };
            let Some(old_name) = args.get("old_name").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'old_name'");
            };
            let Some(new_name) = args.get("new_name").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'new_name'");
            };
            let apply = args.get("apply").and_then(Value::as_bool).unwrap_or(false);
            IpcRequest::RenameSymbol {
                path: PathBuf::from(path),
                old_name: old_name.to_owned(),
                new_name: new_name.to_owned(),
                apply,
            }
        }
        "get_debug_state" => IpcRequest::DebugState,
        "get_review_comments" => IpcRequest::ReviewComments,
        "run_readonly_sql" => {
            let Some(datasource) = args.get("datasource").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'datasource'");
            };
            let Some(sql) = args.get("sql").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'sql'");
            };
            IpcRequest::RunReadOnlySql {
                datasource: datasource.to_owned(),
                sql: sql.to_owned(),
            }
        }
        "find_symbol" => {
            let Some(query) = args.get("query").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'query'");
            };
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(50);
            IpcRequest::FindSymbol {
                query: query.to_owned(),
                limit,
            }
        }
        "find_references" => {
            let Some(symbol) = args.get("symbol").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'symbol'");
            };
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(50);
            IpcRequest::FindReferences {
                symbol: symbol.to_owned(),
                limit,
            }
        }
        "go_to_definition" => {
            let Some(symbol) = args.get("symbol").and_then(Value::as_str) else {
                return mcp_tool_error("Missing required argument 'symbol'");
            };
            IpcRequest::GoToDefinition {
                symbol: symbol.to_owned(),
            }
        }
        other => return mcp_tool_error(&format!("Unknown tool: {other}")),
    };

    match transport(&request) {
        Ok(IpcResponse::Ok { message }) => mcp_tool_text(&message),
        Ok(IpcResponse::Status { snapshot }) => {
            let text = serde_json::to_string_pretty(&snapshot).unwrap_or_else(|_| "{}".to_owned());
            mcp_tool_text(&text)
        }
        Ok(IpcResponse::Diagnostics { items }) => {
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned());
            mcp_tool_text(&text)
        }
        Ok(IpcResponse::RunLogs { lines }) => mcp_tool_text(&lines.join("\n")),
        Ok(IpcResponse::Worktrees { items }) => {
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned());
            mcp_tool_text(&text)
        }
        Ok(IpcResponse::RunConfigs { items }) => {
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned());
            mcp_tool_text(&text)
        }
        Ok(IpcResponse::DataSources { items }) => {
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned());
            mcp_tool_text(&text)
        }
        Ok(IpcResponse::SchemaDdl { ddl }) => mcp_tool_text(&ddl),
        Ok(IpcResponse::DebugState { state }) => {
            let text = serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".to_owned());
            mcp_tool_text(&text)
        }
        Ok(IpcResponse::ReviewComments { items }) => {
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned());
            mcp_tool_text(&text)
        }
        Ok(IpcResponse::Symbols { items }) => {
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned());
            mcp_tool_text(&text)
        }
        Ok(IpcResponse::Pong { version, pid }) => {
            mcp_tool_text(&format!("Kova v{version} ({pid})"))
        }
        Ok(IpcResponse::Error { message }) => mcp_tool_error(&message),
        Err(err) => mcp_tool_error(&err),
    }
}

fn mcp_tool_text(text: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn mcp_tool_error(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true
    })
}

fn jsonrpc_ok(id: &Value, result: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn write_json_line<W: Write>(writer: &mut W, value: &Value) -> Result<(), String> {
    let encoded = serde_json::to_string(value).map_err(|err| format!("MCP encode error: {err}"))?;
    writeln!(writer, "{encoded}")
        .and_then(|()| writer.flush())
        .map_err(|err| format!("MCP stdout write error: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{IpcDiagnostic, WorkspaceStatusSnapshot};

    #[test]
    fn mcp_initialize_tools_list_and_tool_calls_round_trip() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"get_diagnostics\",\"arguments\":{\"file\":\"Main.java\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"get_active_context\",\"arguments\":{}}}\n",
        );
        let mut reader = std::io::Cursor::new(input.as_bytes());
        let mut output = Vec::new();

        run_stdio_loop(&mut reader, &mut output, |req| match req {
            IpcRequest::Diagnostics { file } => {
                assert_eq!(file.as_deref(), Some("Main.java"));
                Ok(IpcResponse::Diagnostics {
                    items: vec![IpcDiagnostic {
                        file: "src/Main.java".to_owned(),
                        line: 12,
                        col: 5,
                        severity: "error".to_owned(),
                        message: "cannot find symbol".to_owned(),
                    }],
                })
            }
            IpcRequest::Status => Ok(IpcResponse::Status {
                snapshot: WorkspaceStatusSnapshot {
                    version: "0.1.4".to_owned(),
                    pid: 42,
                    active_project: Some("demo".to_owned()),
                    active_project_root: None,
                    active_worktree_branch: Some("main".to_owned()),
                    active_file: None,
                    open_tabs: Vec::new(),
                    open_projects: vec!["demo".to_owned()],
                    modules: vec!["backend".to_owned(), "storefront".to_owned()],
                    is_running: false,
                    blocked_count: 0,
                },
            }),
            other => Err(format!("unexpected request: {other:?}")),
        })
        .expect("mcp loop");

        let lines: Vec<Value> = String::from_utf8(output)
            .expect("utf8")
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid json"))
            .collect();
        // 4 responses (notification produces none).
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "kova-mcp");
        assert!(lines[1]["result"]["tools"].as_array().expect("tools").len() >= 5);
        assert_eq!(lines[2]["result"]["isError"], false);
        assert!(
            lines[2]["result"]["content"][0]["text"]
                .as_str()
                .expect("text")
                .contains("cannot find symbol")
        );
        assert!(
            lines[3]["result"]["content"][0]["text"]
                .as_str()
                .expect("text")
                .contains("storefront")
        );
    }
}
