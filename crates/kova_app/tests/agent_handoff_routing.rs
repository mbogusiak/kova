//! Headless integration tests for `kova_app::agent_handoff` and
//! `WorktreeUiCoordinator::dispatch_agent_handoff` (`KOVA-106`):
//! - Active worktree destination for both crash (`RunFailure`) and normal (`DebugState`) payloads.
//! - Missing agent, shell-only worktree, finished/unavailable agent, and blocked agent errors.
//! - Wrong-worktree and cross-project delivery rejection (strictly no cross-project delivery).
//! - Herdr API failure handling without mutating Run/Debug state.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::similar_names,
    clippy::too_many_lines,
    reason = "integration tests assert exact end-to-end host routing and Herdr boundary behavior"
)]

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use kova_app::agent_handoff::{
    AgentHandoffError, deliver_handoff_via_manager, resolve_active_worktree_agent, to_ui_result,
};
use kova_app::herdr::HerdrHostService;
use kova_app::worktree_ui::{WorktreeUiCoordinator, WorktreeUiDispatchOutcome};
use kova_config::KovaPaths;
use kova_core::{ActiveWorkspaceContext, ProjectId, WorkspaceContexts, WorktreeId};
use kova_tools::herdr::{
    AgentProviderKind, AgentProviderSpec, BlockedKind, CoreIdentity, EnvIsolationPolicy,
    HerdrError, HerdrSessionManager, HerdrTransport, JsonRpcRequest, JsonRpcResponse,
    QualifiedTerminalRef, REQUIRED_CORE_METHODS, SessionAvailability, SessionBinding, SessionId,
    SessionKind, SessionLifecycle, SessionSnapshot, StartSessionRequest, TransportFuture,
};
use kova_ui::{
    AgentHandoffCommand, DebugStateInput, HandoffDebugFrame, HandoffDebugVariable, HandoffMode,
    HandoffPayload, RunFailureInput, WorktreeHostCommand,
};
use serde_json::{Value, json};
use tempfile::TempDir;

struct RecordingTransport {
    responses: Mutex<VecDeque<Result<Value, HerdrError>>>,
    calls: Mutex<Vec<JsonRpcRequest>>,
}

impl std::fmt::Debug for RecordingTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingTransport").finish_non_exhaustive()
    }
}

