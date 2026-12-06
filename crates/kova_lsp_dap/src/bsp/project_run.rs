//! Default project run executor (`▶`, `KOVA-083`): spawns the steps of a
//! [`RunPlan`] with the resolved toolchain environment, streams
//! `stdout` / `stderr` line by line as [`RunEvent`]s and stops the whole process tree.
//!
//! `bootRun` / `quarkusDev` / `cargo run` fork child processes (the application JVM or binary),
//! so each step runs in its own process group (unix) and [`RunControl::stop`] signals the group
//! with `SIGTERM`, escalating to `SIGKILL` after a grace period.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use kova_config::{ChildProcessEnvironment, WorktreePathBoundary, redact_sensitive_text};
use kova_toolchain::resolve_executable;
use kova_tools::junit::{BuildTool, OutputStream, RunEvent, RunPlan, RunStep};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::mpsc;

use crate::bsp::runner::prepare_command_env;

/// Default delay between `SIGTERM` and `SIGKILL` on stop.
pub const STOP_GRACE: Duration = Duration::from_secs(3);

#[derive(Debug, Default)]
struct ControlState {
    /// Process group id of the running step (`None` between steps / after exit).
    pgid: Option<u32>,
    /// Set once stop was requested: no further step is started.
    stopped: bool,
}

/// Shared handle stopping a running [`run_project`] (`■` / `Cmd+F2`).
#[derive(Debug, Clone)]
pub struct RunControl {
    state: Arc<Mutex<ControlState>>,
    stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    grace: Duration,
}

impl Default for RunControl {
    fn default() -> Self {
        Self::new(STOP_GRACE)
    }
}

impl RunControl {
    /// Creates a control escalating from `SIGTERM` to `SIGKILL` after `grace`.
    #[must_use]
    pub fn new(grace: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(ControlState::default())),
            stdin: Arc::new(tokio::sync::Mutex::new(None)),
            grace,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ControlState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether [`Self::stop`] was called.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    /// Sends Flutter's `r` hot-reload command to the active interactive run process.
    ///
    /// Returns `false` when the current run has no piped stdin or the process has exited.
    pub async fn hot_reload(&self) -> bool {
        let mut stdin = self.stdin.lock().await;
        let Some(stdin) = stdin.as_mut() else {
            return false;
        };
        stdin.write_all(b"r\n").await.is_ok() && stdin.flush().await.is_ok()
    }

    async fn set_stdin(&self, stdin: Option<ChildStdin>) {
        *self.stdin.lock().await = stdin;
    }

    /// Stops the run: `SIGTERM` to the process group of the running step, then `SIGKILL` after
    /// the grace period if it is still alive. Returns whether a process was signalled.
    #[allow(
        clippy::must_use_candidate,
        reason = "callers usually stop fire-and-forget; the result is informational"
    )]
    pub fn stop(&self) -> bool {
        let pgid = {
            let mut state = self.lock();
            state.stopped = true;
            state.pgid
        };
        let Some(pgid) = pgid else {
            return false;
        };
        signal_group(pgid, "TERM");
        let state = Arc::clone(&self.state);
        let grace = self.grace;
        std::thread::spawn(move || {
            std::thread::sleep(grace);
            let still_running =
                state.lock().unwrap_or_else(PoisonError::into_inner).pgid == Some(pgid);
            if still_running {
                signal_group(pgid, "KILL");
            }
        });
        true
    }

    fn set_pgid(&self, pgid: Option<u32>) {
        self.lock().pgid = pgid;
    }
}

