//! Host side of `Build Project` (`KOVA-058`), the *Test Runner* (`KOVA-040`) and the default
//! project run `▶` (`KOVA-083`): executes [`BuildRunRequest`]s, [`TestRunRequest`]s and
//! [`ProjectRunRequest`]s from the shell on the `tokio` runtime through `kova_lsp_dap::bsp`
//! (BSP, or Gradle / Maven / Cargo) and reports event batches back as [`AppEvent`]s.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use kova_buffer::Buffer;
use kova_config::{
    ChildProcessEnvironment, ProjectBuildTool, ProjectConfig, RunConfigKind, WorktreePathBoundary,
    redact_sensitive_text,
};
use kova_core::{
    ListeningEndpoint, PortOffsetConfig, PortReservationRequest, WorktreeId, WorktreePortRegistry,
};
use kova_lsp_dap::bsp::{
    BspEvent, BspMessageLevel, BuildRequest as BspBuildRequest, RunControl,
    TestRunRequest as BspRunRequest, run_build, run_project, run_tests,
};
use kova_lsp_dap::lsp::lsp_uri_to_path;
use kova_toolchain::{ToolchainEnvOptions, resolve_executable, resolve_toolchain_env};
use kova_tools::junit::{
    BuildTool, CompilerOutputParser, OutputStream, RunEvent, TestEvent,
    detect_run_plan_with_port_offset, node_script_run_plan,
};
use kova_tools::port_probe::{
    DEFAULT_TCP_PROBE_TIMEOUT, OutputPortMonitor, PortProbeEvent, probe_tcp_listening,
};
use kova_ui::{
    BuildEvent, BuildRunRequest, BuildRunSink, CancelRunKind, CancelRunRequest, CancelRunSink,
    ProblemEntry, ProblemSeverity, ProjectRunRequest, ProjectRunSink, TestRunRequest, TestRunSink,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::{AppEvent, io};

/// Maximum number of events forwarded to the UI thread in one batch.
const MAX_BATCH: usize = 512;

/// Aborts the inner runner task whenever the enclosing build/test future is aborted or dropped.
struct AbortOnDrop(Option<JoinHandle<()>>);

impl AbortOnDrop {
    fn new(handle: JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    async fn finish(mut self) {
        if let Some(handle) = self.0.take() {
            drop(handle.await);
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Host executors installed on the shell by [`run_sinks`].
pub struct RunSinks {
    /// Test runs (`KOVA-040`).
    pub test: TestRunSink,
    /// `Build Project` (`KOVA-058`).
    pub build: BuildRunSink,
    /// Default project run `▶` (`KOVA-083`).
    pub project: ProjectRunSink,
    /// `Stop` (`■` / `Cmd+F2`).
    pub cancel: CancelRunSink,
    /// Shared per-worktree port registry (`KOVA-105`).
    pub port_registry: Arc<Mutex<WorktreePortRegistry>>,
}

/// Deterministic RAII guard releasing a worktree's port reservation on exit, stop, crash, or abort.
struct PortReservationGuard {
    registry: Arc<Mutex<WorktreePortRegistry>>,
    worktree_id: WorktreeId,
    run_id: u64,
    events: mpsc::UnboundedSender<AppEvent>,
    released: bool,
}

impl PortReservationGuard {
    const fn new(
        registry: Arc<Mutex<WorktreePortRegistry>>,
        worktree_id: WorktreeId,
        run_id: u64,
        events: mpsc::UnboundedSender<AppEvent>,
    ) -> Self {
        Self {
            registry,
            worktree_id,
            run_id,
            events,
            released: false,
        }
    }

    fn finish(&mut self, exit_code: Option<i32>) {
        if self.released {
            return;
        }
        self.released = true;
        let badge = self
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release_on_exit(&self.worktree_id, self.run_id, exit_code);
        if let Some(badge) = badge {
            drop(self.events.send(AppEvent::WorktreePortBadge {
                worktree_id: Some(self.worktree_id.clone()),
                run_id: self.run_id,
                badge: Some(badge),
            }));
        }
    }
}

impl Drop for PortReservationGuard {
    fn drop(&mut self) {
        self.finish(None);
    }
}

impl std::fmt::Debug for RunSinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunSinks").finish_non_exhaustive()
    }
}

/// Active default project run: its task and the control stopping its process group.
struct ActiveProjectRun {
    task: JoinHandle<()>,
    control: RunControl,
}

/// Creates coordinated test, build, project-run and cancel handles backed by `runtime` and
/// reporting into `events` (`KOVA-058`, `KOVA-083`).
#[must_use]
pub fn run_sinks(runtime: Handle, events: mpsc::UnboundedSender<AppEvent>) -> RunSinks {
    run_sinks_with_grace(runtime, events, kova_lsp_dap::bsp::STOP_GRACE)
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "the sender is cloned into separate asynchronous run sinks"
)]
fn run_sinks_with_grace(
    runtime: Handle,
    events: mpsc::UnboundedSender<AppEvent>,
    stop_grace: std::time::Duration,
) -> RunSinks {
    let active_test: Arc<Mutex<HashMap<Option<WorktreeId>, JoinHandle<()>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let active_build: Arc<Mutex<HashMap<Option<WorktreeId>, JoinHandle<()>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let active_run: Arc<Mutex<HashMap<Option<WorktreeId>, ActiveProjectRun>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let port_registry = Arc::new(Mutex::new(WorktreePortRegistry::new()));

    let project_sink: ProjectRunSink = {
        let runtime = runtime.clone();
        let events = events.clone();
        let active_run = Arc::clone(&active_run);
        let port_registry = Arc::clone(&port_registry);
        Arc::new(move |mut request: ProjectRunRequest| {
            let key = request.worktree_id.clone();
            let Ok((port_guard, configured_port)) = prepare_worktree_port_reservation(
                &mut request,
                &active_run,
                &port_registry,
                &events,
            ) else {
                return;
            };

            let control = RunControl::new(stop_grace);
            let task = runtime.spawn(execute_project_run(
                request,
                control.clone(),
                events.clone(),
                Arc::clone(&port_registry),
                port_guard,
                configured_port,
            ));
            if let Some(previous) = active_run
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, ActiveProjectRun { task, control })
            {
                // Dropping the run future kills its process group.
                previous.control.stop();
                previous.task.abort();
            }
        })
    };

    let test_sink: TestRunSink = {
        let runtime = runtime.clone();
        let events = events.clone();
        let active_test = Arc::clone(&active_test);
        Arc::new(move |request: TestRunRequest| {
            let key = request.worktree_id.clone();
            let task = runtime.spawn(execute_test(request, events.clone()));
            if let Some(previous) = active_test
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, task)
            {
                previous.abort();
            }
        })
    };

    let build_sink: BuildRunSink = {
        let runtime = runtime.clone();
        let events = events.clone();
        let active_build = Arc::clone(&active_build);
        Arc::new(move |request: BuildRunRequest| {
            let key = request.worktree_id.clone();
            let task = runtime.spawn(execute_build(request, events.clone()));
            if let Some(previous) = active_build
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, task)
            {
                previous.abort();
            }
        })
    };

    let cancel_sink: CancelRunSink = Arc::new(move |request: CancelRunRequest| {
        cancel_worktree_run(request, &runtime, &active_run, &active_build, &active_test);
    });

    RunSinks {
        test: test_sink,
        build: build_sink,
        project: project_sink,
        cancel: cancel_sink,
        port_registry,
    }
}

fn prepare_worktree_port_reservation(
    request: &mut ProjectRunRequest,
    active_run: &Arc<Mutex<HashMap<Option<WorktreeId>, ActiveProjectRun>>>,
    port_registry: &Arc<Mutex<WorktreePortRegistry>>,
    events: &mpsc::UnboundedSender<AppEvent>,
) -> Result<(Option<PortReservationGuard>, Option<u16>), ()> {
    let Some(wt_id) = request.worktree_id.clone() else {
        return Ok((None, None));
    };
    let key = Some(wt_id.clone());
    let (reserve_result, config) = {
        let mut reg = port_registry.lock().unwrap_or_else(PoisonError::into_inner);
        let config = request.port_config.clone().unwrap_or_else(|| {
            let mut auto = PortOffsetConfig::for_worktree(&wt_id, None);
            if let Some(free_offset) = reg.next_available_offset(&wt_id, auto.port_offset) {
                auto.port_offset = free_offset;
            }
            auto
        });
        let result = if let Err(err) = has_other_worktree_port_conflict(&reg, &wt_id, &config) {
            Err(err)
        } else {
            if let Some(previous) = active_run
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key)
            {
                previous.control.stop();
                previous.task.abort();
            }
            reg.release_all_for_worktree(&wt_id);
            reg.reserve(PortReservationRequest {
                worktree_id: wt_id.clone(),
                run_id: request.run_id,
                service_label: "Run".to_owned(),
                config: config.clone(),
            })
        };
        (result, config)
    };

    match reserve_result {
        Ok(reservation) => {
            let configured_port = reservation.configured_port;
            if let Ok(explicit_env) = config.explicit_env_vars() {
                for (env_key, env_value) in explicit_env {
                    request.env.entry(env_key).or_insert(env_value);
                }
            }
            drop(events.send(AppEvent::WorktreePortBadge {
                worktree_id: Some(wt_id.clone()),
                run_id: request.run_id,
                badge: Some(reservation.to_badge()),
            }));
            let guard = PortReservationGuard::new(
                Arc::clone(port_registry),
                wt_id,
                request.run_id,
                events.clone(),
            );
            Ok((Some(guard), configured_port))
        }
        Err(conflict) => {
            drop(events.send(AppEvent::ProjectRunEvents {
                worktree_id: request.worktree_id.clone(),
                run_id: request.run_id,
                events: vec![RunEvent::Finished {
                    exit_code: None,
                    message: Some(format!(
                        "Port reservation conflict before start: {conflict}"
                    )),
                }],
            }));
            Err(())
        }
    }
}

