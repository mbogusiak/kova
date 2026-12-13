//! Host side of the multi-runtime *Debugger* (`KOVA-041`, `KOVA-104`): runs [`DebugCommand`]s
//! from the shell on the `tokio` runtime through per-worktree `kova_lsp_dap::dap::DebugSession`s
//! and reports [`DebugUpdate`]s back as [`AppEvent::Debug`].
//!
//! Supported adapters:
//! - JVM (`java-debug`, `KOVA_DAP_ADAPTER=host:port`)
//! - Node.js / TypeScript (`js-debug`, `KOVA_NODE_DAP_ADAPTER=host:port`)
//! - Dart / Flutter (`dart debug_adapter`, `KOVA_DART_DAP_ADAPTER=host:port`)
//!
//! When an adapter endpoint is unavailable, starting a session reports a clear actionable error
//! in the *Debugger* dock instead of hanging.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};

use kova_config::{
    ChildProcessEnvironment, ProjectBuildTool, ProjectConfig, WorktreePathBoundary,
    redact_sensitive_text,
};
use kova_core::{NodePackageManager, WorktreeId, detect_node_dev_base_port};
use kova_lsp_dap::bsp::{
    JsTestFramework, apply_submodule_scope, detect_js_test_framework, resolve_node_package_root,
    resolve_submodule_for_file,
};
use kova_lsp_dap::dap::{
    BreakpointStore, BrowserDebugConfig, DapClient, DapScope, DapStackFrame, DapVariable,
    DartLaunchConfig, DebugAdapterKind, DebugEvent, DebugSession, DebugTarget, EvaluateContext,
    JVM_DAP_ADAPTER_ENV, JavaAttachConfig, JavaLaunchConfig, JestDebugConfig, NodeAttachConfig,
    NodeLaunchConfig, OutputCategory, SourceBreakpoint, StepKind, VariablesFilter, VariablesPage,
    VitestDebugConfig,
};
use kova_toolchain::{ToolchainEnvOptions, resolve_executable, resolve_toolchain_env};
use kova_tools::junit::{BuildTool, TestCommand, build_test_command};
use kova_ui::debugger::{
    BreakpointSpec, DebugCommand, DebugCommandSink, DebugLaunchRequest, DebugStep, DebugTargetKind,
    DebugUpdate, DebuggerStatus, EvaluateTarget, FrameItem, STACK_PAGE_SIZE, ThreadItem,
    VariableItem,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

use crate::AppEvent;

/// Environment variable naming a running `java-debug` DAP server (`host:port`).
pub const DAP_ADAPTER_ENV: &str = JVM_DAP_ADAPTER_ENV;
/// Default JDWP port opened by Gradle `--debug-jvm` and Maven `-Dmaven.surefire.debug`.
const DEFAULT_JDWP_PORT: u16 = 5005;

#[derive(Default)]
struct ActiveDebugSessions {
    by_worktree: HashMap<Option<WorktreeId>, (u64, mpsc::UnboundedSender<DebugCommand>)>,
    by_session: HashMap<u64, (Option<WorktreeId>, mpsc::UnboundedSender<DebugCommand>)>,
}

type AdapterResolver = Arc<dyn Fn(DebugAdapterKind) -> Option<String> + Send + Sync>;

/// Creates the [`DebugCommandSink`] installed on the shell (`KOVA-041`, `KOVA-104`).
///
/// Active debug sessions are scoped by [`WorktreeId`]: starting or stopping a session in one
/// worktree never affects sessions running in other worktrees.
#[must_use]
pub fn debug_command_sink(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
) -> DebugCommandSink {
    debug_command_sink_with_resolver(
        runtime,
        events,
        Arc::new(|kind| std::env::var(kind.endpoint_env_var()).ok()),
    )
}

fn debug_command_sink_with_resolver(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
    resolve_adapter: AdapterResolver,
) -> DebugCommandSink {
    let active = Arc::new(Mutex::new(ActiveDebugSessions::default()));
    Arc::new(move |session_id: u64, command: DebugCommand| {
        let mut sessions = active.lock().unwrap_or_else(PoisonError::into_inner);
        if let DebugCommand::Start(request) = command {
            let key = request.worktree_id.clone();
            if let Some((prev_id, previous)) = sessions.by_worktree.remove(&key) {
                sessions.by_session.remove(&prev_id);
                drop(previous.send(DebugCommand::Stop));
            }
            let (tx, rx) = mpsc::unbounded_channel();
            sessions
                .by_worktree
                .insert(key.clone(), (request.session_id, tx.clone()));
            sessions.by_session.insert(request.session_id, (key, tx));
            let adapter_kind = adapter_kind_for_request(&request);
            let adapter = resolve_adapter(adapter_kind);
            runtime.spawn(run_session(
                request,
                adapter_kind,
                adapter,
                rx,
                events.clone(),
            ));
            return;
        }
        if matches!(command, DebugCommand::Stop) {
            if let Some((key, tx)) = sessions.by_session.remove(&session_id) {
                if sessions
                    .by_worktree
                    .get(&key)
                    .is_some_and(|(active_id, _)| *active_id == session_id)
                {
                    sessions.by_worktree.remove(&key);
                }
                drop(tx.send(command));
            }
            return;
        }
        if let Some((_, tx)) = sessions.by_session.get(&session_id) {
            drop(tx.send(command));
        }
    })
}

const fn adapter_kind_for_request(request: &DebugLaunchRequest) -> DebugAdapterKind {
    match request.target_kind {
        DebugTargetKind::MainClass | DebugTargetKind::JvmTest => DebugAdapterKind::Jvm,
        DebugTargetKind::NodeScript | DebugTargetKind::JsTest | DebugTargetKind::ReactBrowser => {
            DebugAdapterKind::Node
        }
        DebugTargetKind::DartApp | DebugTargetKind::DartTest => DebugAdapterKind::Dart,
    }
}

struct Reporter {
    worktree_id: Option<WorktreeId>,
    session_id: u64,
    events: mpsc::UnboundedSender<AppEvent>,
}

impl Reporter {
    fn send(&self, update: DebugUpdate) {
        drop(self.events.send(AppEvent::Debug {
            worktree_id: self.worktree_id.clone(),
            session_id: self.session_id,
            update,
        }));
    }

    fn terminated(&self, message: Option<String>) {
        self.send(DebugUpdate::Status(DebuggerStatus::Terminated { message }));
    }
}

/// Parses `host:port`.
fn parse_endpoint(value: &str) -> Option<(String, u16)> {
    let (host, port) = value.trim().rsplit_once(':')?;
    let port = port.parse().ok().filter(|p| *p != 0)?;
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    Some((host.to_owned(), port))
}

fn map_project_build_tool(project_root: &Path) -> Option<BuildTool> {
    let cfg = ProjectConfig::load_optional(project_root).ok().flatten()?;
    match cfg.build_tool? {
        ProjectBuildTool::Auto => None,
        ProjectBuildTool::Gradle => Some(BuildTool::Gradle),
        ProjectBuildTool::Maven => Some(BuildTool::Maven),
        ProjectBuildTool::Cargo => Some(BuildTool::Cargo),
    }
}

/// Plans the Gradle `--debug-jvm` or Maven `-Dmaven.surefire.debug` test command for debugging
/// a `JUnit` or `Spock` target.
fn plan_jvm_test_debug_command(
    project_root: &Path,
    target: &str,
    target_file: Option<&Path>,
) -> Result<TestCommand, String> {
    let tool = map_project_build_tool(project_root)
        .or_else(|| BuildTool::detect(project_root))
        .ok_or_else(|| "Debugging JVM tests requires a Gradle or Maven project".to_owned())?;
    if !matches!(tool, BuildTool::Gradle | BuildTool::Maven) {
        return Err("Debugging JVM tests requires a Gradle or Maven project".to_owned());
    }
    let targets = [target.to_owned()];
    let mut cmd = build_test_command(tool, project_root, &targets, &[], &BTreeMap::new());
    if let Some(submodule) = resolve_submodule_for_file(project_root, target_file) {
        apply_submodule_scope(&mut cmd, project_root, &submodule);
    }
    match tool {
        BuildTool::Gradle => {
            if let Some(pos) = cmd.args.iter().position(|a| a == "--console=plain") {
                cmd.args.insert(pos, "--debug-jvm".to_owned());
            } else {
                cmd.args.push("--debug-jvm".to_owned());
            }
        }
        BuildTool::Maven => {
            if let Some(pos) = cmd.args.iter().position(|a| a == "-B") {
                cmd.args.insert(pos, "-Dmaven.surefire.debug".to_owned());
            } else {
                cmd.args.push("-Dmaven.surefire.debug".to_owned());
            }
        }
        // Only JVM build tools use the test-debug launch mode handled here.
        BuildTool::Cargo | BuildTool::Node | BuildTool::Flutter | BuildTool::Dart => {}
    }
    Ok(cmd)
}

fn spawn_test_for_jdwp(
    command: &TestCommand,
    reporter: &Reporter,
) -> Result<(Child, oneshot::Receiver<()>), String> {
    let boundary = WorktreePathBoundary::new(&command.working_dir, &[])
        .map_err(|error| format!("invalid worktree root: {error}"))?;
    let working_dir = boundary.root();
    let toolchain = resolve_toolchain_env(&ToolchainEnvOptions {
        project_root: Some(working_dir.to_path_buf()),
        ..ToolchainEnvOptions::default()
    });
    let mut env_vars = toolchain.vars;
    for (k, v) in &command.env {
        env_vars.insert(k.clone(), v.clone());
    }
    let effective_path = env_vars
        .get("PATH")
        .map_or_else(OsString::new, OsString::from);
    let mut resolved_program = resolve_executable(&command.program, &effective_path);
    let mut resolved_args = command.args.clone();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&resolved_program)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 == 0
        {
            let script = resolved_program.to_string_lossy().into_owned();
            resolved_program = resolve_executable(Path::new("sh"), &effective_path);
            resolved_args.insert(0, script);
        }
    }

    let child_env =
        ChildProcessEnvironment::from_process(&env_vars).map_err(|error| error.to_string())?;
    let mut child = Command::new(&resolved_program)
        .args(&resolved_args)
        .env_clear()
        .envs(child_env.variables())
        .current_dir(working_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| format!("Failed to start `{}`: {err}", resolved_program.display()))?;

    let (ready_tx, ready_rx) = oneshot::channel();
    let ready_tx = Arc::new(Mutex::new(Some(ready_tx)));

    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(pump_test_debug_stream(
            stdout,
            false,
            reporter.worktree_id.clone(),
            reporter.session_id,
            reporter.events.clone(),
            Arc::clone(&ready_tx),
        ));
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(pump_test_debug_stream(
            stderr,
            true,
            reporter.worktree_id.clone(),
            reporter.session_id,
            reporter.events.clone(),
            ready_tx,
        ));
    }

    Ok((child, ready_rx))
}