/// Sends `SIG<signal>` to process group `pgid` (`kill -<signal> -- -<pgid>`; no `unsafe`).
fn signal_group(pgid: u32, signal: &str) {
    #[cfg(unix)]
    {
        drop(
            std::process::Command::new("kill")
                .arg(format!("-{signal}"))
                .arg("--")
                .arg(format!("-{pgid}"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        );
    }
    #[cfg(windows)]
    {
        let _ = signal;
        drop(
            std::process::Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pgid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        );
    }
}

/// Kills the step's process group when the run future is dropped / aborted mid-step.
struct GroupGuard {
    control: RunControl,
    pgid: u32,
    armed: bool,
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if self.armed {
            signal_group(self.pgid, "KILL");
            self.control.set_pgid(None);
        }
    }
}

fn line(sink: &mpsc::UnboundedSender<RunEvent>, stream: OutputStream, text: impl Into<String>) {
    drop(sink.send(RunEvent::Line {
        stream,
        text: text.into(),
    }));
}

fn finish(
    sink: &mpsc::UnboundedSender<RunEvent>,
    exit_code: Option<i32>,
    message: Option<String>,
) -> Option<i32> {
    drop(sink.send(RunEvent::Finished { exit_code, message }));
    exit_code
}

/// Message for a missing build tool / wrapper, or `None` when `program` resolves.
fn missing_tool_message(tool: BuildTool, step: &RunStep, resolved: &Path) -> Option<String> {
    if resolved.is_absolute() || resolved.components().count() > 1 {
        return None;
    }
    let name = step.program.display();
    Some(if step.is_build_tool {
        match tool {
            BuildTool::Gradle => format!(
                "Neither the Gradle wrapper (./gradlew) nor `{name}` on PATH was found: add the \
                 wrapper (`gradle wrapper`) or install Gradle."
            ),
            BuildTool::Maven => format!(
                "Neither the Maven wrapper (./mvnw) nor `{name}` on PATH was found: add the \
                 wrapper (`mvn wrapper:wrapper`) or install Maven."
            ),
            BuildTool::Cargo => {
                format!("`{name}` not found on PATH: install Rust via rustup (https://rustup.rs).")
            }
            BuildTool::Node => format!(
                "`{name}` not found on PATH: install Node.js and the selected package manager."
            ),
            BuildTool::Flutter => {
                format!("`{name}` not found on PATH: install the Flutter SDK.")
            }
            BuildTool::Dart => format!("`{name}` not found on PATH: install the Dart SDK."),
        }
    } else {
        format!("`{name}` not found on PATH: configure a JDK (kova.toml `jdk` or JAVA_HOME).")
    })
}

#[cfg(unix)]
fn ensure_executable(program: &Path, boundary: &WorktreePathBoundary) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(canonical_program) = boundary.resolve_existing(program) else {
        return;
    };
    if let Ok(meta) = std::fs::metadata(&canonical_program)
        && meta.is_file()
        && meta.permissions().mode() & 0o111 == 0
    {
        let mut perms = meta.permissions();
        perms.set_mode(perms.mode() | 0o755);
        drop(std::fs::set_permissions(&canonical_program, perms));
    }
}

#[cfg(not(unix))]
fn ensure_executable(_program: &Path, _boundary: &WorktreePathBoundary) {}

/// Prints `Using JAVA_HOME=…`, or fails when neither `JAVA_HOME` nor `java` on `PATH` exists.
fn announce_jdk(
    env_vars: &BTreeMap<String, String>,
    sink: &mpsc::UnboundedSender<RunEvent>,
) -> Result<(), String> {
    if let Some(java_home) = env_vars.get("JAVA_HOME") {
        line(
            sink,
            OutputStream::Stdout,
            format!("Using JAVA_HOME={java_home}"),
        );
        return Ok(());
    }
    let path = env_vars.get("PATH").cloned().unwrap_or_default();
    let java = resolve_executable(Path::new("java"), path.as_ref());
    if java.components().count() <= 1 {
        return Err(
            "No JDK found: set `jdk` in kova.toml, JAVA_HOME, or install a JDK \
                    (SDKMAN / Homebrew)."
                .to_owned(),
        );
    }
    Ok(())
}

