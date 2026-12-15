//! `kova` — Kova IDE launcher binary.
//!
//! `kova [OPTIONS] [FILE[:LINE[:COLUMN]] | PROJECT_DIR]` — see `kova --help`.

use std::process::ExitCode;
use std::time::Instant;

use kova_app::cli::{self, CliCommand};

/// Exit code for invalid command-line usage.
const USAGE_EXIT_CODE: u8 = 2;

#[allow(
    clippy::too_many_lines,
    reason = "top-level CLI subcommand dispatch table"
)]
fn main() -> ExitCode {
    let process_start = Instant::now();
    match cli::parse_args(std::env::args_os()) {
        Ok(CliCommand::PrintHelp) => write_line(&mut std::io::stdout().lock(), &cli::help_text()),
        Ok(CliCommand::PrintVersion) => {
            write_line(&mut std::io::stdout().lock(), &cli::version_text())
        }
        Ok(CliCommand::Diff { path }) => run_ipc_command(
            &kova_app::ipc::IpcRequest::Diff {
                path: path.map(resolve_absolute_path),
            },
            false,
        ),
        Ok(CliCommand::Notify { message }) => {
            let project_root = std::env::var_os(kova_app::ipc::KOVA_PROJECT_ROOT_ENV)
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from);
            let worktree_id = std::env::var(kova_app::ipc::KOVA_WORKTREE_ID_ENV)
                .ok()
                .filter(|v| !v.is_empty());
            run_ipc_command(
                &kova_app::ipc::IpcRequest::Notify {
                    message,
                    project_root,
                    worktree_id,
                },
                false,
            )
        }
        Ok(CliCommand::Status { json }) => {
            run_ipc_command(&kova_app::ipc::IpcRequest::Status, json)
        }
        Ok(CliCommand::Mcp) => match kova_app::mcp::run_stdio_server() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                let _ = write_line(&mut std::io::stderr().lock(), &format!("kova mcp: {err}"));
                ExitCode::FAILURE
            }
        },
        Ok(CliCommand::Diag { json, file }) => {
            run_ipc_command(&kova_app::ipc::IpcRequest::Diagnostics { file }, json)
        }
        Ok(CliCommand::Run { name }) => {
            run_ipc_command(&kova_app::ipc::IpcRequest::RunConfig { name }, false)
        }
        Ok(CliCommand::Logs { tail, only_errors }) => run_ipc_command(
            &kova_app::ipc::IpcRequest::RunLogs { tail, only_errors },
            false,
        ),
        Ok(CliCommand::WtList { json }) => {
            run_ipc_command(&kova_app::ipc::IpcRequest::Worktrees, json)
        }
        Ok(CliCommand::WtSwitch { branch }) => {
            run_ipc_command(&kova_app::ipc::IpcRequest::SwitchWorktree { branch }, false)
        }
        Ok(CliCommand::InstallCli { dir }) => {
            #[cfg(unix)]
            match kova_app::install::install_cli_symlink(dir.as_deref()) {
                Ok(msg) => write_line(&mut std::io::stdout().lock(), &msg),
                Err(err) => {
                    let _ = write_line(&mut std::io::stderr().lock(), &format!("kova: {err}"));
                    ExitCode::FAILURE
                }
            }
            #[cfg(not(unix))]
            {
                let _ = dir;
                let _ = write_line(
                    &mut std::io::stderr().lock(),
                    "kova: install-cli is currently supported on Unix platforms only",
                );
                ExitCode::FAILURE
            }
        }
        Ok(CliCommand::InstallMcp) => match kova_app::install::register_mcp_clients() {
            Ok(msg) => write_line(&mut std::io::stdout().lock(), &msg),
            Err(err) => {
                let _ = write_line(&mut std::io::stderr().lock(), &format!("kova: {err}"));
                ExitCode::FAILURE
            }
        },
        Ok(CliCommand::InstallSkills) => match kova_app::install::install_kova_skills() {
            Ok(msg) => write_line(&mut std::io::stdout().lock(), &msg),
            Err(err) => {
                let _ = write_line(&mut std::io::stderr().lock(), &format!("kova: {err}"));
                ExitCode::FAILURE
            }
        },
        Ok(CliCommand::InstallHooks) => match kova_app::install::install_agent_hooks() {
            Ok(msg) => write_line(&mut std::io::stdout().lock(), &msg),
            Err(err) => {
                let _ = write_line(&mut std::io::stderr().lock(), &format!("kova: {err}"));
                ExitCode::FAILURE
            }
        },
        Ok(CliCommand::Checkpoint {
            label,
            debounce_secs,
            list,
            restore,
        }) => match kova_app::install::run_checkpoint_cli(
            label.as_deref(),
            debounce_secs,
            list,
            restore,
        ) {
            Ok(msg) => write_line(&mut std::io::stdout().lock(), &msg),
            Err(err) => {
                let _ = write_line(&mut std::io::stderr().lock(), &format!("kova: {err}"));
                ExitCode::FAILURE
            }
        },
        Ok(CliCommand::Open {
            target,
            config_dir_override,
        }) => {
            // Single-instance fast path (`KOVA-143`): when a target is given and no startup
            // probe flags are set, forward to an already-running Kova instance over IPC.
            let options = kova_app::AppLaunchOptions::from_env_and_args();
            #[cfg(unix)]
            if !options.exit_after_first_frame
                && !options.assert_budgets
                && config_dir_override.is_none()
                && let Some(file_target) = &target
                && let Ok(socket_path) = kova_app::ipc::default_socket_path()
                && let Ok(kova_app::ipc::IpcResponse::Ok { .. }) = kova_app::ipc::send_request(
                    &socket_path,
                    &kova_app::ipc::IpcRequest::Open {
                        path: resolve_absolute_path(file_target.path.clone()),
                        line: file_target.line,
                        column: file_target.column,
                    },
                )
            {
                return ExitCode::SUCCESS;
            }
            // A directory opens as the project root (`kova <project-dir>`); a file opens in
            // the editor.
            kova_app::run_cli(
                process_start,
                options,
                kova_app::LaunchRequest::from_cli(target, config_dir_override),
            )
        }
        Err(err) => {
            let _ = write_line(&mut std::io::stderr().lock(), &format!("kova: {err}"));
            ExitCode::from(USAGE_EXIT_CODE)
        }
    }
}