async fn pump_test_debug_stream<R: AsyncRead + Unpin>(
    reader: R,
    is_stderr: bool,
    worktree_id: Option<WorktreeId>,
    session_id: u64,
    events: mpsc::UnboundedSender<AppEvent>,
    ready_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.contains("Listening for transport dt_socket")
            && let Some(tx) = ready_tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        {
            tx.send(()).ok();
        }
        let line = redact_sensitive_text(&line);
        let formatted = if is_stderr {
            format!("[stderr] {line}\n")
        } else {
            format!("{line}\n")
        };
        drop(events.send(AppEvent::Debug {
            worktree_id: worktree_id.clone(),
            session_id,
            update: DebugUpdate::Output(formatted),
        }));
    }
}

/// Launches the Gradle/Maven test process with JDWP suspended and waits until it listens on
/// [`DEFAULT_JDWP_PORT`]. `Err(None)` means the user stopped the session before it was ready.
async fn start_jvm_test_debuggee(
    request: &DebugLaunchRequest,
    reporter: &Reporter,
    commands: &mut mpsc::UnboundedReceiver<DebugCommand>,
) -> Result<Child, Option<String>> {
    let project_root = request
        .project_root
        .as_deref()
        .ok_or_else(|| Some("Open a Gradle or Maven project to debug tests".to_owned()))?;
    let cmd = plan_jvm_test_debug_command(
        project_root,
        &request.main_class,
        request.target_file.as_deref(),
    )
    .map_err(Some)?;
    reporter.send(DebugUpdate::Output(format!(
        "Starting test debugger: {}\n",
        cmd.display()
    )));
    let (mut child, mut ready_rx) = spawn_test_for_jdwp(&cmd, reporter).map_err(Some)?;
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(120));
    tokio::pin!(timeout);
    let outcome = loop {
        tokio::select! {
            res = &mut ready_rx => break if res.is_ok() {
                Ok(())
            } else {
                Err(Some(format!(
                    "Test process closed output before JDWP became ready on port {DEFAULT_JDWP_PORT}"
                )))
            },
            status = child.wait() => break Err(Some(match status {
                Ok(exit) => format!(
                    "Test process exited ({exit}) before JDWP became ready on port {DEFAULT_JDWP_PORT}"
                ),
                Err(err) => format!("Test process failed before JDWP became ready: {err}"),
            })),
            cmd = commands.recv() => {
                if matches!(cmd, None | Some(DebugCommand::Stop)) {
                    break Err(None);
                }
            }
            () = &mut timeout => break Err(Some(format!(
                "Timed out waiting for JDWP listener on port {DEFAULT_JDWP_PORT}"
            ))),
        }
    };
    match outcome {
        Ok(()) => Ok(child),
        Err(message) => {
            drop(child.kill().await);
            Err(message)
        }
    }
}