fn has_other_worktree_port_conflict(
    registry: &WorktreePortRegistry,
    worktree_id: &WorktreeId,
    config: &PortOffsetConfig,
) -> Result<(), kova_core::PortConflictError> {
    let configured_port = config.configured_port()?;
    for existing in registry.all_reservations() {
        if &existing.worktree_id == worktree_id {
            continue;
        }
        if existing.configured_offset == config.port_offset {
            return Err(kova_core::PortConflictError::OffsetConflict {
                requested_worktree: worktree_id.clone(),
                offset: config.port_offset,
                owner_worktree: existing.worktree_id.clone(),
                owner_run_id: existing.run_id,
            });
        }
        if let Some(port) = configured_port
            && (existing.configured_port == Some(port) || existing.active_port() == Some(port))
        {
            return Err(kova_core::PortConflictError::PortConflict {
                requested_worktree: worktree_id.clone(),
                port,
                owner_worktree: existing.worktree_id.clone(),
                owner_run_id: existing.run_id,
            });
        }
    }
    Ok(())
}

fn cancel_worktree_run(
    request: CancelRunRequest,
    runtime: &Handle,
    active_run: &Arc<Mutex<HashMap<Option<WorktreeId>, ActiveProjectRun>>>,
    active_build: &Arc<Mutex<HashMap<Option<WorktreeId>, JoinHandle<()>>>>,
    active_test: &Arc<Mutex<HashMap<Option<WorktreeId>, JoinHandle<()>>>>,
) {
    let CancelRunRequest { worktree_id, kind } = request;
    if kind == CancelRunKind::HotReload {
        let control = active_run
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&worktree_id)
            .map(|run| run.control.clone());
        if let Some(control) = control {
            drop(runtime.spawn(async move {
                let _ = control.hot_reload().await;
            }));
        }
        return;
    }
    if matches!(kind, CancelRunKind::Run | CancelRunKind::All) {
        let guard = active_run.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(run) = guard.get(&worktree_id) {
            // SIGTERM → grace → SIGKILL; the run reports `Finished` once the group exited.
            run.control.stop();
        }
    }
    if matches!(kind, CancelRunKind::Build | CancelRunKind::All)
        && let Some(task) = active_build
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&worktree_id)
    {
        task.abort();
    }
    if matches!(kind, CancelRunKind::Test | CancelRunKind::All)
        && let Some(task) = active_test
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&worktree_id)
    {
        task.abort();
    }
}

/// Creates a standalone [`TestRunSink`] installed on the shell.
///
/// Starting a run aborts the previous one (its build process is killed on drop).
#[must_use]
pub fn test_run_sink(runtime: Handle, events: mpsc::UnboundedSender<AppEvent>) -> TestRunSink {
    run_sinks(runtime, events).test
}

/// `main_class` of the first `java_main` run configuration in `kova.toml` (disambiguates
/// several `main` classes for `▶`).
fn configured_main_class(project_root: &Path) -> Option<String> {
    let cfg = ProjectConfig::load_optional(project_root).ok().flatten()?;
    cfg.run_configurations
        .into_iter()
        .find(|c| c.kind == RunConfigKind::JavaMain)
        .and_then(|c| c.main_class)
        .filter(|m| !m.trim().is_empty())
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

async fn flush_pending_saves(pending_saves: Vec<(PathBuf, String)>) {
    for (path, text) in pending_saves {
        let snapshot = Buffer::from_text(&text).snapshot();
        drop(io::atomic_write_snapshot(&path, snapshot).await);
    }
}

async fn execute_build(request: BuildRunRequest, events: mpsc::UnboundedSender<AppEvent>) {
    let worktree_id = request.worktree_id;
    let run_id = request.run_id;
    drop(events.send(AppEvent::ClearBuildProblems {
        worktree_id: worktree_id.clone(),
    }));
    flush_pending_saves(request.pending_saves).await;

    let Some(project_root) = request.project_root.clone() else {
        drop(events.send(AppEvent::BuildEvents {
            worktree_id,
            run_id,
            events: vec![BuildEvent::Finished {
                success: false,
                duration_ms: 0,
                message: Some("Open a Gradle, Maven, or Cargo project to build".to_owned()),
            }],
        }));
        return;
    };

    if let Some(command) = request.command {
        execute_explicit_build(
            worktree_id,
            request.run_id,
            &request.label,
            command,
            request.env,
            events,
        )
        .await;
        return;
    }

    let started = Instant::now();
    let build_tool = map_project_build_tool(&project_root);
    let bsp_request = BspBuildRequest {
        project_root: project_root.clone(),
        env: request.env,
        build_tool,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let runner = AbortOnDrop::new(tokio::spawn(async move {
        drop(run_build(bsp_request, tx).await);
    }));
    let mut parser = CompilerOutputParser::new();

    while let Some(first) = rx.recv().await {
        let mut batch = Vec::new();
        route_build(
            first,
            worktree_id.as_ref(),
            &project_root,
            started,
            &mut parser,
            &mut batch,
            &events,
        );
        while batch.len() < MAX_BATCH {
            let Ok(next) = rx.try_recv() else {
                break;
            };
            route_build(
                next,
                worktree_id.as_ref(),
                &project_root,
                started,
                &mut parser,
                &mut batch,
                &events,
            );
        }
        if !batch.is_empty()
            && events
                .send(AppEvent::BuildEvents {
                    worktree_id: worktree_id.clone(),
                    run_id,
                    events: batch,
                })
                .is_err()
        {
            return;
        }
    }
    runner.finish().await;
}

struct PreparedExplicitBuild {
    working_directory: PathBuf,
    program: PathBuf,
    args: Vec<String>,
    env: std::collections::BTreeMap<String, String>,
}

fn prepare_explicit_build_process(
    command: kova_core::BuildToolCommand,
    env: std::collections::BTreeMap<String, String>,
) -> Result<PreparedExplicitBuild, (String, &'static str)> {
    let boundary = WorktreePathBoundary::new(&command.working_directory, &[]).map_err(|error| {
        (
            format!("invalid worktree root: {error}"),
            "invalid worktree root",
        )
    })?;
    let working_directory = boundary.root().to_path_buf();
    let toolchain = resolve_toolchain_env(&ToolchainEnvOptions {
        project_root: Some(working_directory.clone()),
        ..ToolchainEnvOptions::default()
    });
    let mut env_vars = toolchain.vars;
    env_vars.extend(env);
    let effective_path = env_vars
        .get("PATH")
        .map_or_else(OsString::new, OsString::from);
    let (program, args) =
        resolve_explicit_build_program(&command.program, command.args, &effective_path);
    let child_env = ChildProcessEnvironment::from_process(&env_vars)
        .map_err(|error| (error.to_string(), "process environment rejected"))?;
    Ok(PreparedExplicitBuild {
        working_directory,
        program,
        args,
        env: child_env.variables().clone(),
    })
}

fn send_explicit_build_failure(
    events: &mpsc::UnboundedSender<AppEvent>,
    worktree_id: Option<WorktreeId>,
    run_id: u64,
    label: &str,
    detail: String,
    summary: String,
) {
    drop(events.send(AppEvent::BuildEvents {
        worktree_id,
        run_id,
        events: vec![
            BuildEvent::Started {
                label: label.to_owned(),
            },
            BuildEvent::Output {
                stream: OutputStream::Stderr,
                text: detail,
                target: None,
            },
            BuildEvent::Finished {
                success: false,
                duration_ms: 0,
                message: Some(summary),
            },
        ],
    }));
}

async fn execute_explicit_build(
    worktree_id: Option<WorktreeId>,
    run_id: u64,
    label: &str,
    command: kova_core::BuildToolCommand,
    env: std::collections::BTreeMap<String, String>,
    events: mpsc::UnboundedSender<AppEvent>,
) {
    let started = Instant::now();
    let prepared = match prepare_explicit_build_process(command, env) {
        Ok(prepared) => prepared,
        Err((detail, summary)) => {
            send_explicit_build_failure(
                &events,
                worktree_id,
                run_id,
                label,
                detail,
                summary.to_owned(),
            );
            return;
        }
    };
    let PreparedExplicitBuild {
        working_directory,
        program,
        args,
        env: child_env,
    } = prepared;
    let mut child = match Command::new(&program)
        .args(&args)
        .current_dir(&working_directory)
        .env_clear()
        .envs(&child_env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            send_explicit_build_failure(
                &events,
                worktree_id,
                run_id,
                label,
                format!("Failed to start {}: {error}", program.display()),
                error.to_string(),
            );
            return;
        }
    };
    drop(events.send(AppEvent::BuildEvents {
        worktree_id: worktree_id.clone(),
        run_id,
        events: vec![BuildEvent::Started {
            label: label.to_owned(),
        }],
    }));
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (line_tx, mut line_rx) = mpsc::unbounded_channel();
    if let Some(stdout) = stdout {
        forward_build_output(stdout, OutputStream::Stdout, line_tx.clone());
    }
    if let Some(stderr) = stderr {
        forward_build_output(stderr, OutputStream::Stderr, line_tx.clone());
    }
    drop(line_tx);
    while let Some((stream, text)) = line_rx.recv().await {
        if events
            .send(AppEvent::BuildEvents {
                worktree_id: worktree_id.clone(),
                run_id,
                events: vec![BuildEvent::Output {
                    stream,
                    text: redact_sensitive_text(&text),
                    target: None,
                }],
            })
            .is_err()
        {
            return;
        }
    }
    let status = child.wait().await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (success, message) = match status {
        Ok(status) => (
            status.success(),
            (!status.success()).then(|| format!("Build exited with {status}")),
        ),
        Err(error) => (false, Some(error.to_string())),
    };
    drop(events.send(AppEvent::BuildEvents {
        worktree_id,
        run_id,
        events: vec![BuildEvent::Finished {
            success,
            duration_ms,
            message,
        }],
    }));
}

fn resolve_explicit_build_program(
    requested_program: &Path,
    mut args: Vec<String>,
    effective_path: &std::ffi::OsStr,
) -> (PathBuf, Vec<String>) {
    let mut program = resolve_executable(requested_program, effective_path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if let Ok(metadata) = std::fs::metadata(&program)
            && metadata.is_file()
            && metadata.permissions().mode() & 0o111 == 0
        {
            args.insert(0, program.to_string_lossy().into_owned());
            program = PathBuf::from("/bin/sh");
        }
    }
    (program, args)
}

fn forward_build_output<R>(
    pipe: R,
    stream: OutputStream,
    sender: mpsc::UnboundedSender<(OutputStream, String)>,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(pipe).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if sender.send((stream, line)).is_err() {
                break;
            }
        }
    });
}