/// Runs `plan` step by step, streaming [`RunEvent`]s to `sink`; always ends with
/// [`RunEvent::Finished`]. Returns the exit code of the last executed step (`None` when killed
/// by a signal, stopped, or never started).
///
/// Before the command the console shows the detection notes, `Using JAVA_HOME=…` (JVM) and
/// `$ <command>`.
#[allow(
    clippy::too_many_lines,
    reason = "linear spawn / stream / reap / stop sequence of one run step"
)]
pub async fn run_project(
    plan: RunPlan,
    extra_env: BTreeMap<String, String>,
    control: RunControl,
    sink: mpsc::UnboundedSender<RunEvent>,
) -> Option<i32> {
    drop(sink.send(RunEvent::Started {
        label: plan.label.clone(),
    }));
    for note in &plan.notes {
        line(&sink, OutputStream::Stdout, note.clone());
    }
    let mut env = plan.env.clone();
    env.extend(extra_env);

    let boundary = match WorktreePathBoundary::new(&plan.cwd, &[]) {
        Ok(boundary) => boundary,
        Err(error) => {
            return finish(&sink, None, Some(format!("invalid worktree root: {error}")));
        }
    };
    let working_dir = boundary.root();
    let step_count = plan.steps.len();
    let mut last_code = None;
    for (index, step) in plan.steps.iter().enumerate() {
        if control.is_stopped() {
            return finish(&sink, None, Some("Process stopped by user.".to_owned()));
        }
        ensure_executable(&step.program, &boundary);
        let prepared = prepare_command_env(working_dir, &env, &step.program, &step.args);
        let child_env = match ChildProcessEnvironment::from_process(&prepared.env_vars) {
            Ok(environment) => environment,
            Err(error) => {
                return finish(
                    &sink,
                    None,
                    Some(format!("child process environment rejected: {error}")),
                );
            }
        };
        if index == 0
            && matches!(plan.tool, BuildTool::Gradle | BuildTool::Maven)
            && let Err(message) = announce_jdk(&prepared.env_vars, &sink)
        {
            return finish(&sink, None, Some(message));
        }
        if let Some(message) = missing_tool_message(plan.tool, step, &prepared.program) {
            return finish(&sink, None, Some(message));
        }
        line(
            &sink,
            OutputStream::Stdout,
            redact_sensitive_text(&format!(
                "$ {}    (cwd: {})",
                step.display(),
                working_dir.display()
            )),
        );

        let mut command = Command::new(&prepared.program);
        command
            .args(&prepared.args)
            .env_clear()
            .envs(child_env.variables())
            .current_dir(working_dir)
            .stdin(if plan.kind == kova_tools::junit::RunKind::Flutter {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return finish(
                    &sink,
                    None,
                    Some(format!(
                        "Failed to start `{}`: {err}",
                        prepared.program.display()
                    )),
                );
            }
        };
        if plan.kind == kova_tools::junit::RunKind::Flutter {
            control.set_stdin(child.stdin.take()).await;
        }
        let mut guard = child.id().map(|pgid| {
            control.set_pgid(Some(pgid));
            GroupGuard {
                control: control.clone(),
                pgid,
                armed: true,
            }
        });
        // A stop that raced with the spawn (before the pgid was published).
        if control.is_stopped()
            && let Some(g) = &guard
        {
            signal_group(g.pgid, "TERM");
        }

        let stdout = child
            .stdout
            .take()
            .map(|s| tokio::spawn(pump(s, OutputStream::Stdout, sink.clone())));
        let stderr = child
            .stderr
            .take()
            .map(|s| tokio::spawn(pump(s, OutputStream::Stderr, sink.clone())));
        let status = child.wait().await;
        control.set_stdin(None).await;
        control.set_pgid(None);
        if let Some(g) = guard.as_mut() {
            g.armed = false;
        }
        for pump in [stdout, stderr].into_iter().flatten() {
            drop(pump.await);
        }
        let status = match status {
            Ok(status) => status,
            Err(err) => return finish(&sink, None, Some(err.to_string())),
        };
        last_code = status.code();
        if control.is_stopped() {
            return finish(
                &sink,
                last_code,
                Some("Process stopped by user.".to_owned()),
            );
        }
        if !status.success() && index + 1 < step_count {
            return finish(
                &sink,
                last_code,
                Some(format!(
                    "`{}` failed; not starting the application.",
                    step.display()
                )),
            );
        }
    }
    finish(&sink, last_code, None)
}

async fn pump<R: AsyncRead + Unpin>(
    reader: R,
    stream: OutputStream,
    sink: mpsc::UnboundedSender<RunEvent>,
) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(text)) = lines.next_line().await {
        line(&sink, stream, redact_sensitive_text(&text));
    }
}