/// Kills the Gradle/Maven test process backing a JVM test debug session, if any.
async fn kill_test_child(child: &mut Option<Child>) {
    if let Some(mut child) = child.take() {
        drop(child.kill().await);
    }
}

fn build_debug_target(
    adapter_kind: DebugAdapterKind,
    request: &DebugLaunchRequest,
    attach_port: Option<u16>,
) -> DebugTarget {
    match adapter_kind {
        DebugAdapterKind::Jvm => match attach_port {
            Some(port) => JavaAttachConfig::localhost(port).target(),
            None => JavaLaunchConfig {
                main_class: request
                    .main_class
                    .split('#')
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
                cwd: request.project_root.clone(),
                ..JavaLaunchConfig::default()
            }
            .target(),
        },
        DebugAdapterKind::Node => build_node_debug_target(request, attach_port),
        DebugAdapterKind::Dart => DartLaunchConfig {
            name: request.label.clone(),
            program: request
                .target_file
                .clone()
                .unwrap_or_else(|| PathBuf::from(&request.main_class)),
            cwd: request.project_root.clone(),
            is_test: request.target_kind == DebugTargetKind::DartTest,
            ..DartLaunchConfig::default()
        }
        .target(),
    }
}

fn build_node_debug_target(request: &DebugLaunchRequest, attach_port: Option<u16>) -> DebugTarget {
    match request.target_kind {
        DebugTargetKind::ReactBrowser => {
            let web_root = request
                .project_root
                .clone()
                .unwrap_or_else(|| PathBuf::from("."));
            let mut config = if request.main_class.starts_with("http://")
                || request.main_class.starts_with("https://")
            {
                let mut cfg = BrowserDebugConfig::react_localhost(5173, web_root);
                cfg.name.clone_from(&request.label);
                cfg.url.clone_from(&request.main_class);
                cfg
            } else {
                let base_port = detect_node_dev_base_port(&web_root, None);
                BrowserDebugConfig::react_worktree(
                    base_port,
                    request.worktree_id.as_ref().map(WorktreeId::as_str),
                    web_root,
                )
            };
            if let Some(port) = attach_port {
                config = config.with_attach_port(port);
            }
            config.target()
        }
        DebugTargetKind::JsTest => {
            let project_root = request
                .project_root
                .clone()
                .unwrap_or_else(|| PathBuf::from("."));
            let pkg_root = resolve_node_package_root(&project_root, request.target_file.as_deref());
            let package_manager = NodePackageManager::detect(&pkg_root)
                .or_else(|| NodePackageManager::detect(&project_root))
                .unwrap_or(NodePackageManager::Npm);
            let framework = detect_js_test_framework(&pkg_root, request.target_file.as_deref());
            let test_name = (!request.main_class.trim().is_empty())
                .then(|| request.main_class.trim().to_owned());
            match framework {
                Some(JsTestFramework::Jest) => JestDebugConfig {
                    name: request.label.clone(),
                    cwd: pkg_root,
                    package_manager,
                    test_file: request.target_file.clone(),
                    test_name,
                    env: BTreeMap::new(),
                    stop_on_entry: false,
                }
                .target(),
                _ => VitestDebugConfig {
                    name: request.label.clone(),
                    cwd: pkg_root,
                    package_manager,
                    test_file: request.target_file.clone(),
                    test_name,
                    env: BTreeMap::new(),
                    stop_on_entry: false,
                }
                .target(),
            }
        }
        _ => match attach_port {
            Some(port) => NodeAttachConfig {
                address: "127.0.0.1".to_owned(),
                port,
                local_root: request.project_root.clone(),
            }
            .target(),
            None => NodeLaunchConfig {
                name: request.label.clone(),
                program: request.target_file.clone().or_else(|| {
                    (!request.main_class.is_empty()).then(|| PathBuf::from(&request.main_class))
                }),
                cwd: request.project_root.clone(),
                ..NodeLaunchConfig::default()
            }
            .target(),
        },
    }
}