impl RecordingTransport {
    fn with_handshake() -> Arc<Self> {
        let mut responses = VecDeque::new();
        responses.push_back(Ok(json!({
            "version": "0.1.23",
            "generation": 1,
            "core_id": "core-handoff-test"
        })));
        let methods: Vec<Value> = REQUIRED_CORE_METHODS
            .iter()
            .map(|name| json!({ "name": name }))
            .collect();
        responses.push_back(Ok(json!({ "methods": methods })));
        Arc::new(Self {
            responses: Mutex::new(responses),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn push_ok(&self, value: Value) {
        self.responses.lock().unwrap().push_back(Ok(value));
    }

    fn push_err(&self, err: HerdrError) {
        self.responses.lock().unwrap().push_back(Err(err));
    }

    fn recorded_calls(&self) -> Vec<JsonRpcRequest> {
        self.calls.lock().unwrap().clone()
    }
}

impl HerdrTransport for RecordingTransport {
    fn call(
        &self,
        request: JsonRpcRequest,
    ) -> TransportFuture<'_, Result<JsonRpcResponse, HerdrError>> {
        self.calls.lock().unwrap().push(request.clone());
        let next = self.responses.lock().unwrap().pop_front();
        Box::pin(async move {
            match next {
                Some(Ok(val)) => Ok(JsonRpcResponse::ok(request.id, val)),
                Some(Err(err)) => Err(err),
                None => Err(HerdrError::CoreUnavailable {
                    reason: "no scripted response".to_owned(),
                }),
            }
        })
    }
}

fn pid(name: &str) -> ProjectId {
    serde_json::from_str(&format!("\"{name}\"")).unwrap()
}

fn wid(name: &str) -> WorktreeId {
    serde_json::from_str(&format!("\"{name}\"")).unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Kova Test")
        .env("GIT_AUTHOR_EMAIL", "test@kova.dev")
        .env("GIT_COMMITTER_NAME", "Kova Test")
        .env("GIT_COMMITTER_EMAIL", "test@kova.dev")
        .output()
        .expect("git command should execute");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    git(dir, &["init", "-b", "main"]);
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    git(dir, &["add", "src/main.rs"]);
    git(dir, &["commit", "-m", "initial"]);
}

fn make_session(
    project_id: ProjectId,
    worktree_id: WorktreeId,
    worktree_root: &Path,
    session_id: &str,
    kind: SessionKind,
    lifecycle: SessionLifecycle,
    availability: SessionAvailability,
) -> SessionSnapshot {
    SessionSnapshot {
        binding: SessionBinding {
            session_id: SessionId::new(session_id),
            project_id,
            worktree_id,
            worktree_root: worktree_root.to_path_buf(),
            expected_cwd: worktree_root.to_path_buf(),
            kind,
            name: Some(session_id.to_owned()),
            terminal: QualifiedTerminalRef {
                core: CoreIdentity {
                    machine: None,
                    core_id: "local".to_owned(),
                    generation: 1,
                },
                address: format!("t-{session_id}"),
            },
            spawn_pending: false,
            first_message_unconfirmed: false,
        },
        lifecycle,
        availability,
        output_len: 0,
        pending_draft: None,
    }
}

fn claude_kind() -> SessionKind {
    SessionKind::Agent(AgentProviderSpec {
        provider: AgentProviderKind::Claude,
        template: Some("claude".to_owned()),
        argv: vec!["claude".to_owned()],
        initial_task: None,
        verified_template: true,
    })
}

fn run_failure_payload(
    project_id: ProjectId,
    worktree_id: WorktreeId,
    root: &Path,
) -> HandoffPayload {
    HandoffPayload::assemble_run_failure(&RunFailureInput {
        project_id,
        worktree_id,
        project_root: root.to_path_buf(),
        worktree_root: root.to_path_buf(),
        command_or_profile: "cargo test".to_owned(),
        args: vec!["--password".to_owned(), "topsecret".to_owned()],
        exit_code: Some(101),
        signal: None,
        log_lines: vec!["panic: index out of bounds".to_owned()],
        port: Some(8180),
        env: BTreeMap::from([("API_TOKEN".to_owned(), "tok_secret_123".to_owned())]),
    })
}

fn debug_state_payload(
    project_id: ProjectId,
    worktree_id: WorktreeId,
    root: &Path,
) -> HandoffPayload {
    HandoffPayload::assemble_debug_state(&DebugStateInput {
        project_id,
        worktree_id,
        project_root: root.to_path_buf(),
        worktree_root: root.to_path_buf(),
        session_id: 42,
        thread_id: Some(7),
        selected_source_frame: Some(HandoffDebugFrame {
            frame_id: 1,
            name: "process_order".to_owned(),
            path: Some(PathBuf::from("src/orders.rs")),
            line: 88,
        }),
        selected_frames: vec![HandoffDebugFrame {
            frame_id: 1,
            name: "process_order".to_owned(),
            path: Some(PathBuf::from("src/orders.rs")),
            line: 88,
        }],
        selected_variables: vec![HandoffDebugVariable {
            name: "order_count".to_owned(),
            value: Some("3".to_owned()),
            type_name: Some("usize".to_owned()),
            evaluate_name: Some("order_count".to_owned()),
        }],
        env: BTreeMap::new(),
        console_tail: vec!["breakpoint hit".to_owned()],
    })
}

#[tokio::test]
async fn manager_delivers_crash_and_normal_debug_state_to_active_worktree_agent_and_handles_api_failure()
 {
    let tmp = TempDir::new().unwrap();
    let wt_a = tmp.path().join("wt_a");
    let wt_b = tmp.path().join("wt_b");
    fs::create_dir_all(&wt_a).unwrap();
    fs::create_dir_all(&wt_b).unwrap();
    let wt_a_canon = fs::canonicalize(&wt_a).unwrap();
    let wt_b_canon = fs::canonicalize(&wt_b).unwrap();

    let paths = KovaPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
    )
    .unwrap();
    let project_id = ProjectId::from_root(&wt_a, &paths).unwrap();
    let wt_a_id = WorktreeId::from_root(&wt_a, &paths).unwrap();
    let wt_b_id = WorktreeId::from_root(&wt_b, &paths).unwrap();

    let transport = RecordingTransport::with_handshake();
    let policy = EnvIsolationPolicy::from_sentinel_probe("KOVA_TEST_SENTINEL", &BTreeMap::new());
    let mut manager = HerdrSessionManager::new(Arc::clone(&transport), policy);
    drop(manager.handshake().await);

    // Start a Shell and an Agent in wt_a, and an Agent in wt_b.
    transport.push_ok(json!({ "address": "t-shell-a", "name": "Shell A" }));
    let _shell_a = manager
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_a_id.clone(),
            worktree_root: wt_a_canon.clone(),
            cwd: Some(wt_a_canon.clone()),
            kind: SessionKind::Shell,
            name: Some("Shell A".to_owned()),
            argv: vec!["/bin/zsh".to_owned()],
            env_overrides: BTreeMap::new(),
        })
        .await
        .expect("shell a");

    transport.push_ok(json!({ "address": "t-agent-a", "name": "Claude A" }));
    let agent_a = manager
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_a_id.clone(),
            worktree_root: wt_a_canon.clone(),
            cwd: Some(wt_a_canon.clone()),
            kind: claude_kind(),
            name: Some("Claude A".to_owned()),
            argv: Vec::new(),
            env_overrides: BTreeMap::new(),
        })
        .await
        .expect("agent a");

    transport.push_ok(json!({ "address": "t-agent-b", "name": "Claude B" }));
    let _agent_b = manager
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_b_id.clone(),
            worktree_root: wt_b_canon.clone(),
            cwd: Some(wt_b_canon.clone()),
            kind: claude_kind(),
            name: Some("Claude B".to_owned()),
            argv: Vec::new(),
            env_overrides: BTreeMap::new(),
        })
        .await
        .expect("agent b");

    let active_a = ActiveWorkspaceContext {
        project_id: project_id.clone(),
        project_root: wt_a_canon.clone(),
        worktree_id: wt_a_id.clone(),
        worktree_root: wt_a_canon.clone(),
    };

    let live_get_a = json!({
        "terminal": {
            "address": "t-agent-a",
            "cwd": wt_a_canon,
            "status": { "state": "idle" },
            "finished": false
        }
    });

    // 1. Crash (RunFailure) handoff routes strictly to agent_a (ignoring Shell A and Agent B).
    transport.push_ok(live_get_a.clone());
    transport.push_ok(json!({ "delivered": true }));
    let crash_payload = run_failure_payload(project_id.clone(), wt_a_id.clone(), &wt_a_canon);
    let crash_delivery = deliver_handoff_via_manager(&mut manager, Some(&active_a), &crash_payload)
        .await
        .expect("crash handoff delivered");
    assert_eq!(crash_delivery.session_id, agent_a.binding.session_id);
    assert_eq!(crash_delivery.mode, HandoffMode::RunFailure);
    assert!(!crash_delivery.sent_prompt.contains("topsecret"));
    assert!(!crash_delivery.sent_prompt.contains("tok_secret_123"));

    // 2. Normal DebugState handoff routes strictly to agent_a with distinct mode.
    transport.push_ok(live_get_a);
    transport.push_ok(json!({ "delivered": true }));
    let debug_payload = debug_state_payload(project_id.clone(), wt_a_id.clone(), &wt_a_canon);
    let debug_delivery = deliver_handoff_via_manager(&mut manager, Some(&active_a), &debug_payload)
        .await
        .expect("debug handoff delivered");
    assert_eq!(debug_delivery.session_id, agent_a.binding.session_id);
    assert_eq!(debug_delivery.mode, HandoffMode::DebugState);
    assert!(debug_delivery.sent_prompt.contains("Debug State Handoff"));
    assert!(debug_delivery.sent_prompt.contains("process_order"));

    // Verify no `force: true` was ever sent in Herdr calls.
    let send_calls: Vec<_> = transport
        .recorded_calls()
        .into_iter()
        .filter(|req| req.method == "terminal.send")
        .collect();
    assert_eq!(send_calls.len(), 2);
    for call in &send_calls {
        let target_addr = call
            .params
            .get("target")
            .or_else(|| call.params.get("address"))
            .and_then(Value::as_str);
        assert_eq!(target_addr, Some("t-agent-a"));
        assert!(call.params.get("force").is_none());
    }

    // 3. Herdr API failure returns actionable redacted error.
    transport.push_err(HerdrError::CoreUnavailable {
        reason: "socket closed (token=secret_sock_99)".to_owned(),
    });
    let api_err = deliver_handoff_via_manager(&mut manager, Some(&active_a), &crash_payload)
        .await
        .expect_err("API failure must return error");
    match api_err {
        AgentHandoffError::HerdrDeliveryFailed { reason } => {
            assert!(!reason.contains("secret_sock_99"));
            assert!(reason.contains("[REDACTED]"));
        }
        other => panic!("expected HerdrDeliveryFailed, got {other:?}"),
    }
}