#[cfg(all(test, unix))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "process tests drive fake build tools on a tempdir"
)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::Instant;

    use kova_tools::junit::{RunKind, detect_run_plan};

    use super::*;

    fn script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn collect(rx: &mut mpsc::UnboundedReceiver<RunEvent>) -> Vec<RunEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flutter_run_control_sends_hot_reload_to_child_stdin() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        script(
            &bin.join("flutter"),
            "IFS= read -r input\nprintf 'hot-reload=%s\\n' \"$input\"\n",
        );
        let mut env = BTreeMap::new();
        env.insert(
            "PATH".to_owned(),
            format!("{}:/bin:/usr/bin", bin.display()),
        );
        let plan = RunPlan {
            tool: BuildTool::Flutter,
            kind: RunKind::Flutter,
            steps: vec![RunStep {
                program: PathBuf::from("flutter"),
                args: vec!["run".to_owned()],
                is_build_tool: true,
            }],
            cwd: tmp.path().to_path_buf(),
            env: BTreeMap::new(),
            label: "Flutter".to_owned(),
            notes: Vec::new(),
        };
        let control = RunControl::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_project(plan, env, control.clone(), tx));
        let mut reloaded = false;
        for _ in 0..100 {
            if control.hot_reload().await {
                reloaded = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(reloaded, "Flutter process should accept hot reload input");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("Flutter run exits")
                .unwrap(),
            Some(0)
        );
        assert!(collect(&mut rx).iter().any(|event| matches!(
            event,
            RunEvent::Line { text, .. } if text == "hot-reload=r"
        )));
    }

    fn lines(events: &[RunEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                RunEvent::Line { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn java_home_env(tmp: &Path) -> BTreeMap<String, String> {
        // Fake JDK so the host toolchain does not matter.
        let jdk = tmp.join("jdk");
        std::fs::create_dir_all(jdk.join("bin")).unwrap();
        script(&jdk.join("bin/java"), "exit 0\n");
        let mut env = BTreeMap::new();
        env.insert("JAVA_HOME".to_owned(), jdk.display().to_string());
        env
    }

    #[tokio::test]
    async fn spring_boot_gradle_streams_command_and_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("build.gradle"),
            "plugins { id 'org.springframework.boot' version '3.3.0' }\n",
        )
        .unwrap();
        script(
            &tmp.path().join("gradlew"),
            "echo \"args: $*\"\necho 'Tomcat started' >&2\nexit 3\n",
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(plan.kind, RunKind::SpringBoot);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let code = run_project(plan, java_home_env(tmp.path()), RunControl::default(), tx).await;
        assert_eq!(code, Some(3));
        let events = collect(&mut rx);
        assert!(matches!(&events[0], RunEvent::Started { label } if label == "Spring Boot"));
        let text = lines(&events);
        assert!(text.iter().any(|l| l.starts_with("Using JAVA_HOME=")));
        let cmd_line = text.iter().position(|l| l.starts_with("$ ")).unwrap();
        assert!(text[cmd_line].contains("gradlew bootRun --console=plain"));
        assert!(text.contains(&"args: bootRun --console=plain".to_owned()));
        assert!(events.iter().any(|e| matches!(
            e,
            RunEvent::Line { stream: OutputStream::Stderr, text } if text == "Tomcat started"
        )));
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished {
                exit_code: Some(3),
                message: None
            })
        ));
    }

    #[tokio::test]
    async fn cargo_run_uses_fake_cargo_on_path() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let bin = tmp.path().join("fake_bin");
        std::fs::create_dir_all(&bin).unwrap();
        script(&bin.join("cargo"), "echo \"cargo $*\"\nexit 0\n");
        let mut env = BTreeMap::new();
        env.insert("PATH".to_owned(), bin.display().to_string());
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let code = run_project(plan, env, RunControl::default(), tx).await;
        assert_eq!(code, Some(0));
        let events = collect(&mut rx);
        let text = lines(&events);
        assert!(text.contains(&"cargo run".to_owned()));
        assert!(!text.iter().any(|l| l.starts_with("Using JAVA_HOME")));
    }

    #[tokio::test]
    async fn non_executable_wrapper_is_made_executable() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("pom.xml"),
            "<project><artifactId>spring-boot-maven-plugin</artifactId></project>",
        )
        .unwrap();
        let mvnw = tmp.path().join("mvnw");
        std::fs::write(&mvnw, "#!/bin/sh\necho \"mvnw $*\"\n").unwrap();
        std::fs::set_permissions(&mvnw, std::fs::Permissions::from_mode(0o644)).unwrap();
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let code = run_project(plan, java_home_env(tmp.path()), RunControl::default(), tx).await;
        assert_eq!(code, Some(0));
        assert!(lines(&collect(&mut rx)).contains(&"mvnw spring-boot:run -B".to_owned()));
        let mode = std::fs::metadata(&mvnw).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0);
    }

    #[tokio::test]
    async fn missing_wrapper_and_tool_reports_clear_message() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("build.gradle"),
            "plugins { id 'application' }\n",
        )
        .unwrap();
        let mut env = java_home_env(tmp.path());
        env.insert(
            "PATH".to_owned(),
            tmp.path().join("empty").display().to_string(),
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let code = run_project(plan, env, RunControl::default(), tx).await;
        assert_eq!(code, None);
        let events = collect(&mut rx);
        assert!(events.iter().any(|e| matches!(
            e,
            RunEvent::Finished { exit_code: None, message: Some(m) } if m.contains("Gradle wrapper")
        )));
    }

    #[tokio::test]
    async fn failing_compile_step_does_not_start_java() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("build.gradle"), "plugins { id 'java' }\n").unwrap();
        let src = tmp.path().join("src/main/java/a/Main.java");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(
            &src,
            "package a;\nclass Main { public static void main(String[] a) {} }\n",
        )
        .unwrap();
        script(
            &tmp.path().join("gradlew"),
            "echo compile-error >&2\nexit 1\n",
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        assert_eq!(plan.steps.len(), 2);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let code = run_project(plan, java_home_env(tmp.path()), RunControl::default(), tx).await;
        assert_eq!(code, Some(1));
        let events = collect(&mut rx);
        let commands: Vec<String> = lines(&events)
            .into_iter()
            .filter(|l| l.starts_with("$ "))
            .collect();
        assert_eq!(commands.len(), 1, "java must not start: {commands:?}");
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished { exit_code: Some(1), message: Some(m) }) if m.contains("not starting")
        ));
    }

    fn pid_alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    async fn wait_for(path: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(path)
                && !text.trim().is_empty()
            {
                return text.trim().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} never written", path.display());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_kills_the_whole_process_group_including_children() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("build.gradle"),
            "plugins { id 'org.springframework.boot' }\n",
        )
        .unwrap();
        let child_pid = tmp.path().join("child.pid");
        // Like `bootRun`: the wrapper forks a long-lived child (the application JVM) and ignores
        // SIGTERM itself, so only the SIGKILL escalation ends it.
        script(
            &tmp.path().join("gradlew"),
            &format!(
                "trap '' TERM\nsleep 60 &\necho $! > \"{}\"\necho started\nwait\n",
                child_pid.display()
            ),
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        let control = RunControl::new(Duration::from_millis(300));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_project(
            plan,
            java_home_env(tmp.path()),
            control.clone(),
            tx,
        ));
        let pid = wait_for(&child_pid).await;
        assert!(pid_alive(&pid));
        assert!(control.stop());
        let code = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("run ends after stop")
            .unwrap();
        assert_ne!(code, Some(0), "stopped run must not report success");
        let deadline = Instant::now() + Duration::from_secs(5);
        while pid_alive(&pid) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!pid_alive(&pid), "child process {pid} survived stop");
        let events = collect(&mut rx);
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished { message: Some(m), .. }) if m.contains("stopped by user")
        ));
        assert!(!control.stop(), "nothing left to signal");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_run_kills_the_process_group() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), "").unwrap();
        let bin = tmp.path().join("fake_bin");
        std::fs::create_dir_all(&bin).unwrap();
        let child_pid: PathBuf = tmp.path().join("child.pid");
        script(
            &bin.join("cargo"),
            &format!("sleep 60 &\necho $! > \"{}\"\nwait\n", child_pid.display()),
        );
        let mut env = BTreeMap::new();
        env.insert(
            "PATH".to_owned(),
            format!("{}:/bin:/usr/bin", bin.display()),
        );
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_project(plan, env, RunControl::default(), tx));
        let pid = wait_for(&child_pid).await;
        task.abort();
        drop(task.await);
        let deadline = Instant::now() + Duration::from_secs(5);
        while pid_alive(&pid) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!pid_alive(&pid), "child process {pid} survived abort");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_project_rejects_secret_env_and_redacts_child_output() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), "").unwrap();
        let bin = tmp.path().join("fake_bin");
        std::fs::create_dir_all(&bin).unwrap();
        script(
            &bin.join("cargo"),
            "echo \"token=supersecret123 Authorization: Bearer topsecret\"\n",
        );

        let mut bad_env = BTreeMap::new();
        bad_env.insert("OPENAI_API_KEY".to_owned(), "sk-leaked".to_owned());
        let plan = detect_run_plan(tmp.path(), None, None).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let code = run_project(plan.clone(), bad_env, RunControl::default(), tx).await;
        assert_eq!(code, None);
        let events = collect(&mut rx);
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished { message: Some(msg), .. }) if msg.contains("environment rejected")
        ));

        let mut good_env = BTreeMap::new();
        good_env.insert(
            "PATH".to_owned(),
            format!("{}:/bin:/usr/bin", bin.display()),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let code = run_project(plan, good_env, RunControl::default(), tx).await;
        assert_eq!(code, Some(0));
        let output: String = collect(&mut rx)
            .into_iter()
            .filter_map(|event| match event {
                RunEvent::Line { text, .. } => Some(text),
                RunEvent::Started { .. } | RunEvent::Finished { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!output.contains("supersecret123"), "token leaked: {output}");
        assert!(!output.contains("topsecret"), "bearer leaked: {output}");
        assert!(
            output.contains("[REDACTED]"),
            "expected redaction: {output}"
        );
    }
}