async fn run_session(
    request: DebugLaunchRequest,
    adapter_kind: DebugAdapterKind,
    adapter: Option<String>,
    mut commands: mpsc::UnboundedReceiver<DebugCommand>,
    events: mpsc::UnboundedSender<AppEvent>,
) {
    let reporter = Reporter {
        worktree_id: request.worktree_id.clone(),
        session_id: request.session_id,
        events,
    };
    let Some((host, port)) = adapter.as_deref().and_then(parse_endpoint) else {
        reporter.terminated(Some(adapter_kind.unavailable_message()));
        return;
    };

    let mut test_child: Option<Child> = None;
    let attach_port = if let Some(port) = request.attach_port {
        Some(port)
    } else if request.target_kind == DebugTargetKind::JvmTest {
        match start_jvm_test_debuggee(&request, &reporter, &mut commands).await {
            Ok(child) => test_child = Some(child),
            Err(message) => {
                reporter.terminated(message);
                return;
            }
        }
        Some(DEFAULT_JDWP_PORT)
    } else {
        None
    };

    let (client, adapter_events) = match DapClient::connect_tcp(&host, port).await {
        Ok(connected) => connected,
        Err(err) => {
            kill_test_child(&mut test_child).await;
            reporter.terminated(Some(err.to_string()));
            return;
        }
    };
    let mut session =
        DebugSession::new(client, adapter_events).with_breakpoints(store_of(&request.breakpoints));
    let target = build_debug_target(adapter_kind, &request, attach_port);
    if let Err(err) = session.start(&target).await {
        kill_test_child(&mut test_child).await;
        reporter.terminated(Some(err.to_string()));
        return;
    }
    let files: Vec<PathBuf> = request.breakpoints.keys().cloned().collect();
    for file in &files {
        report_verified(&session, file, &reporter);
    }
    reporter.send(DebugUpdate::Status(DebuggerStatus::Running));

    loop {
        let next = tokio::select! {
            command = commands.recv() => Step::Command(command),
            event = session.next_event() => Step::Event(event),
        };
        let keep_going = match next {
            Step::Command(None | Some(DebugCommand::Stop)) => {
                drop(session.stop().await);
                reporter.terminated(None);
                false
            }
            Step::Command(Some(command)) => {
                if let Err(message) = execute(&mut session, command, &reporter).await {
                    reporter.send(DebugUpdate::Output(format!("debugger: {message}\n")));
                }
                true
            }
            Step::Event(Some(event)) => handle_event(&mut session, event, &reporter).await,
            Step::Event(None) => {
                reporter.terminated(None);
                false
            }
        };
        if !keep_going {
            kill_test_child(&mut test_child).await;
            break;
        }
    }
}

enum Step {
    Command(Option<DebugCommand>),
    Event(Option<DebugEvent>),
}

async fn execute(
    session: &mut DebugSession,
    command: DebugCommand,
    reporter: &Reporter,
) -> Result<(), String> {
    let err = |e: kova_lsp_dap::LspDapError| e.to_string();
    match command {
        DebugCommand::Start(_) | DebugCommand::Stop => {}
        DebugCommand::SetBreakpoints { file, breakpoints } => {
            session
                .replace_file_breakpoints(&file, source_breakpoints(&breakpoints))
                .await
                .map_err(err)?;
            report_verified(session, &file, reporter);
        }
        DebugCommand::Resume { thread_id } => {
            session.resume(thread_id).await.map_err(err)?;
            reporter.send(DebugUpdate::Status(DebuggerStatus::Running));
        }
        DebugCommand::Step { kind, thread_id } => {
            let kind = match kind {
                DebugStep::Over => StepKind::Over,
                DebugStep::Into => StepKind::Into,
                DebugStep::Out => StepKind::Out,
            };
            session.step(kind, thread_id).await.map_err(err)?;
            reporter.send(DebugUpdate::Status(DebuggerStatus::Running));
        }
        DebugCommand::LoadStack { thread_id } => {
            let page = session
                .stack_trace(thread_id, 0, STACK_PAGE_SIZE)
                .await
                .map_err(err)?;
            reporter.send(DebugUpdate::Stack {
                thread_id,
                frames: page.frames.iter().map(frame_item).collect(),
            });
        }
        DebugCommand::LoadScopes { frame_id } => {
            let scopes = session.scopes(frame_id).await.map_err(err)?;
            reporter.send(DebugUpdate::Scopes {
                frame_id,
                scopes: scopes.iter().map(scope_item).collect(),
            });
        }
        DebugCommand::LoadVariables {
            reference,
            start,
            count,
            indexed,
        } => {
            let page = VariablesPage {
                start,
                count,
                filter: if indexed {
                    VariablesFilter::Indexed
                } else {
                    VariablesFilter::All
                },
            };
            let items = session.variables(reference, page).await.map_err(err)?;
            reporter.send(DebugUpdate::Variables {
                reference,
                start,
                items: items.iter().map(variable_item).collect(),
            });
        }
        DebugCommand::Evaluate {
            expression,
            frame_id,
            target,
        } => {
            let context = match target {
                EvaluateTarget::Dialog => EvaluateContext::Repl,
                EvaluateTarget::Watch(_) => EvaluateContext::Watch,
            };
            let result = session
                .evaluate(&expression, frame_id, context)
                .await
                .map(|r| VariableItem {
                    name: expression.clone(),
                    value: r.result,
                    type_name: r.type_name,
                    reference: r.variables_reference,
                    indexed: None,
                    evaluate_name: Some(expression),
                })
                .map_err(err);
            reporter.send(DebugUpdate::Evaluated { target, result });
        }
    }
    Ok(())
}