fn resolve_absolute_path(path: std::path::PathBuf) -> std::path::PathBuf {
    if path.is_absolute() {
        path
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path
    }
}

#[cfg(unix)]
fn run_ipc_command(request: &kova_app::ipc::IpcRequest, json: bool) -> ExitCode {
    let socket_path = match kova_app::ipc::default_socket_path() {
        Ok(path) => path,
        Err(err) => {
            let _ = write_line(&mut std::io::stderr().lock(), &format!("kova: {err}"));
            return ExitCode::FAILURE;
        }
    };
    match kova_app::ipc::send_request(&socket_path, request) {
        Ok(kova_app::ipc::IpcResponse::Ok { message }) => {
            write_line(&mut std::io::stdout().lock(), &message)
        }
        Ok(kova_app::ipc::IpcResponse::Status { snapshot }) => {
            let text = if json {
                serde_json::to_string_pretty(&snapshot).unwrap_or_else(|_| "{}".to_owned())
            } else {
                kova_app::ipc::format_status_human(&snapshot)
            };
            write_line(&mut std::io::stdout().lock(), &text)
        }
        Ok(kova_app::ipc::IpcResponse::Diagnostics { items }) => {
            let text = if json {
                serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned())
            } else if items.is_empty() {
                "No diagnostics.".to_owned()
            } else {
                items
                    .iter()
                    .map(|d| {
                        format!(
                            "{}:{}:{} [{}] {}",
                            d.file, d.line, d.col, d.severity, d.message
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            write_line(&mut std::io::stdout().lock(), &text)
        }
        Ok(kova_app::ipc::IpcResponse::RunLogs { lines }) => {
            write_line(&mut std::io::stdout().lock(), &lines.join("\n"))
        }
        Ok(kova_app::ipc::IpcResponse::Worktrees { items }) => {
            let text = if json {
                serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned())
            } else if items.is_empty() {
                "No worktrees loaded.".to_owned()
            } else {
                items
                    .iter()
                    .map(|w| {
                        let marker = if w.is_active { "*" } else { " " };
                        let base = if w.is_main_base { " [BASE]" } else { "" };
                        format!("{marker} {}{base} ({} changed)", w.branch, w.changed_count)
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            write_line(&mut std::io::stdout().lock(), &text)
        }
        Ok(kova_app::ipc::IpcResponse::RunConfigs { items }) => {
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned());
            write_line(&mut std::io::stdout().lock(), &text)
        }
        Ok(kova_app::ipc::IpcResponse::DataSources { items }) => {
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned());
            write_line(&mut std::io::stdout().lock(), &text)
        }
        Ok(kova_app::ipc::IpcResponse::SchemaDdl { ddl }) => {
            write_line(&mut std::io::stdout().lock(), &ddl)
        }
        Ok(kova_app::ipc::IpcResponse::DebugState { state }) => {
            let text = serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".to_owned());
            write_line(&mut std::io::stdout().lock(), &text)
        }
        Ok(kova_app::ipc::IpcResponse::ReviewComments { items }) => {
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned());
            write_line(&mut std::io::stdout().lock(), &text)
        }
        Ok(kova_app::ipc::IpcResponse::Symbols { items }) => {
            let text = serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned());
            write_line(&mut std::io::stdout().lock(), &text)
        }
        Ok(kova_app::ipc::IpcResponse::Pong { version, pid }) => write_line(
            &mut std::io::stdout().lock(),
            &format!("Kova v{version} (pid {pid})"),
        ),
        Ok(kova_app::ipc::IpcResponse::Error { message }) => {
            let _ = write_line(&mut std::io::stderr().lock(), &format!("kova: {message}"));
            ExitCode::FAILURE
        }
        Err(err) => {
            let _ = write_line(&mut std::io::stderr().lock(), &format!("kova: {err}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn run_ipc_command(_request: &kova_app::ipc::IpcRequest, _json: bool) -> ExitCode {
    let _ = write_line(
        &mut std::io::stderr().lock(),
        "kova: local IPC commands are currently supported on Unix platforms only",
    );
    ExitCode::FAILURE
}

fn write_line(out: &mut dyn std::io::Write, line: &str) -> ExitCode {
    if writeln!(out, "{line}").and_then(|()| out.flush()).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