#[tokio::test]
async fn coordinator_enforces_active_worktree_and_blocks_cross_project_and_missing_agent() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    init_repo(&repo_a);
    init_repo(&repo_b);

    let paths = KovaPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
    )
    .unwrap();
    let mut coord = WorktreeUiCoordinator::new(WorkspaceContexts::default(), paths);

    // 1. No active worktree -> actionable NoActiveWorktree error.
    let orphan_cmd = AgentHandoffCommand {
        payload: run_failure_payload(pid("proj-none"), wid("wt-none"), &repo_a),
    };
    assert_eq!(
        coord.dispatch_agent_handoff(&orphan_cmd),
        Err(AgentHandoffError::NoActiveWorktree)
    );

    // Open project A and project B, plus a task worktree in project A.
    let proj_a = coord.open_project(&repo_a).unwrap();
    let proj_b = coord.open_project(&repo_b).unwrap();
    let main_b_wt_id = coord.contexts().projects[&proj_b]
        .main_worktree()
        .unwrap()
        .id
        .clone();
    let active_b = match coord
        .handle_command(WorktreeHostCommand::SelectWorktree {
            project_id: proj_b.clone(),
            worktree_id: main_b_wt_id,
        })
        .unwrap()
    {
        WorktreeUiDispatchOutcome::Activated { active, .. } => active,
        other => panic!("expected Activated for project B, got {other:?}"),
    };
    assert_eq!(active_b.project_id, proj_b);

    let created = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: proj_a.clone(),
            branch: "feat/KOVA-106-test".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: BTreeMap::new(),
            port_offset: None,
            base_port: None,
        })
        .unwrap();
    let active_a_task = match created {
        WorktreeUiDispatchOutcome::WorktreeCreated { active, .. } => active,
        other => panic!("expected WorktreeCreated, got {other:?}"),
    };
    assert_eq!(active_a_task.project_id, proj_a);

    // Attach a live HerdrHostService.
    let transport = RecordingTransport::with_handshake();
    let (herdr, _events) = HerdrHostService::spawn(
        &tokio::runtime::Handle::current(),
        transport,
        EnvIsolationPolicy::default(),
    );
    coord.set_herdr_service(herdr);

    // Populate a live agent in Project B, and ONLY a Shell session in active Project A task worktree.
    coord.update_sessions(
        proj_b.clone(),
        active_b.worktree_id.clone(),
        vec![make_session(
            proj_b.clone(),
            active_b.worktree_id.clone(),
            &active_b.worktree_root,
            "agent-b",
            claude_kind(),
            SessionLifecycle::Idle,
            SessionAvailability::Live,
        )],
    );
    coord.update_sessions(
        proj_a.clone(),
        active_a_task.worktree_id.clone(),
        vec![make_session(
            proj_a.clone(),
            active_a_task.worktree_id.clone(),
            &active_a_task.worktree_root,
            "shell-a-only",
            SessionKind::Shell,
            SessionLifecycle::Idle,
            SessionAvailability::Live,
        )],
    );

    // 2. Shell-only active worktree -> NoActiveAgentInWorktree (never routes to Shell or Project B).
    let cmd_a_task = AgentHandoffCommand {
        payload: run_failure_payload(
            proj_a.clone(),
            active_a_task.worktree_id.clone(),
            &active_a_task.worktree_root,
        ),
    };
    assert_eq!(
        coord.dispatch_agent_handoff(&cmd_a_task),
        Err(AgentHandoffError::NoActiveAgentInWorktree {
            worktree_id: active_a_task.worktree_id.clone(),
        })
    );

    // 3. Cross-project payload targeting Project B while Project A is active -> blocked!
    let cmd_cross_project = AgentHandoffCommand {
        payload: run_failure_payload(
            proj_b.clone(),
            active_b.worktree_id.clone(),
            &active_b.worktree_root,
        ),
    };
    assert_eq!(
        coord.dispatch_agent_handoff(&cmd_cross_project),
        Err(AgentHandoffError::CrossProjectDeliveryBlocked {
            active_project_id: proj_a.clone(),
            requested_project_id: proj_b.clone(),
        })
    );

    // 4. Wrong worktree inside the same project -> WrongWorktreeContext.
    let wrong_wt = wid("wt-other-same-project");
    let cmd_wrong_wt = AgentHandoffCommand {
        payload: debug_state_payload(proj_a.clone(), wrong_wt.clone(), &repo_a),
    };
    assert_eq!(
        coord.dispatch_agent_handoff(&cmd_wrong_wt),
        Err(AgentHandoffError::WrongWorktreeContext {
            active_worktree_id: active_a_task.worktree_id.clone(),
            requested_worktree_id: wrong_wt,
        })
    );

    // 5. Blocked agent in active worktree -> AgentBlockedForHuman.
    coord.update_sessions(
        proj_a.clone(),
        active_a_task.worktree_id.clone(),
        vec![make_session(
            proj_a.clone(),
            active_a_task.worktree_id.clone(),
            &active_a_task.worktree_root,
            "agent-a-blocked",
            claude_kind(),
            SessionLifecycle::Blocked {
                kind: Some(BlockedKind::Permission),
                summary: Some("Approve command with token=secret_blocked_val".to_owned()),
            },
            SessionAvailability::Live,
        )],
    );
    let blocked_err = coord
        .dispatch_agent_handoff(&cmd_a_task)
        .expect_err("blocked agent must reject handoff");
    match blocked_err {
        AgentHandoffError::AgentBlockedForHuman {
            session_id,
            summary,
        } => {
            assert_eq!(session_id, SessionId::new("agent-a-blocked"));
            assert!(!summary.contains("secret_blocked_val"));
        }
        other => panic!("expected AgentBlockedForHuman, got {other:?}"),
    }

    // 6. Live non-blocked agent in active worktree -> delivered cleanly.
    coord.update_sessions(
        proj_a.clone(),
        active_a_task.worktree_id.clone(),
        vec![make_session(
            proj_a.clone(),
            active_a_task.worktree_id.clone(),
            &active_a_task.worktree_root,
            "agent-a-live",
            claude_kind(),
            SessionLifecycle::Idle,
            SessionAvailability::Live,
        )],
    );
    let outcome = coord.dispatch_agent_handoff(&cmd_a_task);
    let delivery = outcome
        .as_ref()
        .expect("live active agent must accept handoff");
    assert_eq!(delivery.session_id, SessionId::new("agent-a-live"));
    assert_eq!(delivery.worktree_id, active_a_task.worktree_id);

    let ui_res = to_ui_result(&cmd_a_task, &outcome);
    assert!(ui_res.succeeded);
    assert_eq!(ui_res.target_session_id.as_deref(), Some("agent-a-live"));

    // Verify resolver ignores finished or unavailable agents.
    let mut sessions = BTreeMap::new();
    sessions.insert(
        (proj_a.clone(), active_a_task.worktree_id.clone()),
        vec![
            make_session(
                proj_a.clone(),
                active_a_task.worktree_id.clone(),
                &active_a_task.worktree_root,
                "agent-finished",
                claude_kind(),
                SessionLifecycle::Finished,
                SessionAvailability::Live,
            ),
            make_session(
                proj_a.clone(),
                active_a_task.worktree_id.clone(),
                &active_a_task.worktree_root,
                "agent-disconnected",
                claude_kind(),
                SessionLifecycle::Idle,
                SessionAvailability::Stale,
            ),
        ],
    );
    assert_eq!(
        resolve_active_worktree_agent(Some(&active_a_task), &sessions, &cmd_a_task.payload),
        Err(AgentHandoffError::NoActiveAgentInWorktree {
            worktree_id: active_a_task.worktree_id,
        })
    );
}