#[allow(
    clippy::too_many_lines,
    reason = "coordinates project run streaming, output/TCP listener probing, and deterministic port release"
)]
async fn execute_project_run(
    request: ProjectRunRequest,
    control: RunControl,
    events: mpsc::UnboundedSender<AppEvent>,
    port_registry: Arc<Mutex<WorktreePortRegistry>>,
    mut port_guard: Option<PortReservationGuard>,
    configured_port: Option<u16>,
) {
    let worktree_id = request.worktree_id;
    let run_id = request.run_id;
    flush_pending_saves(request.pending_saves).await;
    let root = request.project_root;
    let node_port_offset = request
        .port_config
        .as_ref()
        .filter(|cfg| cfg.base_port.is_some() && cfg.port_offset > 0)
        .map(|cfg| cfg.port_offset);
    let plan = if let Some(script_name) = request.script.as_deref() {
        node_script_run_plan(&root, script_name, node_port_offset)
    } else {
        detect_run_plan_with_port_offset(
            &root,
            map_project_build_tool(&root),
            configured_main_class(&root).as_deref(),
            node_port_offset,
        )
    };
    let plan = match plan {
        Ok(plan) => plan,
        Err(err) => {
            if let Some(guard) = port_guard.as_mut() {
                guard.finish(None);
            }
            // No silent fallback to tests (`KOVA-083`): explain why nothing runs.
            drop(events.send(AppEvent::ProjectRunEvents {
                worktree_id,
                run_id,
                events: vec![RunEvent::Finished {
                    exit_code: None,
                    message: Some(err.to_string()),
                }],
            }));
            return;
        }
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let runner = AbortOnDrop::new(tokio::spawn(async move {
        run_project(plan, request.env, control, tx).await;
    }));

    let (probe_tx, mut probe_rx) = mpsc::unbounded_channel::<ListeningEndpoint>();
    let _probe_task = configured_port.map(|port| {
        AbortOnDrop::new(tokio::spawn(async move {
            loop {
                if probe_tcp_listening("127.0.0.1", port, DEFAULT_TCP_PROBE_TIMEOUT).await {
                    drop(probe_tx.send(ListeningEndpoint::http_localhost(port)));
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            }
        }))
    });

    let mut monitor = OutputPortMonitor::new();
    let mut probe_open = configured_port.is_some();

    loop {
        tokio::select! {
            maybe_first = rx.recv() => {
                let Some(first) = maybe_first else {
                    break;
                };
                let mut batch = vec![first];
                while batch.len() < MAX_BATCH {
                    let Ok(next) = rx.try_recv() else {
                        break;
                    };
                    batch.push(next);
                }

                let mut conflict_warnings = Vec::new();
                let mut finished_exit_code: Option<Option<i32>> = None;
                if let Some(wt_id) = worktree_id.as_ref() {
                    for event in &batch {
                        match event {
                            RunEvent::Line { text, .. } => {
                                if let Some(PortProbeEvent::Listening { endpoint }) =
                                    monitor.observe_line(text)
                                {
                                    report_listening_endpoint(
                                        &port_registry,
                                        wt_id,
                                        run_id,
                                        endpoint,
                                        &events,
                                        &mut conflict_warnings,
                                    );
                                }
                            }
                            RunEvent::Finished { exit_code, .. } => {
                                drop(monitor.observe_exit(*exit_code));
                                finished_exit_code = Some(*exit_code);
                            }
                            RunEvent::Started { .. } => {}
                        }
                    }
                }
                batch.extend(conflict_warnings);

                if let Some(exit_code) = finished_exit_code
                    && let Some(guard) = port_guard.as_mut()
                {
                    guard.finish(exit_code);
                }

                if events
                    .send(AppEvent::ProjectRunEvents {
                        worktree_id: worktree_id.clone(),
                        run_id,
                        events: batch,
                    })
                    .is_err()
                {
                    return;
                }
            }
            maybe_endpoint = probe_rx.recv(), if probe_open => {
                if let Some(endpoint) = maybe_endpoint {
                    probe_open = false;
                    if let Some(wt_id) = worktree_id.as_ref()
                        && let Some(PortProbeEvent::Listening { endpoint }) =
                            monitor.observe_probed_endpoint(endpoint)
                    {
                        let mut conflict_warnings = Vec::new();
                        report_listening_endpoint(
                            &port_registry,
                            wt_id,
                            run_id,
                            endpoint,
                            &events,
                            &mut conflict_warnings,
                        );
                        if !conflict_warnings.is_empty() {
                            drop(events.send(AppEvent::ProjectRunEvents {
                                worktree_id: worktree_id.clone(),
                                run_id,
                                events: conflict_warnings,
                            }));
                        }
                    }
                } else {
                    probe_open = false;
                }
            }
        }
    }
    if let Some(guard) = port_guard.as_mut() {
        guard.finish(None);
    }
    runner.finish().await;
}

fn report_listening_endpoint(
    port_registry: &Arc<Mutex<WorktreePortRegistry>>,
    worktree_id: &WorktreeId,
    run_id: u64,
    endpoint: ListeningEndpoint,
    events: &mpsc::UnboundedSender<AppEvent>,
    conflict_warnings: &mut Vec<RunEvent>,
) {
    let result = port_registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .mark_listening(worktree_id, run_id, endpoint);
    match result {
        Ok(updated) => {
            drop(events.send(AppEvent::WorktreePortBadge {
                worktree_id: Some(worktree_id.clone()),
                run_id,
                badge: Some(updated.to_badge()),
            }));
        }
        Err(conflict) => {
            conflict_warnings.push(RunEvent::Line {
                stream: OutputStream::Stderr,
                text: format!("Port listener conflict: {conflict}"),
            });
        }
    }
}

async fn execute_test(request: TestRunRequest, events: mpsc::UnboundedSender<AppEvent>) {
    let worktree_id = request.worktree_id;
    let run_id = request.run_id;
    drop(events.send(AppEvent::ClearBuildProblems {
        worktree_id: worktree_id.clone(),
    }));
    flush_pending_saves(request.pending_saves).await;

    let Some(project_root) = request.project_root.clone() else {
        drop(events.send(AppEvent::TestEvents {
            worktree_id,
            run_id,
            events: vec![TestEvent::RunFinished {
                success: false,
                message: Some("Open a Gradle, Maven, or Cargo project to run tests".to_owned()),
            }],
        }));
        return;
    };
    let build_tool = map_project_build_tool(&project_root);
    // `Tests ✓` (every test, no file scope) runs through the build tool CLI (`KOVA-083`).
    let prefer_cli = request.targets.is_empty() && request.file.is_none();
    let bsp_request = BspRunRequest {
        project_root: project_root.clone(),
        targets: request.targets,
        file: request.file,
        vm_options: request.vm_options,
        env: request.env,
        build_tool,
        prefer_cli,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let runner = AbortOnDrop::new(tokio::spawn(async move {
        // Errors are reported to the run console through `RunFinished`.
        drop(run_tests(bsp_request, tx).await);
    }));
    while let Some(first) = rx.recv().await {
        let mut batch = Vec::new();
        route_test(
            first,
            worktree_id.as_ref(),
            &project_root,
            &mut batch,
            &events,
        );
        while batch.len() < MAX_BATCH {
            let Ok(next) = rx.try_recv() else {
                break;
            };
            route_test(
                next,
                worktree_id.as_ref(),
                &project_root,
                &mut batch,
                &events,
            );
        }
        if !batch.is_empty()
            && events
                .send(AppEvent::TestEvents {
                    worktree_id: worktree_id.clone(),
                    run_id,
                    events: batch,
                })
                .is_err()
        {
            return;
        }
    }
    runner.finish().await;
}

fn route_build(
    event: BspEvent,
    worktree_id: Option<&WorktreeId>,
    project_root: &Path,
    started: Instant,
    parser: &mut CompilerOutputParser,
    batch: &mut Vec<BuildEvent>,
    events: &mpsc::UnboundedSender<AppEvent>,
) {
    match event {
        BspEvent::Test(TestEvent::Output { stream, text, .. }) => {
            let target = parser.parse_line(&text).into_iter().next().map(|diag| {
                let rel = diag
                    .file
                    .strip_prefix(project_root)
                    .unwrap_or(&diag.file)
                    .display()
                    .to_string();
                (rel, diag.line, diag.col)
            });
            batch.push(BuildEvent::Output {
                stream,
                text,
                target,
            });
        }
        BspEvent::Test(TestEvent::RunFinished { success, message }) => {
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            batch.push(BuildEvent::Finished {
                success,
                duration_ms,
                message,
            });
        }
        BspEvent::Test(TestEvent::RunStarted { label }) => {
            batch.push(BuildEvent::Started { label });
        }
        BspEvent::Test(TestEvent::TestStarted(_) | TestEvent::TestFinished { .. })
        | BspEvent::Progress { .. } => {}
        BspEvent::Message { level, message } => {
            let stream = if level == BspMessageLevel::Error {
                OutputStream::Stderr
            } else {
                OutputStream::Stdout
            };
            batch.push(BuildEvent::Output {
                stream,
                text: message,
                target: None,
            });
        }
        BspEvent::CompileReport {
            errors, warnings, ..
        } => {
            let stream = if errors > 0 {
                OutputStream::Stderr
            } else {
                OutputStream::Stdout
            };
            batch.push(BuildEvent::Output {
                stream,
                text: format!("Compilation finished: {errors} error(s), {warnings} warning(s)"),
                target: None,
            });
        }
        BspEvent::Diagnostics {
            uri, diagnostics, ..
        } => {
            let (file, problems) = to_problems(&uri, &diagnostics, project_root);
            drop(events.send(AppEvent::BuildProblems {
                worktree_id: worktree_id.cloned(),
                file,
                problems,
            }));
        }
    }
}

fn route_test(
    event: BspEvent,
    worktree_id: Option<&WorktreeId>,
    project_root: &Path,
    batch: &mut Vec<TestEvent>,
    events: &mpsc::UnboundedSender<AppEvent>,
) {
    match event {
        BspEvent::Test(event) => batch.push(event),
        BspEvent::Message { level, message } => batch.push(TestEvent::Output {
            id: None,
            stream: if level == BspMessageLevel::Error {
                OutputStream::Stderr
            } else {
                OutputStream::Stdout
            },
            text: message,
        }),
        BspEvent::CompileReport {
            errors, warnings, ..
        } => batch.push(console(format!(
            "Compilation finished: {errors} error(s), {warnings} warning(s)"
        ))),
        BspEvent::Diagnostics {
            uri, diagnostics, ..
        } => {
            let (file, problems) = to_problems(&uri, &diagnostics, project_root);
            drop(events.send(AppEvent::BuildProblems {
                worktree_id: worktree_id.cloned(),
                file,
                problems,
            }));
        }
        BspEvent::Progress { .. } => {}
    }
}

fn console(text: String) -> TestEvent {
    TestEvent::Output {
        id: None,
        stream: OutputStream::Stdout,
        text,
    }
}

/// Converts BSP or compiler diagnostics of `uri` (either `file://` URI or raw path) into
/// *Problems* entries with a project-relative file name; hints and information messages are skipped.
#[must_use]
pub fn to_problems(
    uri: &str,
    diagnostics: &[lsp_types::Diagnostic],
    project_root: &Path,
) -> (String, Vec<ProblemEntry>) {
    let raw_path = uri
        .parse::<lsp_types::Uri>()
        .ok()
        .and_then(|u| lsp_uri_to_path(&u))
        .unwrap_or_else(|| PathBuf::from(uri));
    let file = raw_path
        .strip_prefix(project_root)
        .unwrap_or(&raw_path)
        .display()
        .to_string();
    let problems = diagnostics
        .iter()
        .filter_map(|d| {
            let severity = match d.severity {
                Some(lsp_types::DiagnosticSeverity::ERROR) | None => ProblemSeverity::Error,
                Some(lsp_types::DiagnosticSeverity::WARNING) => ProblemSeverity::Warning,
                Some(_) => return None,
            };
            Some(ProblemEntry {
                file: file.clone(),
                line: usize::try_from(d.range.start.line).unwrap_or(0) + 1,
                col: usize::try_from(d.range.start.character).unwrap_or(0) + 1,
                severity,
                message: d.message.clone(),
            })
        })
        .collect();
    (file, problems)
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests assert host build/test routing and cancellation"
)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use super::*;

    fn diagnostic(
        severity: Option<lsp_types::DiagnosticSeverity>,
        message: &str,
    ) -> lsp_types::Diagnostic {
        lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 4,
                    character: 2,
                },
                end: lsp_types::Position {
                    line: 4,
                    character: 6,
                },
            },
            severity,
            message: message.to_owned(),
            ..lsp_types::Diagnostic::default()
        }
    }

    #[test]
    fn diagnostics_become_project_relative_problems_for_uris_and_raw_paths() {
        let root = std::env::temp_dir().join("kova-proj");
        let uri = kova_lsp_dap::lsp::path_to_lsp_uri(&root.join("src/main/java/A.java")).unwrap();
        let (file, problems) = to_problems(
            uri.as_str(),
            &[
                diagnostic(
                    Some(lsp_types::DiagnosticSeverity::ERROR),
                    "cannot find symbol",
                ),
                diagnostic(Some(lsp_types::DiagnosticSeverity::WARNING), "deprecated"),
                diagnostic(Some(lsp_types::DiagnosticSeverity::HINT), "hint"),
            ],
            &root,
        );
        assert_eq!(Path::new(&file), Path::new("src/main/java/A.java"));
        assert_eq!(problems.len(), 2);
        assert_eq!((problems[0].line, problems[0].col), (5, 3));
        assert_eq!(problems[1].severity, ProblemSeverity::Warning);

        // Raw absolute path (e.g. non-URI fallback) is also normalized relative to project_root.
        let (raw_file, raw_problems) = to_problems(
            &root.join("src/main.rs").display().to_string(),
            &[diagnostic(
                Some(lsp_types::DiagnosticSeverity::ERROR),
                "mismatched types",
            )],
            &root,
        );
        assert_eq!(Path::new(&raw_file), Path::new("src/main.rs"));
        assert_eq!(raw_problems.len(), 1);
    }

    #[test]
    fn requests_without_a_project_finish_immediately() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = test_run_sink(runtime.handle().clone(), tx);
        sink(TestRunRequest {
            worktree_id: None,
            run_id: 7,
            label: "T".to_owned(),
            targets: vec!["a.T#m".to_owned()],
            project_root: None,
            file: None,
            vm_options: Vec::new(),
            env: BTreeMap::new(),
            pending_saves: Vec::new(),
        });
        let events = runtime.block_on(async {
            let mut collected = Vec::new();
            while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                if let AppEvent::TestEvents { run_id, events, .. } = ev {
                    assert_eq!(run_id, 7);
                    collected.extend(events);
                    break;
                }
            }
            collected
        });
        assert!(matches!(
            events[0],
            TestEvent::RunFinished { success: false, .. }
        ));
    }

    #[test]
    fn projects_without_build_report_a_failed_run() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = test_run_sink(runtime.handle().clone(), tx);
        sink(TestRunRequest {
            worktree_id: None,
            run_id: 1,
            label: "T".to_owned(),
            targets: Vec::new(),
            project_root: Some(tmp.path().to_path_buf()),
            file: None,
            vm_options: Vec::new(),
            env: BTreeMap::new(),
            pending_saves: Vec::new(),
        });
        let events = runtime.block_on(async {
            let mut all = Vec::new();
            while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                if let AppEvent::TestEvents { events, .. } = ev {
                    let done = events
                        .iter()
                        .any(|e| matches!(e, TestEvent::RunFinished { .. }));
                    all.extend(events);
                    if done {
                        break;
                    }
                }
            }
            all
        });
        assert!(events.iter().any(|e| matches!(
            e,
            TestEvent::RunFinished { success: false, message: Some(m) } if m.contains("Gradle/Maven/Cargo")
        )));
    }

    #[test]
    fn build_sink_clears_problems_flushes_pending_saves_and_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let target_file = tmp.path().join("src/lib.rs");
        std::fs::create_dir_all(target_file.parent().unwrap()).unwrap();
        std::fs::write(&target_file, "old content").unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let build_sink = run_sinks(runtime.handle().clone(), tx).build;
        build_sink(BuildRunRequest {
            worktree_id: None,
            run_id: 9,
            label: "Build".to_owned(),
            project_root: Some(tmp.path().to_path_buf()),
            env: BTreeMap::new(),
            command: None,
            pending_saves: vec![(target_file.clone(), "new content".to_owned())],
        });

        let mut saw_clear = false;
        let mut saw_finished = false;
        runtime.block_on(async {
            while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                match ev {
                    AppEvent::ClearBuildProblems { .. } => saw_clear = true,
                    AppEvent::BuildEvents { run_id, events, .. } => {
                        assert_eq!(run_id, 9);
                        if events
                            .iter()
                            .any(|e| matches!(e, BuildEvent::Finished { success: false, .. }))
                        {
                            saw_finished = true;
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });
        assert!(saw_clear);
        assert!(saw_finished);
        assert_eq!(
            std::fs::read_to_string(&target_file).unwrap(),
            "new content"
        );
    }

    #[test]
    fn build_sink_without_project_finishes_with_message() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let build_sink = run_sinks(runtime.handle().clone(), tx).build;
        build_sink(BuildRunRequest {
            worktree_id: None,
            run_id: 3,
            label: "Build".to_owned(),
            project_root: None,
            env: BTreeMap::new(),
            command: None,
            pending_saves: Vec::new(),
        });

        let mut saw_clear = false;
        let mut saw_finished = false;
        runtime.block_on(async {
            while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                match ev {
                    AppEvent::ClearBuildProblems { .. } => saw_clear = true,
                    AppEvent::BuildEvents { run_id, events, .. } => {
                        assert_eq!(run_id, 3);
                        if events.iter().any(|e| {
                            matches!(
                                e,
                                BuildEvent::Finished {
                                    success: false,
                                    message: Some(msg),
                                    ..
                                } if msg.contains("Gradle, Maven, or Cargo")
                            )
                        }) {
                            saw_finished = true;
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });
        assert!(saw_clear);
        assert!(saw_finished);
    }

    #[cfg(unix)]
    #[test]
    fn explicit_build_command_streams_stdout_and_stderr_to_run_events() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("fake-build.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'build stdout\\n'\nprintf 'build stderr\\n' >&2\nprintf 'JAVA_HOME=%s\\n' \"$JAVA_HOME\"\nprintf 'PATH=%s\\n' \"$PATH\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let expected_env = resolve_toolchain_env(&ToolchainEnvOptions {
            project_root: Some(tmp.path().to_path_buf()),
            ..ToolchainEnvOptions::default()
        });
        let expected_path = format!("PATH={}", expected_env.vars["PATH"]);
        let build_sink = run_sinks(runtime.handle().clone(), tx).build;
        build_sink(BuildRunRequest {
            worktree_id: None,
            run_id: 87,
            label: "Gradle build".to_owned(),
            project_root: Some(tmp.path().to_path_buf()),
            env: BTreeMap::new(),
            command: Some(kova_core::BuildToolCommand {
                program: script,
                args: Vec::new(),
                working_directory: tmp.path().to_path_buf(),
            }),
            pending_saves: Vec::new(),
        });

        let events = runtime.block_on(async {
            let mut collected = Vec::new();
            while let Ok(Some(event)) =
                tokio::time::timeout(Duration::from_secs(5), rx.recv()).await
            {
                if let AppEvent::BuildEvents { run_id, events, .. } = event {
                    assert_eq!(run_id, 87);
                    let finished = events
                        .iter()
                        .any(|event| matches!(event, BuildEvent::Finished { .. }));
                    collected.extend(events);
                    if finished {
                        break;
                    }
                }
            }
            collected
        });

        assert!(events.iter().any(|event| matches!(
            event,
            BuildEvent::Output { stream: OutputStream::Stdout, text, .. }
                if text == "build stdout"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            BuildEvent::Output { stream: OutputStream::Stderr, text, .. }
                if text == "build stderr"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            BuildEvent::Output { stream: OutputStream::Stdout, text, .. }
                if text.as_str() == expected_path
        )));
        if let Some(java_home) = expected_env.vars.get("JAVA_HOME") {
            let expected_java_home = format!("JAVA_HOME={java_home}");
            assert!(events.iter().any(|event| matches!(
                event,
                BuildEvent::Output { stream: OutputStream::Stdout, text, .. }
                    if text.as_str() == expected_java_home
            )));
        }
        assert!(
            events
                .iter()
                .any(|event| matches!(event, BuildEvent::Finished { success: true, .. }))
        );
    }

    #[cfg(unix)]
    #[test]
    fn explicit_build_runs_a_non_executable_wrapper_through_the_shell() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let wrapper = tmp.path().join("gradlew");
        std::fs::write(
            &wrapper,
            "#!/bin/sh\nprintf 'wrapper target=%s\\n' \"$1\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o644)).unwrap();
        let command = kova_core::build_tool_command(
            tmp.path(),
            kova_core::BuildToolKind::Gradle,
            "assemble",
            &kova_core::BuildCommandOptions::default(),
        );
        assert_eq!(command.program, wrapper);

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let build_sink = run_sinks(runtime.handle().clone(), tx).build;
        build_sink(BuildRunRequest {
            worktree_id: None,
            run_id: 88,
            label: "Gradle assemble".to_owned(),
            project_root: Some(tmp.path().to_path_buf()),
            env: BTreeMap::new(),
            command: Some(command),
            pending_saves: Vec::new(),
        });

        let events = runtime.block_on(async {
            let mut collected = Vec::new();
            while let Ok(Some(event)) =
                tokio::time::timeout(Duration::from_secs(5), rx.recv()).await
            {
                if let AppEvent::BuildEvents { run_id, events, .. } = event {
                    assert_eq!(run_id, 88);
                    let finished = events
                        .iter()
                        .any(|event| matches!(event, BuildEvent::Finished { .. }));
                    collected.extend(events);
                    if finished {
                        break;
                    }
                }
            }
            collected
        });

        assert!(events.iter().any(|event| matches!(
            event,
            BuildEvent::Output { stream: OutputStream::Stdout, text, .. }
                if text == "wrapper target=assemble"
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, BuildEvent::Finished { success: true, .. }))
        );
    }

    #[test]
    fn route_build_and_route_test_map_bsp_messages_and_compile_reports() {
        let root = std::env::temp_dir().join("kova-route-test");
        let started = Instant::now();
        let mut parser = CompilerOutputParser::new();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let mut build_batch = Vec::new();
        route_build(
            BspEvent::Test(TestEvent::RunStarted {
                label: "Build".to_owned(),
            }),
            None,
            &root,
            started,
            &mut parser,
            &mut build_batch,
            &tx,
        );
        route_build(
            BspEvent::Message {
                level: BspMessageLevel::Error,
                message: "fatal compiler error".to_owned(),
            },
            None,
            &root,
            started,
            &mut parser,
            &mut build_batch,
            &tx,
        );
        route_build(
            BspEvent::CompileReport {
                target: None,
                errors: 1,
                warnings: 2,
            },
            None,
            &root,
            started,
            &mut parser,
            &mut build_batch,
            &tx,
        );
        assert!(matches!(
            &build_batch[0],
            BuildEvent::Started { label } if label == "Build"
        ));
        assert!(matches!(
            &build_batch[1],
            BuildEvent::Output {
                stream: OutputStream::Stderr,
                text,
                target: None,
            } if text == "fatal compiler error"
        ));
        assert!(matches!(
            &build_batch[2],
            BuildEvent::Output {
                stream: OutputStream::Stderr,
                text,
                target: None,
            } if text.contains("1 error(s), 2 warning(s)")
        ));

        let mut test_batch = Vec::new();
        route_test(
            BspEvent::Message {
                level: BspMessageLevel::Info,
                message: "starting suite".to_owned(),
            },
            None,
            &root,
            &mut test_batch,
            &tx,
        );
        route_test(
            BspEvent::CompileReport {
                target: None,
                errors: 0,
                warnings: 1,
            },
            None,
            &root,
            &mut test_batch,
            &tx,
        );
        assert!(matches!(
            &test_batch[0],
            TestEvent::Output {
                stream: OutputStream::Stdout,
                text,
                ..
            } if text == "starting suite"
        ));
        assert!(matches!(
            &test_batch[1],
            TestEvent::Output {
                stream: OutputStream::Stdout,
                text,
                ..
            } if text.contains("0 error(s), 1 warning(s)")
        ));
        assert!(rx.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn build_sink_streams_compiler_targets_and_build_problems() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let src_file = tmp.path().join("src/main/java/App.java");
        std::fs::create_dir_all(src_file.parent().unwrap()).unwrap();
        std::fs::write(&src_file, "class App {}\n").unwrap();
        std::fs::write(tmp.path().join("build.gradle"), "").unwrap();

        let gradlew = tmp.path().join("gradlew");
        let script = format!(
            "#!/bin/sh\necho \"Compiling\"\necho \"{}:10:5: error: ';' expected\" >&2\nexit 1\n",
            src_file.display()
        );
        std::fs::write(&gradlew, script).unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let build_sink = run_sinks(runtime.handle().clone(), tx).build;
        build_sink(BuildRunRequest {
            worktree_id: None,
            run_id: 42,
            label: "Build Gradle".to_owned(),
            project_root: Some(tmp.path().to_path_buf()),
            env: BTreeMap::new(),
            command: None,
            pending_saves: Vec::new(),
        });

        let mut saw_target = false;
        let mut saw_problem = false;
        let mut saw_finished = false;
        runtime.block_on(async {
            while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                match ev {
                    AppEvent::BuildProblems { file, problems, .. } => {
                        if Path::new(&file) == Path::new("src/main/java/App.java")
                            && problems.iter().any(|p| {
                                p.line == 10
                                    && p.col == 5
                                    && p.severity == ProblemSeverity::Error
                                    && p.message == "';' expected"
                            })
                        {
                            saw_problem = true;
                        }
                    }
                    AppEvent::BuildEvents { run_id, events, .. } => {
                        assert_eq!(run_id, 42);
                        for event in events {
                            match event {
                                BuildEvent::Output {
                                    target: Some((rel, line, col)),
                                    ..
                                } if Path::new(&rel) == Path::new("src/main/java/App.java")
                                    && line == 10
                                    && col == 5 =>
                                {
                                    saw_target = true;
                                }
                                BuildEvent::Finished { success: false, .. } => {
                                    saw_finished = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                if saw_finished && saw_target && saw_problem {
                    break;
                }
            }
        });
        assert!(
            saw_target,
            "expected clickable target in BuildEvent::Output"
        );
        assert!(saw_problem, "expected BuildProblems entry from compiler");
        assert!(saw_finished, "expected BuildEvent::Finished");
    }

    #[cfg(unix)]
    #[test]
    fn test_sink_streams_cargo_test_events_and_flushes_pending_saves() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let src_file = tmp.path().join("src/lib.rs");
        std::fs::create_dir_all(src_file.parent().unwrap()).unwrap();
        std::fs::write(&src_file, "stale").unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();

        let bin_dir = tmp.path().join("fake_bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_cargo = bin_dir.join("cargo");
        let script = r#"#!/bin/sh
printf '%s\n' "Running unittests src/lib.rs (target/debug/deps/demo-1)"
printf '%s\n' "test api::tests::passes ... ok"
printf '%s\n' "test api::tests::fails ... FAILED"
printf '%s\n' "---- api::tests::fails stdout ----"
printf '%s\n' "thread 'api::tests::fails' panicked at src/lib.rs:4:5:"
printf '%s\n' "boom"
printf '%s\n' "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out"
exit 1
"#;
        std::fs::write(&fake_cargo, script).unwrap();
        std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut env = BTreeMap::new();
        env.insert("PATH".to_owned(), bin_dir.display().to_string());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let test_sink = run_sinks(runtime.handle().clone(), tx).test;
        test_sink(TestRunRequest {
            worktree_id: None,
            run_id: 11,
            label: "Cargo Tests".to_owned(),
            targets: Vec::new(),
            project_root: Some(tmp.path().to_path_buf()),
            file: None,
            vm_options: Vec::new(),
            env,
            pending_saves: vec![(src_file.clone(), "saved_before_test".to_owned())],
        });

        let mut saw_clear = false;
        let mut saw_passed = false;
        let mut saw_failed = false;
        let mut saw_finished = false;
        runtime.block_on(async {
            while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                match ev {
                    AppEvent::ClearBuildProblems { .. } => saw_clear = true,
                    AppEvent::TestEvents { run_id, events, .. } => {
                        assert_eq!(run_id, 11);
                        for event in events {
                            match event {
                                TestEvent::TestFinished { id, outcome }
                                    if id.method.as_deref() == Some("passes")
                                        && outcome.status
                                            == kova_tools::junit::TestStatus::Passed =>
                                {
                                    saw_passed = true;
                                }
                                TestEvent::TestFinished { id, outcome }
                                    if id.method.as_deref() == Some("fails")
                                        && outcome.status
                                            == kova_tools::junit::TestStatus::Failed =>
                                {
                                    saw_failed = true;
                                }
                                TestEvent::RunFinished { success: false, .. } => {
                                    saw_finished = true;
                                }
                                _ => {}
                            }
                        }
                        if saw_finished {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });
        assert!(saw_clear);
        assert!(saw_passed);
        assert!(saw_failed);
        assert!(saw_finished);
        assert_eq!(
            std::fs::read_to_string(&src_file).unwrap(),
            "saved_before_test"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancel_sink_aborts_active_build_and_test_subprocesses() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("build.gradle"), "").unwrap();
        let marker = tmp.path().join("started.marker");
        let gradlew = tmp.path().join("gradlew");
        let script = format!(
            "#!/bin/sh\necho started > \"{}\"\necho \"running\"\nsleep 30\n",
            marker.display()
        );
        std::fs::write(&gradlew, script).unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let RunSinks {
            test: test_sink,
            build: build_sink,
            cancel: cancel_sink,
            ..
        } = run_sinks(runtime.handle().clone(), tx);

        build_sink(BuildRunRequest {
            worktree_id: None,
            run_id: 1,
            label: "Build".to_owned(),
            project_root: Some(tmp.path().to_path_buf()),
            env: BTreeMap::new(),
            command: None,
            pending_saves: Vec::new(),
        });

        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !marker.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(marker.exists(), "build subprocess never started");
            cancel_sink(CancelRunRequest::new(None, CancelRunKind::Build));
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let mut build_finished = false;
        while let Ok(ev) = rx.try_recv() {
            if let AppEvent::BuildEvents { events, .. } = ev
                && events
                    .iter()
                    .any(|e| matches!(e, BuildEvent::Finished { .. }))
            {
                build_finished = true;
            }
        }
        assert!(
            !build_finished,
            "cancelled build must abort before emitting BuildEvent::Finished"
        );

        std::fs::remove_file(&marker).unwrap();
        test_sink(TestRunRequest {
            worktree_id: None,
            run_id: 2,
            label: "Tests".to_owned(),
            targets: Vec::new(),
            project_root: Some(tmp.path().to_path_buf()),
            file: None,
            vm_options: Vec::new(),
            env: BTreeMap::new(),
            pending_saves: Vec::new(),
        });

        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !marker.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(marker.exists(), "test subprocess never started");
            cancel_sink(CancelRunRequest::new(None, CancelRunKind::All));
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let mut test_finished = false;
        while let Ok(ev) = rx.try_recv() {
            if let AppEvent::TestEvents { events, .. } = ev
                && events
                    .iter()
                    .any(|e| matches!(e, TestEvent::RunFinished { .. }))
            {
                test_finished = true;
            }
        }
        assert!(
            !test_finished,
            "cancelled test run must abort before emitting TestEvent::RunFinished"
        );
    }

    fn collect_project_events(
        runtime: &tokio::runtime::Runtime,
        rx: &mut mpsc::UnboundedReceiver<AppEvent>,
        expected_run: u64,
    ) -> Vec<RunEvent> {
        runtime.block_on(async {
            let mut all = Vec::new();
            while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await
            {
                if let AppEvent::ProjectRunEvents { run_id, events, .. } = ev {
                    assert_eq!(run_id, expected_run);
                    let done = events
                        .iter()
                        .any(|e| matches!(e, RunEvent::Finished { .. }));
                    all.extend(events);
                    if done {
                        break;
                    }
                }
            }
            all
        })
    }

    #[test]
    fn project_run_without_entry_point_reports_why_instead_of_running_tests() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("pom.xml"), "<project/>").unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sinks = run_sinks(runtime.handle().clone(), tx);
        (sinks.project)(ProjectRunRequest {
            worktree_id: None,
            run_id: 5,
            project_root: tmp.path().to_path_buf(),
            port_config: None,
            script: None,
            env: BTreeMap::new(),
            pending_saves: Vec::new(),
        });
        let events = collect_project_events(&runtime, &mut rx, 5);
        assert!(matches!(
            events.as_slice(),
            [RunEvent::Finished { exit_code: None, message: Some(m) }] if m.contains("No runnable entry point")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn project_run_uses_kova_toml_main_class_and_streams_maven_command() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("pom.xml"), "<project/>").unwrap();
        for class in ["One", "Two"] {
            let file = tmp.path().join(format!("src/main/java/a/{class}.java"));
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(
                &file,
                format!(
                    "package a;\nclass {class} {{ public static void main(String[] x) {{}} }}\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(
            tmp.path().join("kova.toml"),
            "schema_version = 1\n\n[[run_configurations]]\nname = \"Two\"\nkind = \"java_main\"\nmain_class = \"a.Two\"\n",
        )
        .unwrap();
        let mvnw = tmp.path().join("mvnw");
        std::fs::write(&mvnw, "#!/bin/sh\necho \"mvnw $*\"\n").unwrap();
        std::fs::set_permissions(&mvnw, std::fs::Permissions::from_mode(0o755)).unwrap();
        let jdk = tmp.path().join("jdk/bin");
        std::fs::create_dir_all(&jdk).unwrap();
        let mut env = BTreeMap::new();
        env.insert(
            "JAVA_HOME".to_owned(),
            tmp.path().join("jdk").display().to_string(),
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sinks = run_sinks(runtime.handle().clone(), tx);
        (sinks.project)(ProjectRunRequest {
            worktree_id: None,
            run_id: 8,
            project_root: tmp.path().to_path_buf(),
            port_config: None,
            script: None,
            env,
            pending_saves: Vec::new(),
        });
        let events = collect_project_events(&runtime, &mut rx, 8);
        let lines: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                RunEvent::Line { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            lines.contains(&"mvnw compile exec:java -Dexec.mainClass=a.Two -B"),
            "{lines:?}"
        );
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished {
                exit_code: Some(0),
                ..
            })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_run_stops_project_process_group() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("build.gradle"),
            "plugins { id 'org.springframework.boot' version '3.3.0' }\n",
        )
        .unwrap();
        let child_pid = tmp.path().join("child.pid");
        let gradlew = tmp.path().join("gradlew");
        std::fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\ntrap '' TERM\nsleep 60 &\necho $! > \"{}\"\nwait\n",
                child_pid.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(tmp.path().join("jdk/bin")).unwrap();
        let mut env = BTreeMap::new();
        env.insert(
            "JAVA_HOME".to_owned(),
            tmp.path().join("jdk").display().to_string(),
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sinks = run_sinks_with_grace(runtime.handle().clone(), tx, Duration::from_millis(200));
        (sinks.project)(ProjectRunRequest {
            worktree_id: None,
            run_id: 21,
            project_root: tmp.path().to_path_buf(),
            port_config: None,
            script: None,
            env,
            pending_saves: Vec::new(),
        });
        let pid = runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(text) = std::fs::read_to_string(&child_pid)
                    && !text.trim().is_empty()
                {
                    break text.trim().to_owned();
                }
                assert!(Instant::now() < deadline, "project run never started");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        (sinks.cancel)(CancelRunRequest::new(None, CancelRunKind::Run));
        let events = collect_project_events(&runtime, &mut rx, 21);
        assert!(events.iter().any(|e| matches!(
            e,
            RunEvent::Line { text, .. } if text.contains("gradlew bootRun --console=plain")
        )));
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished { message: Some(m), .. }) if m.contains("stopped by user")
        ));
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(!alive, "bootRun child {pid} survived Stop");
    }

    #[cfg(unix)]
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "end-to-end two-worktree fake-process run, stop, and restart isolation test"
    )]
    fn two_worktrees_isolate_project_run_output_stop_and_restart() {
        use std::os::unix::fs::PermissionsExt;

        let alpha_dir = tempfile::tempdir().unwrap();
        let beta_dir = tempfile::tempdir().unwrap();
        let wt_a: WorktreeId = serde_json::from_str("\"wt-alpha\"").unwrap();
        let wt_b: WorktreeId = serde_json::from_str("\"wt-beta\"").unwrap();

        for (dir, tag) in [(alpha_dir.path(), "ALPHA"), (beta_dir.path(), "BETA")] {
            std::fs::write(
                dir.join("build.gradle"),
                "plugins { id 'org.springframework.boot' version '3.3.0' }\n",
            )
            .unwrap();
            std::fs::create_dir_all(dir.join("jdk/bin")).unwrap();
            let pid_file = dir.join("child.pid");
            let gradlew = dir.join("gradlew");
            std::fs::write(
                &gradlew,
                format!(
                    "#!/bin/sh\necho \"RUN-{tag}-READY\"\nsleep 60 &\necho $! > \"{}\"\nwait\n",
                    pid_file.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let env_for = |dir: &Path| {
            BTreeMap::from([(
                "JAVA_HOME".to_owned(),
                dir.join("jdk").display().to_string(),
            )])
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sinks = run_sinks_with_grace(runtime.handle().clone(), tx, Duration::from_millis(200));

        (sinks.project)(ProjectRunRequest {
            worktree_id: Some(wt_a.clone()),
            run_id: 101,
            project_root: alpha_dir.path().to_path_buf(),
            port_config: None,
            script: None,
            env: env_for(alpha_dir.path()),
            pending_saves: Vec::new(),
        });
        (sinks.project)(ProjectRunRequest {
            worktree_id: Some(wt_b.clone()),
            run_id: 201,
            project_root: beta_dir.path().to_path_buf(),
            port_config: None,
            script: None,
            env: env_for(beta_dir.path()),
            pending_saves: Vec::new(),
        });

        let wait_pid = |path: PathBuf| {
            runtime.block_on(async move {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    if let Ok(text) = std::fs::read_to_string(&path)
                        && !text.trim().is_empty()
                    {
                        break text.trim().to_owned();
                    }
                    assert!(Instant::now() < deadline, "process never wrote pid");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
        };
        let pid_a = wait_pid(alpha_dir.path().join("child.pid"));
        let pid_b = wait_pid(beta_dir.path().join("child.pid"));

        // Stop worktree A only; worktree B must stay alive.
        (sinks.cancel)(CancelRunRequest::new(
            Some(wt_a.clone()),
            CancelRunKind::Run,
        ));
        let mut saw_alpha_finished = false;
        let mut saw_beta_finished = false;
        let mut alpha_lines = Vec::new();
        let mut beta_lines = Vec::new();
        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !saw_alpha_finished && Instant::now() < deadline {
                if let Ok(Some(AppEvent::ProjectRunEvents {
                    worktree_id,
                    events,
                    ..
                })) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
                {
                    for ev in events {
                        match (&worktree_id, ev) {
                            (Some(id), RunEvent::Line { text, .. }) if id == &wt_a => {
                                alpha_lines.push(text);
                            }
                            (Some(id), RunEvent::Line { text, .. }) if id == &wt_b => {
                                beta_lines.push(text);
                            }
                            (Some(id), RunEvent::Finished { .. }) if id == &wt_a => {
                                saw_alpha_finished = true;
                            }
                            (Some(id), RunEvent::Finished { .. }) if id == &wt_b => {
                                saw_beta_finished = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
        });
        assert!(saw_alpha_finished, "worktree A should stop");
        assert!(
            !saw_beta_finished,
            "stopping worktree A must not stop worktree B"
        );
        assert!(
            alpha_lines.iter().all(|l| !l.contains("BETA")),
            "beta output leaked into alpha: {alpha_lines:?}"
        );
        assert!(
            beta_lines.iter().all(|l| !l.contains("ALPHA")),
            "alpha output leaked into beta: {beta_lines:?}"
        );

        let is_alive = |pid: &str| {
            std::process::Command::new("kill")
                .args(["-0", pid])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        assert!(!is_alive(&pid_a), "worktree A child should be stopped");
        assert!(is_alive(&pid_b), "worktree B child must remain running");

        // Restart worktree A with a quick command; worktree B must still remain alive.
        let gradlew_a = alpha_dir.path().join("gradlew");
        std::fs::write(&gradlew_a, "#!/bin/sh\necho \"RUN-ALPHA-RESTARTED\"\n").unwrap();
        std::fs::set_permissions(&gradlew_a, std::fs::Permissions::from_mode(0o755)).unwrap();
        (sinks.project)(ProjectRunRequest {
            worktree_id: Some(wt_a.clone()),
            run_id: 102,
            project_root: alpha_dir.path().to_path_buf(),
            port_config: None,
            script: None,
            env: env_for(alpha_dir.path()),
            pending_saves: Vec::new(),
        });
        let mut saw_alpha_restart = false;
        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !saw_alpha_restart && Instant::now() < deadline {
                if let Ok(Some(AppEvent::ProjectRunEvents {
                    worktree_id,
                    run_id,
                    events,
                })) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
                {
                    if worktree_id.as_ref() == Some(&wt_a) && run_id == 102 {
                        for ev in events {
                            if let RunEvent::Line { text, .. } = ev
                                && text.contains("RUN-ALPHA-RESTARTED")
                            {
                                saw_alpha_restart = true;
                            }
                        }
                    } else if worktree_id.as_ref() == Some(&wt_b)
                        && events
                            .iter()
                            .any(|e| matches!(e, RunEvent::Finished { .. }))
                    {
                        saw_beta_finished = true;
                    }
                }
            }
        });
        assert!(saw_alpha_restart, "restarted worktree A should emit output");
        assert!(
            !saw_beta_finished && is_alive(&pid_b),
            "restarting worktree A must not affect worktree B"
        );

        // Clean up worktree B.
        (sinks.cancel)(CancelRunRequest::new(Some(wt_b), CancelRunKind::Run));
        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while is_alive(&pid_b) && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        assert!(!is_alive(&pid_b), "worktree B should stop when cancelled");
    }

    #[cfg(unix)]
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "end-to-end two-worktree fake-process test run and cancellation isolation test"
    )]
    fn two_worktrees_isolate_test_runs_and_cancellation() {
        use std::os::unix::fs::PermissionsExt;

        let alpha_dir = tempfile::tempdir().unwrap();
        let beta_dir = tempfile::tempdir().unwrap();
        let wt_a: WorktreeId = serde_json::from_str("\"wt-test-a\"").unwrap();
        let wt_b: WorktreeId = serde_json::from_str("\"wt-test-b\"").unwrap();

        // Worktree A: slow test that we will cancel.
        std::fs::write(alpha_dir.path().join("build.gradle"), "").unwrap();
        let marker_a = alpha_dir.path().join("started_a.marker");
        let gradlew_a = alpha_dir.path().join("gradlew");
        std::fs::write(
            &gradlew_a,
            format!(
                "#!/bin/sh\necho started > \"{}\"\necho \"TEST-ALPHA-RUNNING\"\nsleep 30\n",
                marker_a.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gradlew_a, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Worktree B: fast cargo test that must complete even after A is cancelled.
        std::fs::write(
            beta_dir.path().join("Cargo.toml"),
            "[package]\nname = \"beta\"\n",
        )
        .unwrap();
        let bin_b = beta_dir.path().join("bin");
        std::fs::create_dir_all(&bin_b).unwrap();
        let fake_cargo = bin_b.join("cargo");
        std::fs::write(
            &fake_cargo,
            "#!/bin/sh\nsleep 0.2\nprintf '%s\\n' \"Running unittests src/lib.rs (target/debug/deps/beta-1)\"\nprintf '%s\\n' \"test beta::ok ... ok\"\nprintf '%s\\n' \"test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env_b = BTreeMap::from([("PATH".to_owned(), bin_b.display().to_string())]);

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sinks = run_sinks(runtime.handle().clone(), tx);

        (sinks.test)(TestRunRequest {
            worktree_id: Some(wt_a.clone()),
            run_id: 1,
            label: "Tests A".to_owned(),
            targets: Vec::new(),
            project_root: Some(alpha_dir.path().to_path_buf()),
            file: None,
            vm_options: Vec::new(),
            env: BTreeMap::new(),
            pending_saves: Vec::new(),
        });
        (sinks.test)(TestRunRequest {
            worktree_id: Some(wt_b.clone()),
            run_id: 1,
            label: "Tests B".to_owned(),
            targets: Vec::new(),
            project_root: Some(beta_dir.path().to_path_buf()),
            file: None,
            vm_options: Vec::new(),
            env: env_b,
            pending_saves: Vec::new(),
        });

        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !marker_a.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(marker_a.exists(), "worktree A test never started");
            (sinks.cancel)(CancelRunRequest::new(
                Some(wt_a.clone()),
                CancelRunKind::Test,
            ));
        });

        let mut beta_passed = false;
        let mut beta_finished = false;
        let mut alpha_finished = false;
        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !beta_finished && Instant::now() < deadline {
                if let Ok(Some(AppEvent::TestEvents {
                    worktree_id,
                    events,
                    ..
                })) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
                {
                    for ev in events {
                        match (&worktree_id, ev) {
                            (Some(id), TestEvent::TestFinished { outcome, .. })
                                if id == &wt_b
                                    && outcome.status == kova_tools::junit::TestStatus::Passed =>
                            {
                                beta_passed = true;
                            }
                            (Some(id), TestEvent::RunFinished { success: true, .. })
                                if id == &wt_b =>
                            {
                                beta_finished = true;
                            }
                            (Some(id), TestEvent::RunFinished { .. }) if id == &wt_a => {
                                alpha_finished = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
        });
        assert!(
            beta_passed && beta_finished,
            "worktree B tests must pass after A is cancelled"
        );
        assert!(
            !alpha_finished,
            "cancelled worktree A tests must abort without finishing"
        );
    }

    #[cfg(unix)]
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "end-to-end fake-process test verifying parallel worktrees, pre-start collision, restart, and deterministic port release on stop and crash"
    )]
    fn worktree_port_registry_handles_parallel_wt_collisions_restart_and_crash_release() {
        use std::os::unix::fs::PermissionsExt;

        use kova_config::KovaPaths;
        use kova_core::{PortLifecycleState, WorktreePortBadge};

        let setup_boot_project = |script: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("build.gradle.kts"),
                "plugins { id(\"org.springframework.boot\") version \"3.3.0\" }\n",
            )
            .unwrap();
            let gradlew = dir.path().join("gradlew");
            std::fs::write(&gradlew, script).unwrap();
            std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::create_dir_all(dir.path().join("jdk/bin")).unwrap();
            dir
        };

        let env_for = |root: &Path| {
            let mut env = BTreeMap::new();
            env.insert(
                "JAVA_HOME".to_owned(),
                root.join("jdk").display().to_string(),
            );
            env
        };

        // Worktree A announces its explicitly configured port (8101) and stays alive.
        let alpha_dir = setup_boot_project(
            "#!/bin/sh\n\
             echo \"OFFSET=$KOVA_PORT_OFFSET PORT=$APP_PORT\"\n\
             echo \"Tomcat started on port $APP_PORT (http)\"\n\
             sleep 30\n",
        );
        // Worktree B announces a DIFFERENT actual listening port (9202) than its configured port (8102).
        let beta_dir = setup_boot_project(
            "#!/bin/sh\n\
             echo \"OFFSET=$KOVA_PORT_OFFSET PORT=$APP_PORT\"\n\
             echo \"Listening on http://0.0.0.0:9202\"\n\
             sleep 30\n",
        );
        // Worktree C crashes immediately with exit code 42.
        let gamma_dir = setup_boot_project(
            "#!/bin/sh\n\
             echo \"Tomcat started on port 8103 (http)\"\n\
             exit 42\n",
        );

        let paths_root = tempfile::tempdir().unwrap();
        let paths = KovaPaths::from_roots(
            paths_root.path().join("cfg"),
            paths_root.path().join("data"),
            paths_root.path().join("cache"),
        )
        .unwrap();
        let wt_a = WorktreeId::from_root(alpha_dir.path(), &paths).unwrap();
        let wt_b = WorktreeId::from_root(beta_dir.path(), &paths).unwrap();
        let wt_c = WorktreeId::from_root(gamma_dir.path(), &paths).unwrap();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sinks = run_sinks_with_grace(runtime.handle().clone(), tx, Duration::from_millis(200));

        let cfg_a = PortOffsetConfig::explicit(Some(8000), 101)
            .with_offset_env_var("KOVA_PORT_OFFSET")
            .with_port_env_var("APP_PORT");
        let cfg_b = PortOffsetConfig::explicit(Some(8000), 102)
            .with_offset_env_var("KOVA_PORT_OFFSET")
            .with_port_env_var("APP_PORT");

        // 1. Start parallel worktrees A and B.
        (sinks.project)(ProjectRunRequest {
            worktree_id: Some(wt_a.clone()),
            run_id: 1,
            project_root: alpha_dir.path().to_path_buf(),
            port_config: Some(cfg_a.clone()),
            script: None,
            env: env_for(alpha_dir.path()),
            pending_saves: Vec::new(),
        });
        (sinks.project)(ProjectRunRequest {
            worktree_id: Some(wt_b.clone()),
            run_id: 2,
            project_root: beta_dir.path().to_path_buf(),
            port_config: Some(cfg_b),
            script: None,
            env: env_for(beta_dir.path()),
            pending_saves: Vec::new(),
        });

        let mut badge_a: Option<WorktreePortBadge> = None;
        let mut badge_b: Option<WorktreePortBadge> = None;
        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !(badge_a.as_ref().is_some_and(WorktreePortBadge::can_open)
                && badge_b.as_ref().is_some_and(WorktreePortBadge::can_open))
                && Instant::now() < deadline
            {
                if let Ok(Some(AppEvent::WorktreePortBadge {
                    worktree_id,
                    badge: Some(badge),
                    ..
                })) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
                {
                    if worktree_id.as_ref() == Some(&wt_a) {
                        badge_a = Some(badge);
                    } else if worktree_id.as_ref() == Some(&wt_b) {
                        badge_b = Some(badge);
                    }
                }
            }
        });

        let badge_a = badge_a.expect("worktree A should confirm listening");
        let badge_b = badge_b.expect("worktree B should confirm listening");
        assert_eq!(badge_a.configured_port, Some(8101));
        assert_eq!(badge_a.active_port, Some(8101));
        assert_eq!(badge_a.open_url.as_deref(), Some("http://127.0.0.1:8101"));
        assert_eq!(badge_b.configured_port, Some(8102));
        assert_eq!(badge_b.active_port, Some(9202));
        assert_eq!(badge_b.open_url.as_deref(), Some("http://127.0.0.1:9202"));

        // 2. Collision check: Worktree C attempts to reserve Worktree A's offset (101) -> rejected
        // BEFORE start, and Worktree A's reservation remains intact.
        (sinks.project)(ProjectRunRequest {
            worktree_id: Some(wt_c.clone()),
            run_id: 3,
            project_root: gamma_dir.path().to_path_buf(),
            port_config: Some(PortOffsetConfig::explicit(Some(9000), 101)),
            script: None,
            env: env_for(gamma_dir.path()),
            pending_saves: Vec::new(),
        });
        let mut saw_conflict = false;
        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !saw_conflict && Instant::now() < deadline {
                if let Ok(Some(AppEvent::ProjectRunEvents {
                    worktree_id,
                    run_id: 3,
                    events,
                })) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
                    && worktree_id.as_ref() == Some(&wt_c)
                {
                    saw_conflict = events.iter().any(|ev| {
                        matches!(
                            ev,
                            RunEvent::Finished {
                                exit_code: None,
                                message: Some(msg),
                            } if msg.contains("Port reservation conflict before start")
                        )
                    });
                }
            }
        });
        assert!(
            saw_conflict,
            "offset collision must be rejected before start"
        );
        {
            let reg = sinks.port_registry.lock().unwrap();
            assert_eq!(
                reg.active_for_worktree(&wt_a).unwrap().active_port(),
                Some(8101)
            );
            assert_eq!(
                reg.active_for_worktree(&wt_b).unwrap().active_port(),
                Some(9202)
            );
            assert!(reg.active_for_worktree(&wt_c).is_none());
        }

        // 3. Crash release: Worktree C starts on free offset 103, crashes with exit 42 -> port
        // releases deterministically and badge transitions to Exited with can_open == false.
        (sinks.project)(ProjectRunRequest {
            worktree_id: Some(wt_c.clone()),
            run_id: 4,
            project_root: gamma_dir.path().to_path_buf(),
            port_config: Some(PortOffsetConfig::explicit(Some(8000), 103)),
            script: None,
            env: env_for(gamma_dir.path()),
            pending_saves: Vec::new(),
        });
        let mut crashed_badge: Option<WorktreePortBadge> = None;
        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while crashed_badge.is_none() && Instant::now() < deadline {
                if let Ok(Some(AppEvent::WorktreePortBadge {
                    worktree_id,
                    run_id: 4,
                    badge: Some(badge),
                })) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
                    && worktree_id.as_ref() == Some(&wt_c)
                    && matches!(badge.state, PortLifecycleState::Exited { .. })
                {
                    crashed_badge = Some(badge);
                }
            }
        });
        let crashed_badge = crashed_badge.expect("crashed process must emit Exited badge");
        assert!(!crashed_badge.can_open());
        assert_eq!(crashed_badge.open_url, None);
        assert!(
            sinks
                .port_registry
                .lock()
                .unwrap()
                .active_for_worktree(&wt_c)
                .is_none(),
            "crashed process reservation must be released deterministically"
        );

        // 4. Stop Worktree A -> port 8101 & offset 101 release deterministically, enabling
        // immediate restart on the same offset/port while Worktree B remains untouched.
        (sinks.cancel)(CancelRunRequest::new(
            Some(wt_a.clone()),
            CancelRunKind::Run,
        ));
        let mut stopped_a = false;
        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stopped_a && Instant::now() < deadline {
                if let Ok(Some(AppEvent::WorktreePortBadge {
                    worktree_id,
                    run_id: 1,
                    badge: Some(badge),
                })) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
                    && worktree_id.as_ref() == Some(&wt_a)
                    && matches!(badge.state, PortLifecycleState::Exited { .. })
                {
                    stopped_a = true;
                }
            }
        });
        assert!(stopped_a, "stopping worktree A must release its port");
        assert!(
            sinks
                .port_registry
                .lock()
                .unwrap()
                .active_for_worktree(&wt_a)
                .is_none()
        );

        // Restart Worktree A on the exact same offset/port.
        (sinks.project)(ProjectRunRequest {
            worktree_id: Some(wt_a.clone()),
            run_id: 5,
            project_root: alpha_dir.path().to_path_buf(),
            port_config: Some(cfg_a),
            script: None,
            env: env_for(alpha_dir.path()),
            pending_saves: Vec::new(),
        });
        let mut restarted_a = false;
        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !restarted_a && Instant::now() < deadline {
                if let Ok(Some(AppEvent::WorktreePortBadge {
                    worktree_id,
                    run_id: 5,
                    badge: Some(badge),
                })) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
                    && worktree_id.as_ref() == Some(&wt_a)
                    && badge.can_open()
                {
                    assert_eq!(badge.active_port, Some(8101));
                    restarted_a = true;
                }
            }
        });
        assert!(restarted_a, "restarted worktree A should reclaim port 8101");

        // Clean up both running worktrees.
        (sinks.cancel)(CancelRunRequest::new(
            Some(wt_a.clone()),
            CancelRunKind::Run,
        ));
        (sinks.cancel)(CancelRunRequest::new(
            Some(wt_b.clone()),
            CancelRunKind::Run,
        ));
        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !sinks.port_registry.lock().unwrap().is_empty() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        });
        assert!(
            sinks.port_registry.lock().unwrap().is_empty(),
            "all port reservations must be released after stop"
        );
    }
}