async fn handle_event(session: &mut DebugSession, event: DebugEvent, reporter: &Reporter) -> bool {
    match event {
        DebugEvent::Stopped(info) => {
            if let Ok(threads) = session.threads().await {
                reporter.send(DebugUpdate::Threads(
                    threads
                        .into_iter()
                        .map(|t| ThreadItem {
                            id: t.id,
                            name: t.name,
                        })
                        .collect(),
                ));
            }
            let reason = match info.description {
                Some(description) if info.reason == "exception" => {
                    format!("exception: {description}")
                }
                _ => info.reason,
            };
            reporter.send(DebugUpdate::Status(DebuggerStatus::Suspended {
                reason,
                thread_id: info.thread_id,
            }));
        }
        DebugEvent::Continued { .. } => {
            reporter.send(DebugUpdate::Status(DebuggerStatus::Running));
        }
        DebugEvent::Output { category, text } => {
            let text = redact_sensitive_text(&text);
            let text = match category {
                OutputCategory::Stderr => format!("[stderr] {text}"),
                OutputCategory::Stdout | OutputCategory::Console => text,
            };
            reporter.send(DebugUpdate::Output(text));
        }
        DebugEvent::Breakpoint { status, .. } => {
            let files: Vec<PathBuf> = session
                .breakpoints()
                .files()
                .map(Path::to_path_buf)
                .collect();
            for file in files {
                if status.id.is_some()
                    && session
                        .breakpoint_statuses(&file)
                        .iter()
                        .any(|s| s.id == status.id)
                {
                    report_verified(session, &file, reporter);
                }
            }
        }
        DebugEvent::Exited { exit_code } => {
            reporter.send(DebugUpdate::Output(format!(
                "Process finished with exit code {exit_code}\n"
            )));
        }
        DebugEvent::Terminated => {
            reporter.terminated(None);
            return false;
        }
        DebugEvent::Initialized | DebugEvent::Thread { .. } => {}
    }
    true
}

/// Reports the adapter verification of every breakpoint of `file` (statuses are positional).
fn report_verified(session: &DebugSession, file: &Path, reporter: &Reporter) {
    let lines: Vec<u32> = session
        .breakpoints()
        .for_file(file)
        .map(|b| b.line)
        .collect();
    for (line, status) in lines.into_iter().zip(session.breakpoint_statuses(file)) {
        reporter.send(DebugUpdate::BreakpointVerified {
            file: file.to_path_buf(),
            line,
            verified: status.verified,
        });
    }
}

fn source_breakpoints(lines: &BTreeMap<u32, BreakpointSpec>) -> Vec<SourceBreakpoint> {
    lines
        .iter()
        .map(|(line, spec)| SourceBreakpoint {
            line: *line,
            condition: spec.condition.clone(),
            hit_condition: None,
            log_message: spec.log_message.clone(),
        })
        .collect()
}

fn store_of(breakpoints: &BTreeMap<PathBuf, BTreeMap<u32, BreakpointSpec>>) -> BreakpointStore {
    let mut store = BreakpointStore::new();
    for (file, lines) in breakpoints {
        for breakpoint in source_breakpoints(lines) {
            store.upsert(file, breakpoint);
        }
    }
    store
}

fn frame_item(frame: &DapStackFrame) -> FrameItem {
    FrameItem {
        id: frame.id,
        name: frame.name.clone(),
        path: frame.path(),
        line: frame.line,
    }
}

fn scope_item(scope: &DapScope) -> VariableItem {
    VariableItem {
        name: scope.name.clone(),
        value: String::new(),
        type_name: None,
        reference: scope.variables_reference,
        indexed: scope.indexed_variables,
        evaluate_name: None,
    }
}

fn variable_item(variable: &DapVariable) -> VariableItem {
    VariableItem {
        name: variable.name.clone(),
        value: variable.value.clone(),
        type_name: variable.type_name.clone(),
        reference: variable.variables_reference,
        indexed: variable.indexed_variables,
        evaluate_name: variable.evaluate_name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adapter_endpoints() {
        assert_eq!(
            parse_endpoint("localhost:41234"),
            Some(("localhost".to_owned(), 41234))
        );
        assert_eq!(
            parse_endpoint(":5005"),
            Some(("127.0.0.1".to_owned(), 5005))
        );
        assert_eq!(parse_endpoint("localhost"), None);
        assert_eq!(parse_endpoint("h:0"), None);
    }

    #[test]
    fn maps_breakpoint_specs_to_source_breakpoints() {
        let mut lines = BTreeMap::new();
        lines.insert(
            12,
            BreakpointSpec {
                condition: Some("i == 3".to_owned()),
                ..BreakpointSpec::default()
            },
        );
        lines.insert(
            20,
            BreakpointSpec {
                log_message: Some("i={i}".to_owned()),
                ..BreakpointSpec::default()
            },
        );
        let file = PathBuf::from("/p/A.java");
        let mut all = BTreeMap::new();
        all.insert(file.clone(), lines);
        let store = store_of(&all);
        let args = store.set_breakpoints_arguments(&file);
        assert_eq!(args["breakpoints"][0]["condition"], "i == 3");
        assert_eq!(args["breakpoints"][1]["logMessage"], "i={i}");
    }

    #[tokio::test]
    async fn missing_adapter_reports_a_clear_error() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_commands_tx, commands_rx) = mpsc::unbounded_channel();
        let request = DebugLaunchRequest {
            worktree_id: None,
            session_id: 3,
            label: "App".to_owned(),
            main_class: "com.acme.App".to_owned(),
            target_kind: DebugTargetKind::MainClass,
            target_file: None,
            attach_port: None,
            project_root: None,
            breakpoints: BTreeMap::new(),
        };
        run_session(request, DebugAdapterKind::Jvm, None, commands_rx, tx).await;
        let Some(AppEvent::Debug {
            session_id, update, ..
        }) = rx.recv().await
        else {
            panic!("expected a debug update");
        };
        assert_eq!(session_id, 3);
        assert!(matches!(
            update,
            DebugUpdate::Status(DebuggerStatus::Terminated { message: Some(ref m) })
                if m.contains(DAP_ADAPTER_ENV)
        ));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_commands_tx, commands_rx) = mpsc::unbounded_channel();
        let test_request = DebugLaunchRequest {
            worktree_id: None,
            session_id: 4,
            label: "OrderSpec.creates".to_owned(),
            main_class: "com.acme.OrderSpec#creates".to_owned(),
            target_kind: DebugTargetKind::JvmTest,
            target_file: None,
            attach_port: None,
            project_root: None,
            breakpoints: BTreeMap::new(),
        };
        run_session(test_request, DebugAdapterKind::Jvm, None, commands_rx, tx).await;
        let Some(AppEvent::Debug {
            session_id, update, ..
        }) = rx.recv().await
        else {
            panic!("expected a debug update");
        };
        assert_eq!(session_id, 4);
        assert!(matches!(
            update,
            DebugUpdate::Status(DebuggerStatus::Terminated { message: Some(ref m) })
                if m.contains(DAP_ADAPTER_ENV)
        ));
    }

    #[test]
    fn plans_jvm_test_debug_commands_for_gradle_maven_and_submodules() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(plan_jvm_test_debug_command(tmp.path(), "a.B#c", None).is_err());

        std::fs::write(tmp.path().join("settings.gradle.kts"), "").unwrap();
        let sub = tmp.path().join("api");
        let spec = sub.join("src/test/groovy/com/kova/OrderSpec.groovy");
        std::fs::create_dir_all(spec.parent().unwrap()).unwrap();
        std::fs::write(sub.join("build.gradle.kts"), "").unwrap();
        std::fs::write(&spec, "").unwrap();

        let gradle = plan_jvm_test_debug_command(
            tmp.path(),
            "com.kova.OrderSpec#should cost $10 (#1)",
            Some(&spec),
        )
        .unwrap();
        assert_eq!(
            gradle.args,
            vec![
                ":api:test",
                "--tests",
                "com.kova.OrderSpec.should cost $10 (#1)",
                "--continue",
                "--debug-jvm",
                "--console=plain",
            ]
        );

        std::fs::write(tmp.path().join("pom.xml"), "<project/>").unwrap();
        std::fs::write(sub.join("pom.xml"), "<project/>").unwrap();
        std::fs::write(tmp.path().join("kova.toml"), "build_tool = \"maven\"\n").unwrap();
        let maven =
            plan_jvm_test_debug_command(tmp.path(), "com.kova.OrderSpec#should work", Some(&spec))
                .unwrap();
        assert_eq!(
            maven.args,
            vec![
                "test",
                "-pl",
                "api",
                "-Dtest=com.kova.OrderSpec#should work",
                "-Dsurefire.failIfNoSpecifiedTests=false",
                "-Dmaven.surefire.debug",
                "-B",
            ]
        );
    }

    #[tokio::test]
    async fn missing_node_and_dart_adapters_report_actionable_errors() {
        let wt_node: WorktreeId = serde_json::from_str("\"wt-node\"").unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let node_req = DebugLaunchRequest {
            worktree_id: Some(wt_node.clone()),
            session_id: 11,
            label: "index.ts".to_owned(),
            main_class: "/work/src/index.ts".to_owned(),
            target_kind: DebugTargetKind::NodeScript,
            target_file: Some(PathBuf::from("/work/src/index.ts")),
            attach_port: None,
            project_root: Some(PathBuf::from("/work")),
            breakpoints: BTreeMap::new(),
        };
        run_session(node_req, DebugAdapterKind::Node, None, cmd_rx, tx).await;
        let Some(AppEvent::Debug {
            worktree_id,
            session_id,
            update,
        }) = rx.recv().await
        else {
            panic!("expected node debug update");
        };
        assert_eq!(worktree_id, Some(wt_node));
        assert_eq!(session_id, 11);
        assert!(matches!(
            update,
            DebugUpdate::Status(DebuggerStatus::Terminated { message: Some(ref m) })
                if m.contains(kova_lsp_dap::dap::NODE_DAP_ADAPTER_ENV)
        ));

        let wt_dart: WorktreeId = serde_json::from_str("\"wt-dart\"").unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let dart_req = DebugLaunchRequest {
            worktree_id: Some(wt_dart.clone()),
            session_id: 12,
            label: "counter_test.dart".to_owned(),
            main_class: "/app/test/counter_test.dart".to_owned(),
            target_kind: DebugTargetKind::DartTest,
            target_file: Some(PathBuf::from("/app/test/counter_test.dart")),
            attach_port: None,
            project_root: Some(PathBuf::from("/app")),
            breakpoints: BTreeMap::new(),
        };
        run_session(dart_req, DebugAdapterKind::Dart, None, cmd_rx, tx).await;
        let Some(AppEvent::Debug {
            worktree_id,
            session_id,
            update,
        }) = rx.recv().await
        else {
            panic!("expected dart debug update");
        };
        assert_eq!(worktree_id, Some(wt_dart));
        assert_eq!(session_id, 12);
        assert!(matches!(
            update,
            DebugUpdate::Status(DebuggerStatus::Terminated { message: Some(ref m) })
                if m.contains(kova_lsp_dap::dap::DART_DAP_ADAPTER_ENV)
        ));
    }

    async fn read_dap_frame<R: AsyncRead + Unpin>(
        reader: &mut BufReader<R>,
    ) -> Option<serde_json::Value> {
        use tokio::io::AsyncReadExt;

        let mut content_length: Option<usize> = None;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.ok()?;
            if n == 0 {
                return None;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some(len) = trimmed.strip_prefix("Content-Length:") {
                content_length = len.trim().parse().ok();
            }
        }
        let len = content_length?;
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await.ok()?;
        serde_json::from_slice(&buf).ok()
    }

    async fn write_dap_frame<W: tokio::io::AsyncWrite + Unpin>(
        writer: &mut W,
        payload: &serde_json::Value,
    ) {
        use tokio::io::AsyncWriteExt;

        let body = serde_json::to_vec(payload).unwrap_or_default();
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        drop(writer.write_all(header.as_bytes()).await);
        drop(writer.write_all(&body).await);
        drop(writer.flush().await);
    }

    async fn write_dap_ok<W: tokio::io::AsyncWrite + Unpin>(
        writer: &mut W,
        seq: &mut i64,
        req_seq: i64,
        cmd: &str,
        body: serde_json::Value,
    ) {
        write_dap_frame(
            writer,
            &serde_json::json!({
                "seq": *seq,
                "type": "response",
                "request_seq": req_seq,
                "success": true,
                "command": cmd,
                "body": body,
            }),
        )
        .await;
        *seq += 1;
    }

    async fn spawn_fake_dap_server(tag: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut seq = 1i64;
            while let Some(msg) = read_dap_frame(&mut reader).await {
                let req_seq = msg
                    .get("seq")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0);
                let cmd = msg
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                match cmd {
                    "initialize" => {
                        write_dap_ok(
                            &mut write_half,
                            &mut seq,
                            req_seq,
                            "initialize",
                            serde_json::json!({ "supportsConfigurationDoneRequest": true }),
                        )
                        .await;
                        write_dap_frame(
                            &mut write_half,
                            &serde_json::json!({ "seq": seq, "type": "event", "event": "initialized" }),
                        )
                        .await;
                        seq += 1;
                    }
                    "configurationDone" => {
                        write_dap_ok(
                            &mut write_half,
                            &mut seq,
                            req_seq,
                            "configurationDone",
                            serde_json::json!({}),
                        )
                        .await;
                        write_dap_frame(
                            &mut write_half,
                            &serde_json::json!({
                                "seq": seq,
                                "type": "event",
                                "event": "output",
                                "body": { "category": "stdout", "output": format!("DBG-{tag}-READY\n") }
                            }),
                        )
                        .await;
                        seq += 1;
                    }
                    "evaluate" => {
                        let expr = msg
                            .pointer("/arguments/expression")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        write_dap_ok(
                            &mut write_half,
                            &mut seq,
                            req_seq,
                            "evaluate",
                            serde_json::json!({ "result": format!("{tag}:{expr}"), "variablesReference": 0 }),
                        )
                        .await;
                    }
                    "disconnect" | "terminate" => {
                        write_dap_ok(
                            &mut write_half,
                            &mut seq,
                            req_seq,
                            cmd,
                            serde_json::json!({}),
                        )
                        .await;
                        break;
                    }
                    _ => {
                        write_dap_ok(
                            &mut write_half,
                            &mut seq,
                            req_seq,
                            cmd,
                            serde_json::json!({}),
                        )
                        .await;
                    }
                }
            }
        });
        format!("127.0.0.1:{}", addr.port())
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "end-to-end two-worktree fake TCP DAP server isolation test"
    )]
    async fn two_worktrees_isolate_concurrent_debug_sessions_and_stop() {
        let jvm_addr = spawn_fake_dap_server("ALPHA").await;
        let node_addr = spawn_fake_dap_server("BETA").await;
        let wt_a: WorktreeId = serde_json::from_str("\"wt-dbg-alpha\"").unwrap();
        let wt_b: WorktreeId = serde_json::from_str("\"wt-dbg-beta\"").unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let resolver: AdapterResolver = Arc::new(move |kind| match kind {
            DebugAdapterKind::Jvm => Some(jvm_addr.clone()),
            DebugAdapterKind::Node => Some(node_addr.clone()),
            DebugAdapterKind::Dart => None,
        });
        let sink = debug_command_sink_with_resolver(Handle::current(), tx, resolver);

        sink(
            101,
            DebugCommand::Start(DebugLaunchRequest {
                worktree_id: Some(wt_a.clone()),
                session_id: 101,
                label: "AlphaApp".to_owned(),
                main_class: "com.acme.AlphaApp".to_owned(),
                target_kind: DebugTargetKind::MainClass,
                target_file: None,
                attach_port: None,
                project_root: None,
                breakpoints: BTreeMap::new(),
            }),
        );
        sink(
            202,
            DebugCommand::Start(DebugLaunchRequest {
                worktree_id: Some(wt_b.clone()),
                session_id: 202,
                label: "beta.ts".to_owned(),
                main_class: "/beta/index.ts".to_owned(),
                target_kind: DebugTargetKind::NodeScript,
                target_file: Some(PathBuf::from("/beta/index.ts")),
                attach_port: None,
                project_root: None,
                breakpoints: BTreeMap::new(),
            }),
        );

        let mut alpha_ready = false;
        let mut beta_ready = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while (!alpha_ready || !beta_ready) && tokio::time::Instant::now() < deadline {
            if let Ok(Some(AppEvent::Debug {
                worktree_id,
                session_id,
                update: DebugUpdate::Output(text),
            })) = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
            {
                if worktree_id.as_ref() == Some(&wt_a) {
                    assert_eq!(session_id, 101);
                    assert!(!text.contains("BETA"), "beta leaked into alpha: {text}");
                    if text.contains("DBG-ALPHA-READY") {
                        alpha_ready = true;
                    }
                } else if worktree_id.as_ref() == Some(&wt_b) {
                    assert_eq!(session_id, 202);
                    assert!(!text.contains("ALPHA"), "alpha leaked into beta: {text}");
                    if text.contains("DBG-BETA-READY") {
                        beta_ready = true;
                    }
                }
            }
        }
        assert!(
            alpha_ready && beta_ready,
            "both worktree debug sessions must start"
        );

        // Stop worktree A; worktree B must remain alive and handle Evaluate.
        sink(101, DebugCommand::Stop);
        sink(
            202,
            DebugCommand::Evaluate {
                expression: "1+1".to_owned(),
                frame_id: None,
                target: EvaluateTarget::Dialog,
            },
        );

        let mut alpha_terminated = false;
        let mut beta_evaluated = false;
        let mut beta_terminated = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while (!alpha_terminated || !beta_evaluated) && tokio::time::Instant::now() < deadline {
            if let Ok(Some(AppEvent::Debug {
                worktree_id,
                session_id,
                update,
            })) = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
            {
                match (worktree_id.as_ref(), session_id, update) {
                    (Some(id), 101, DebugUpdate::Status(DebuggerStatus::Terminated { .. }))
                        if id == &wt_a =>
                    {
                        alpha_terminated = true;
                    }
                    (Some(id), 202, DebugUpdate::Status(DebuggerStatus::Terminated { .. }))
                        if id == &wt_b =>
                    {
                        beta_terminated = true;
                    }
                    (
                        Some(id),
                        202,
                        DebugUpdate::Evaluated {
                            target: EvaluateTarget::Dialog,
                            result: Ok(var),
                        },
                    ) if id == &wt_b => {
                        assert_eq!(var.value, "BETA:1+1");
                        beta_evaluated = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            alpha_terminated,
            "worktree A debug session should terminate"
        );
        assert!(
            !beta_terminated,
            "stopping worktree A must not terminate worktree B"
        );
        assert!(
            beta_evaluated,
            "worktree B debug session must remain interactive"
        );

        // Clean up worktree B.
        sink(202, DebugCommand::Stop);
    }

    #[test]
    fn builds_js_test_vitest_jest_and_react_browser_targets() {
        let vitest_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            vitest_dir.path().join("package.json"),
            r#"{"devDependencies":{"vitest":"^2.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(vitest_dir.path().join("pnpm-lock.yaml"), "").unwrap();

        let vitest_req = DebugLaunchRequest {
            worktree_id: None,
            session_id: 1,
            label: "Button renders".to_owned(),
            main_class: "Button renders".to_owned(),
            target_kind: DebugTargetKind::JsTest,
            target_file: Some(vitest_dir.path().join("src/Button.test.tsx")),
            attach_port: None,
            project_root: Some(vitest_dir.path().to_path_buf()),
            breakpoints: BTreeMap::new(),
        };
        let DebugTarget::Launch(vitest_args) =
            build_debug_target(DebugAdapterKind::Node, &vitest_req, None)
        else {
            panic!("expected launch target for Vitest");
        };
        assert_eq!(vitest_args["type"], "pwa-node");
        assert_eq!(vitest_args["runtimeExecutable"], "pnpm");
        assert_eq!(vitest_args["sourceMaps"], true);
        assert!(
            vitest_args["runtimeArgs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "--pool=forks")
        );

        let jest_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            jest_dir.path().join("package.json"),
            r#"{"devDependencies":{"jest":"^29.0.0"}}"#,
        )
        .unwrap();
        let jest_req = DebugLaunchRequest {
            worktree_id: None,
            session_id: 2,
            label: "App mounts".to_owned(),
            main_class: "App mounts".to_owned(),
            target_kind: DebugTargetKind::JsTest,
            target_file: Some(jest_dir.path().join("src/App.test.tsx")),
            attach_port: None,
            project_root: Some(jest_dir.path().to_path_buf()),
            breakpoints: BTreeMap::new(),
        };
        let DebugTarget::Launch(jest_args) =
            build_debug_target(DebugAdapterKind::Node, &jest_req, None)
        else {
            panic!("expected launch target for Jest");
        };
        assert_eq!(jest_args["type"], "pwa-node");
        assert_eq!(jest_args["sourceMaps"], true);
        assert!(
            jest_args["runtimeArgs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "--runInBand")
        );

        let browser_req = DebugLaunchRequest {
            worktree_id: None,
            session_id: 3,
            label: "Debug dev (localhost:5180)".to_owned(),
            main_class: "http://localhost:5180".to_owned(),
            target_kind: DebugTargetKind::ReactBrowser,
            target_file: None,
            attach_port: None,
            project_root: Some(vitest_dir.path().to_path_buf()),
            breakpoints: BTreeMap::new(),
        };
        let DebugTarget::Launch(browser_args) =
            build_debug_target(DebugAdapterKind::Node, &browser_req, None)
        else {
            panic!("expected launch target for React browser");
        };
        assert_eq!(browser_args["type"], "pwa-chrome");
        assert_eq!(browser_args["url"], "http://localhost:5180");
        assert_eq!(
            browser_args["webRoot"],
            vitest_dir.path().display().to_string()
        );
        assert_eq!(browser_args["sourceMaps"], true);
    }
}
