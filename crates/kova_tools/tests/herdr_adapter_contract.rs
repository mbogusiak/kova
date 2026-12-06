//! Contract tests for the headless Herdr adapter and per-worktree session manager (`KOVA-102`).
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "contract tests assert exact protocol and boundary invariants across multi-step scenarios"
)]

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kova_config::KovaPaths;
use kova_core::{ActiveWorkspaceContext, ProjectId, WorktreeId};
use kova_tools::herdr::{
    AgentProviderKind, AgentProviderSpec, BlockedKind, CoreAvailability, CoreEventEnvelope,
    EnvIsolationPolicy, HerdrAdapter, HerdrError, HerdrSessionManager, HerdrTransport,
    JsonRpcRequest, JsonRpcResponse, KillConfirmation, METHOD_EVENTS_SUBSCRIBE, METHOD_HELLO,
    METHOD_RPC_DISCOVER, METHOD_TERMINAL_GET, METHOD_TERMINAL_INTERRUPT, METHOD_TERMINAL_KILL,
    METHOD_TERMINAL_LIST, METHOD_TERMINAL_RUN, METHOD_TERMINAL_SEND, METHOD_TERMINAL_WAIT,
    OscStatusReport, REQUIRED_CORE_METHODS, SendOutcome, SessionAvailability, SessionId,
    SessionKind, SessionLifecycle, StartSessionRequest, StopOutcome, TerminalSummary,
    TransportFuture, UnavailableTransport,
};
use serde_json::{Value, json};
use tempfile::TempDir;

type ScriptedHandler = Box<dyn Fn(&JsonRpcRequest) -> Result<JsonRpcResponse, HerdrError> + Send>;

struct MockHerdrTransport {
    recorded: Mutex<Vec<JsonRpcRequest>>,
    responses: Mutex<VecDeque<ScriptedHandler>>,
}

impl std::fmt::Debug for MockHerdrTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockHerdrTransport").finish_non_exhaustive()
    }
}

impl MockHerdrTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            recorded: Mutex::new(Vec::new()),
            responses: Mutex::new(VecDeque::new()),
        })
    }

    fn push_ok(&self, result: Value) {
        self.responses
            .lock()
            .unwrap()
            .push_back(Box::new(move |req| {
                Ok(JsonRpcResponse::ok(req.id, result.clone()))
            }));
    }

    fn push_rpc_err(&self, code: i64, core_code: &str, message: &str, extra_data: Option<Value>) {
        let core_code = core_code.to_owned();
        let message = message.to_owned();
        self.responses
            .lock()
            .unwrap()
            .push_back(Box::new(move |req| {
                let mut data = match &extra_data {
                    Some(Value::Object(map)) => map.clone(),
                    _ => serde_json::Map::new(),
                };
                data.insert("code".to_owned(), Value::String(core_code.clone()));
                Ok(JsonRpcResponse {
                    jsonrpc: "2.0".to_owned(),
                    id: Some(req.id),
                    result: None,
                    error: Some(kova_tools::herdr::JsonRpcErrorObject {
                        code,
                        message: message.clone(),
                        data: Some(Value::Object(data)),
                    }),
                })
            }));
    }

    fn push_transport_err(&self, reason: &str) {
        let reason = reason.to_owned();
        self.responses.lock().unwrap().push_back(Box::new(move |_| {
            Err(HerdrError::CoreUnavailable {
                reason: reason.clone(),
            })
        }));
    }

    fn push_handshake(&self, core_id: &str, machine: Option<&str>) {
        self.push_ok(json!({
            "version": "0.1.23",
            "generation": 1,
            "core_id": core_id,
            "machine": machine,
        }));
        let methods: Vec<Value> = REQUIRED_CORE_METHODS
            .iter()
            .map(|name| json!({ "name": name }))
            .chain([
                json!({ "name": "terminal.keys" }),
                json!({ "name": "terminal.wait" }),
            ])
            .collect();
        self.push_ok(json!({ "methods": methods }));
    }

    fn recorded(&self) -> Vec<JsonRpcRequest> {
        self.recorded.lock().unwrap().clone()
    }

    fn count_method(&self, method: &str) -> usize {
        self.recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|req| req.method == method)
            .count()
    }
}

impl HerdrTransport for MockHerdrTransport {
    fn call(
        &self,
        request: JsonRpcRequest,
    ) -> TransportFuture<'_, Result<JsonRpcResponse, HerdrError>> {
        self.recorded.lock().unwrap().push(request.clone());
        let handler = self.responses.lock().unwrap().pop_front();
        Box::pin(async move {
            let Some(handler) = handler else {
                return Err(HerdrError::CoreUnavailable {
                    reason: format!("no scripted mock response for `{}`", request.method),
                });
            };
            handler(&request)
        })
    }
}

fn temp_kova_paths(temp: &TempDir) -> KovaPaths {
    KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .expect("valid temp KovaPaths")
}

fn workspace_ctx(
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    project_root: &Path,
    worktree_root: &Path,
) -> ActiveWorkspaceContext {
    ActiveWorkspaceContext {
        project_id: project_id.clone(),
        worktree_id: worktree_id.clone(),
        project_root: project_root.to_path_buf(),
        worktree_root: worktree_root.to_path_buf(),
    }
}

#[tokio::test]
async fn handshake_and_capability_gates_fail_closed() {
    // 1. Happy path
    let mock = MockHerdrTransport::new();
    mock.push_handshake("core-local-1", None);
    let adapter = HerdrAdapter::new(Arc::clone(&mock));
    let avail = adapter.handshake().await;
    match avail {
        CoreAvailability::Ready {
            version,
            generation,
            capabilities,
            ..
        } => {
            assert_eq!(version, "0.1.23");
            assert_eq!(generation, 1);
            assert!(!capabilities.supports_split);
            assert!(!capabilities.supports_agent_api);
            assert!(!capabilities.supports_resume);
        }
        other => panic!("expected Ready, got {other:?}"),
    }

    // 2. Unsupported generation -> Incompatible
    let mock_bad_gen = MockHerdrTransport::new();
    mock_bad_gen.push_rpc_err(
        -32001,
        "unsupported_generation",
        "client generation 1 is unsupported",
        Some(json!({ "version": "0.2.0", "generation": 2 })),
    );
    let adapter_bad_gen = HerdrAdapter::new(mock_bad_gen);
    match adapter_bad_gen.handshake().await {
        CoreAvailability::Incompatible {
            observed_version,
            observed_generation,
            ..
        } => {
            assert_eq!(observed_version.as_deref(), Some("0.2.0"));
            assert_eq!(observed_generation, Some(2));
        }
        other => panic!("expected Incompatible, got {other:?}"),
    }

    // 3. Missing required method -> Incompatible
    let mock_missing = MockHerdrTransport::new();
    mock_missing.push_ok(json!({
        "version": "0.1.23",
        "generation": 1,
        "core_id": "core-1",
    }));
    mock_missing.push_ok(json!({ "methods": ["terminal.list"] }));
    let adapter_missing = HerdrAdapter::new(mock_missing);
    assert!(matches!(
        adapter_missing.handshake().await,
        CoreAvailability::Incompatible { .. }
    ));

    // 4. Transport unavailable -> CoreAvailability::Unavailable
    let unavailable = Arc::new(UnavailableTransport::new("socket missing"));
    let adapter_unavail = HerdrAdapter::new(unavailable);
    assert!(matches!(
        adapter_unavail.handshake().await,
        CoreAvailability::Unavailable { .. }
    ));

    // 5. Unsupported methods rejected locally without wire traffic
    for method in ["terminal.split", "agent.run", "terminal.keep"] {
        assert!(matches!(
            adapter.reject_unsupported_method(method),
            Err(HerdrError::UnsupportedOperation { .. })
        ));
    }
}

#[tokio::test]
async fn worktree_isolation_cwd_and_remote_qualification_enforced() {
    let temp = TempDir::new().expect("temp dir");
    let paths = temp_kova_paths(&temp);
    let wt_a = temp.path().join("wt_a");
    let wt_b = temp.path().join("wt_b");
    std::fs::create_dir_all(wt_a.join("src/main")).expect("wt_a dir");
    std::fs::create_dir_all(wt_b.join("src/main")).expect("wt_b dir");
    let wt_a_canon = std::fs::canonicalize(&wt_a).expect("canon a");
    let wt_b_canon = std::fs::canonicalize(&wt_b).expect("canon b");

    let project_id = ProjectId::from_root(&wt_a, &paths).expect("project id");
    let wt_a_id = WorktreeId::from_root(&wt_a, &paths).expect("wt a id");
    let wt_b_id = WorktreeId::from_root(&wt_b, &paths).expect("wt b id");

    let mock = MockHerdrTransport::new();
    mock.push_handshake("core-remote", Some("buildbox"));
    let mut mgr =
        HerdrSessionManager::new(Arc::clone(&mock), EnvIsolationPolicy::default_blocked());
    assert!(mgr.handshake().await.is_ready());

    // Start Shell in worktree A and worktree B with identical relative subpath `src/main`.
    mock.push_ok(json!({ "address": "t1", "name": "shell-a" }));
    let sess_a = mgr
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_a_id.clone(),
            worktree_root: wt_a.clone(),
            cwd: Some(PathBuf::from("src/main")),
            kind: SessionKind::Shell,
            argv: vec!["/bin/sh".to_owned()],
            env_overrides: BTreeMap::new(),
            name: Some("shell-a".to_owned()),
        })
        .await
        .expect("start A");
    assert_eq!(sess_a.binding.terminal.qualified_address(), "buildbox/t1");

    mock.push_ok(json!({ "address": "t2", "name": "shell-b" }));
    let sess_b = mgr
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_b_id.clone(),
            worktree_root: wt_b.clone(),
            cwd: Some(PathBuf::from("src/main")),
            kind: SessionKind::Shell,
            argv: vec!["/bin/sh".to_owned()],
            env_overrides: BTreeMap::new(),
            name: Some("shell-b".to_owned()),
        })
        .await
        .expect("start B");
    assert_eq!(sess_b.binding.terminal.qualified_address(), "buildbox/t2");

    // Foreign terminal returned by terminal.list is NEVER registered as a Kova session.
    mock.push_ok(json!({
        "terminals": [
            {
                "address": "t99",
                "machine": "buildbox",
                "cwd": wt_a_canon,
                "labels": {
                    "kova.project_id": project_id.as_str(),
                    "kova.worktree_id": wt_a_id.as_str()
                }
            }
        ]
    }));
    let inventory = mgr.refresh_inventory(false).await.expect("list inventory");
    assert_eq!(inventory.len(), 1);
    assert_eq!(mgr.list_worktree_sessions(&project_id, &wt_a_id).len(), 1);
    assert_eq!(mgr.list_worktree_sessions(&project_id, &wt_b_id).len(), 1);

    // Sending to an unknown/foreign session ID is denied before any RPC call.
    let before = mock.recorded().len();
    let foreign_outcome = mgr
        .send_input(&SessionId::new("foreign-t99"), "ls\n".to_owned(), None)
        .await;
    assert!(matches!(
        foreign_outcome,
        SendOutcome::Rejected {
            reason: HerdrError::OwnershipDenied { .. },
            draft_preserved: false
        }
    ));
    assert_eq!(mock.recorded().len(), before);

    // If Core reports terminal A drifted into worktree B's cwd, send is rejected fail-closed.
    mock.push_ok(json!({
        "terminal": {
            "address": "t1",
            "machine": "buildbox",
            "cwd": wt_b_canon,
            "finished": false
        }
    }));
    let escaped_outcome = mgr
        .send_input(&sess_a.binding.session_id, "pwd\n".to_owned(), None)
        .await;
    assert!(matches!(
        escaped_outcome,
        SendOutcome::Rejected {
            reason: HerdrError::CwdOutOfWorktree { .. },
            draft_preserved: true
        }
    ));
    assert_eq!(mock.count_method(METHOD_TERMINAL_SEND), 0);

    // Valid send to session A uses the qualified remote target `buildbox/t1`.
    mock.push_ok(json!({
        "terminal": {
            "address": "t1",
            "machine": "buildbox",
            "cwd": wt_a_canon.join("src/main"),
            "status": { "state": "idle" },
            "finished": false
        }
    }));
    mock.push_ok(json!({ "delivered": true, "timed_out": false }));
    let ok_outcome = mgr
        .send_input(&sess_a.binding.session_id, "echo A\n".to_owned(), None)
        .await;
    assert_eq!(ok_outcome, SendOutcome::Delivered);
    let send_req = mock
        .recorded()
        .into_iter()
        .find(|r| r.method == METHOD_TERMINAL_SEND)
        .expect("send request recorded");
    assert_eq!(send_req.params["target"], "buildbox/t1");
}

#[tokio::test]
async fn output_and_draft_preserved_across_worktree_switch_and_stale_unavailable() {
    let temp = TempDir::new().expect("temp dir");
    let paths = temp_kova_paths(&temp);
    let wt_a = temp.path().join("wt_a");
    let wt_b = temp.path().join("wt_b");
    std::fs::create_dir_all(&wt_a).expect("wt_a");
    std::fs::create_dir_all(&wt_b).expect("wt_b");
    let wt_a_canon = std::fs::canonicalize(&wt_a).expect("canon a");
    let wt_b_canon = std::fs::canonicalize(&wt_b).expect("canon b");

    let project_id = ProjectId::from_root(&wt_a, &paths).expect("project id");
    let wt_a_id = WorktreeId::from_root(&wt_a, &paths).expect("wt a id");
    let wt_b_id = WorktreeId::from_root(&wt_b, &paths).expect("wt b id");

    let mock = MockHerdrTransport::new();
    mock.push_handshake("core-1", None);
    let mut mgr =
        HerdrSessionManager::new(Arc::clone(&mock), EnvIsolationPolicy::default_blocked());
    assert!(mgr.handshake().await.is_ready());
    mgr.switch_worktree(workspace_ctx(
        &project_id,
        &wt_a_id,
        &wt_a_canon,
        &wt_a_canon,
    ));

    mock.push_ok(json!({ "address": "t1" }));
    let sess_a = mgr
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_a_id.clone(),
            worktree_root: wt_a.clone(),
            cwd: None,
            kind: SessionKind::Shell,
            argv: vec!["/bin/sh".to_owned()],
            env_overrides: BTreeMap::new(),
            name: None,
        })
        .await
        .expect("start A");

    mock.push_ok(
        json!({ "output": "hello from A\n", "next_seq": 5, "truncated": false, "finished": false }),
    );
    let out = mgr
        .read_output(&sess_a.binding.session_id, None)
        .await
        .expect("read A");
    assert_eq!(out, "hello from A\n");

    // Switch to B, then back to A: output of A must remain intact.
    mgr.switch_worktree(workspace_ctx(
        &project_id,
        &wt_b_id,
        &wt_a_canon,
        &wt_b_canon,
    ));
    assert_eq!(
        mgr.session(&sess_a.binding.session_id)
            .expect("session A still present")
            .output
            .as_str(),
        "hello from A\n"
    );
    mgr.switch_worktree(workspace_ctx(
        &project_id,
        &wt_a_id,
        &wt_a_canon,
        &wt_a_canon,
    ));
    assert_eq!(
        mgr.session(&sess_a.binding.session_id)
            .expect("session A still present")
            .output
            .as_str(),
        "hello from A\n"
    );

    // Healthy Core returning an empty list is NOT CoreUnavailable.
    mock.push_ok(json!({ "terminals": [] }));
    let empty = mgr.refresh_inventory(false).await.expect("empty list ok");
    assert_eq!(empty.len(), 0);
    assert!(mgr.availability().is_ready());

    // Transport loss transitions to CoreAvailability::Unavailable { stale_snapshot: true }
    // and keeps cached output.
    mock.push_transport_err("connection reset");
    let err = mgr.refresh_inventory(false).await.unwrap_err();
    assert!(matches!(err, HerdrError::CoreUnavailable { .. }));
    assert!(matches!(
        mgr.availability(),
        CoreAvailability::Unavailable {
            stale_snapshot: true,
            ..
        }
    ));
    let rec = mgr
        .session(&sess_a.binding.session_id)
        .expect("record kept");
    assert_eq!(rec.availability, SessionAvailability::Stale);
    assert_eq!(rec.output.as_str(), "hello from A\n");
}

#[tokio::test]
async fn osc_7501_lifecycle_and_missed_event_resnapshot_without_new_session() {
    let temp = TempDir::new().expect("temp dir");
    let paths = temp_kova_paths(&temp);
    let wt = temp.path().join("wt");
    std::fs::create_dir_all(&wt).expect("wt");
    let wt_canon = std::fs::canonicalize(&wt).expect("canon");
    let project_id = ProjectId::from_root(&wt, &paths).expect("project id");
    let wt_id = WorktreeId::from_root(&wt, &paths).expect("wt id");

    let mock = MockHerdrTransport::new();
    mock.push_handshake("core-1", None);
    let mut mgr =
        HerdrSessionManager::new(Arc::clone(&mock), EnvIsolationPolicy::default_blocked());
    assert!(mgr.handshake().await.is_ready());

    mock.push_ok(json!({ "address": "t7" }));
    let sess = mgr
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_id.clone(),
            worktree_root: wt.clone(),
            cwd: None,
            kind: SessionKind::Shell,
            argv: vec!["/bin/sh".to_owned()],
            env_overrides: BTreeMap::new(),
            name: None,
        })
        .await
        .expect("start");
    let sid = sess.binding.session_id.clone();

    // Screen text with "Allow? [y/N]" or "ERROR:" must NEVER alter OSC 7501 lifecycle.
    mock.push_ok(json!({
        "output": "ERROR: something\nAllow? [y/N]\n",
        "next_seq": 10,
        "truncated": false,
        "finished": false
    }));
    drop(mgr.read_output(&sid, None).await.expect("read"));
    assert_eq!(
        mgr.session(&sid).expect("rec").lifecycle,
        SessionLifecycle::Unknown
    );

    // Apply OSC 7501 transitions via events.subscribe.
    let states = [
        (
            Some(OscStatusReport {
                state: "working".to_owned(),
                kind: None,
                summary: None,
                message: None,
            }),
            SessionLifecycle::Working,
        ),
        (
            Some(OscStatusReport {
                state: "blocked".to_owned(),
                kind: Some("permission".to_owned()),
                summary: Some("Run rm -rf?".to_owned()),
                message: None,
            }),
            SessionLifecycle::Blocked {
                kind: Some(BlockedKind::Permission),
                summary: Some("Run rm -rf?".to_owned()),
            },
        ),
        (
            Some(OscStatusReport {
                state: "done".to_owned(),
                kind: None,
                summary: None,
                message: None,
            }),
            SessionLifecycle::Done,
        ),
        (
            Some(OscStatusReport {
                state: "error".to_owned(),
                kind: None,
                summary: None,
                message: Some("exit 1".to_owned()),
            }),
            SessionLifecycle::Error {
                message: Some("exit 1".to_owned()),
            },
        ),
        (None, SessionLifecycle::Unknown),
    ];

    for (idx, (osc, expected)) in states.into_iter().enumerate() {
        let events = vec![CoreEventEnvelope::StatusChanged {
            target: "t7".to_owned(),
            status: osc,
        }];
        mock.push_ok(json!({ "events": events, "next_seq": (idx as u64) + 1 }));
        let updated = mgr.poll_events().await.expect("poll");
        assert_eq!(updated, vec![sid.clone()]);
        assert_eq!(mgr.session(&sid).expect("rec").lifecycle, expected);
    }

    // Missed event gap triggers resnapshot via terminal.list without creating a new session.
    mock.push_ok(json!({
        "events": [{ "type": "missed", "expected_seq": 6, "current_seq": 20 }],
        "next_seq": 20
    }));
    mock.push_ok(json!({
        "terminals": [
            TerminalSummary {
                address: "t7".to_owned(),
                name: None,
                cwd: Some(wt_canon),
                status: Some(OscStatusReport {
                    state: "idle".to_owned(),
                    kind: None,
                    summary: None,
                    message: None,
                }),
                finished: false,
                labels: BTreeMap::new(),
                machine: None,
            }
        ]
    }));
    drop(mgr.poll_events().await.expect("poll missed"));
    assert_eq!(mgr.list_worktree_sessions(&project_id, &wt_id).len(), 1);
    assert_eq!(
        mgr.session(&sid).expect("rec").lifecycle,
        SessionLifecycle::Idle
    );
    assert_eq!(mock.count_method(METHOD_TERMINAL_RUN), 1);
    assert!(mock.count_method(METHOD_TERMINAL_LIST) >= 1);
}

#[tokio::test]
async fn blocked_prompt_forbids_force_and_auto_yn_and_preserves_draft() {
    let temp = TempDir::new().expect("temp dir");
    let paths = temp_kova_paths(&temp);
    let wt = temp.path().join("wt");
    std::fs::create_dir_all(&wt).expect("wt");
    let wt_canon = std::fs::canonicalize(&wt).expect("canon");
    let project_id = ProjectId::from_root(&wt, &paths).expect("project id");
    let wt_id = WorktreeId::from_root(&wt, &paths).expect("wt id");

    let mock = MockHerdrTransport::new();
    mock.push_handshake("core-1", None);
    let mut mgr =
        HerdrSessionManager::new(Arc::clone(&mock), EnvIsolationPolicy::default_blocked());
    assert!(mgr.handshake().await.is_ready());

    mock.push_ok(json!({ "address": "t3" }));
    let sess = mgr
        .start_session(StartSessionRequest {
            project_id,
            worktree_id: wt_id,
            worktree_root: wt,
            cwd: None,
            kind: SessionKind::Shell,
            argv: vec!["/bin/sh".to_owned()],
            env_overrides: BTreeMap::new(),
            name: None,
        })
        .await
        .expect("start");
    let sid = sess.binding.session_id.clone();

    // Live terminal.get reports `blocked` (permission).
    mock.push_ok(json!({
        "terminal": {
            "address": "t3",
            "cwd": wt_canon,
            "status": {
                "state": "blocked",
                "kind": "permission",
                "summary": "Allow write?"
            },
            "finished": false
        }
    }));
    let outcome = mgr
        .send_input(&sid, "continue task\n".to_owned(), Some(3000))
        .await;
    assert_eq!(
        outcome,
        SendOutcome::BlockedForHuman {
            kind: Some(BlockedKind::Permission),
            summary: Some("Allow write?".to_owned()),
            draft_preserved: true,
        }
    );
    assert_eq!(
        mgr.session(&sid)
            .expect("rec")
            .pending_draft
            .as_ref()
            .expect("draft preserved")
            .text,
        "continue task\n"
    );

    // send_keys is also refused while blocked (no automated Y/N).
    let keys_err = mgr
        .send_keys(&sid, vec!["y".to_owned(), "Enter".to_owned()])
        .await
        .unwrap_err();
    assert!(matches!(keys_err, HerdrError::BlockedForHuman { .. }));

    // Verify NO request ever sent `force` or `terminal.send` / `terminal.keys`.
    for req in mock.recorded() {
        assert!(
            req.params.get("force").is_none(),
            "adapter must never serialize `force` on any request: {req:?}"
        );
        assert_ne!(req.method, METHOD_TERMINAL_SEND);
    }
}

#[tokio::test]
async fn error_matrix_explicit_retry_and_no_auto_retry_for_mutations() {
    let temp = TempDir::new().expect("temp dir");
    let paths = temp_kova_paths(&temp);
    let wt = temp.path().join("wt");
    std::fs::create_dir_all(&wt).expect("wt");
    let wt_canon = std::fs::canonicalize(&wt).expect("canon");
    let project_id = ProjectId::from_root(&wt, &paths).expect("project id");
    let wt_id = WorktreeId::from_root(&wt, &paths).expect("wt id");

    let mock = MockHerdrTransport::new();
    mock.push_handshake("core-1", None);
    let mut mgr =
        HerdrSessionManager::new(Arc::clone(&mock), EnvIsolationPolicy::default_blocked());
    assert!(mgr.handshake().await.is_ready());

    // 1. name_taken & spawn_failed on start (no auto-retry)
    mock.push_rpc_err(-32010, "name_taken", "duplicate name", None);
    let err = mgr
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_id.clone(),
            worktree_root: wt.clone(),
            cwd: None,
            kind: SessionKind::Shell,
            argv: vec!["/bin/sh".to_owned()],
            env_overrides: BTreeMap::new(),
            name: Some("dup".to_owned()),
        })
        .await
        .unwrap_err();
    assert!(matches!(err, HerdrError::NameConflict { .. }));
    assert_eq!(mock.count_method(METHOD_TERMINAL_RUN), 1);

    mock.push_rpc_err(-32011, "spawn_failed", "exec error", None);
    let err = mgr
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_id.clone(),
            worktree_root: wt.clone(),
            cwd: None,
            kind: SessionKind::Shell,
            argv: vec!["/bin/sh".to_owned()],
            env_overrides: BTreeMap::new(),
            name: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, HerdrError::StartFailed { .. }));
    assert_eq!(mock.count_method(METHOD_TERMINAL_RUN), 2);

    // 2. spawn_pending + first_message.sent == false -> inspect_spawn_pending uses terminal.get (NOT duplicate run!)
    mock.push_ok(json!({
        "address": "t5",
        "name": "pending-shell",
        "spawn_pending": true,
        "first_message": { "sent": false, "reason": "not ready" }
    }));
    let pending_sess = mgr
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_id.clone(),
            worktree_root: wt.clone(),
            cwd: None,
            kind: SessionKind::Shell,
            argv: vec!["/bin/sh".to_owned()],
            env_overrides: BTreeMap::new(),
            name: Some("pending-shell".to_owned()),
        })
        .await
        .expect("spawn pending recorded");
    assert!(pending_sess.binding.spawn_pending);
    assert!(pending_sess.binding.first_message_unconfirmed);
    let sid = pending_sess.binding.session_id.clone();

    mock.push_ok(json!({
        "terminal": {
            "address": "t5",
            "cwd": wt_canon,
            "status": { "state": "idle" },
            "finished": false
        }
    }));
    let inspected = mgr.inspect_spawn_pending(&sid).await.expect("inspect");
    assert!(!inspected.binding.spawn_pending);
    assert_eq!(inspected.lifecycle, SessionLifecycle::Idle);
    assert_eq!(mock.count_method(METHOD_TERMINAL_RUN), 3);
    assert_eq!(mock.count_method(METHOD_TERMINAL_GET), 1);

    // 3. send wait timeout -> PendingCheckIn with preserved draft
    mock.push_ok(json!({
        "terminal": { "address": "t5", "cwd": wt_canon, "status": { "state": "idle" }, "finished": false }
    }));
    mock.push_ok(json!({ "delivered": false, "timed_out": true }));
    let pending_send = mgr.send_input(&sid, "draft-1".to_owned(), Some(3000)).await;
    assert_eq!(
        pending_send,
        SendOutcome::PendingCheckIn {
            draft_preserved: true
        }
    );
    assert_eq!(
        mgr.session(&sid)
            .unwrap()
            .pending_draft
            .as_ref()
            .unwrap()
            .text,
        "draft-1"
    );

    // 4. status_mismatch -> refreshes via terminal.get, does NOT auto-resend, preserves draft
    let sends_before = mock.count_method(METHOD_TERMINAL_SEND);
    mock.push_ok(json!({
        "terminal": { "address": "t5", "cwd": wt_canon, "status": { "state": "idle" }, "finished": false }
    }));
    mock.push_rpc_err(
        -32012,
        "status_mismatch",
        "expected idle, got working",
        None,
    );
    mock.push_ok(json!({
        "terminal": { "address": "t5", "cwd": wt_canon, "status": { "state": "working" }, "finished": false }
    }));
    let mismatch = mgr.send_input(&sid, "draft-2".to_owned(), None).await;
    assert!(matches!(
        mismatch,
        SendOutcome::Rejected {
            reason: HerdrError::StatusMismatch { .. },
            draft_preserved: true
        }
    ));
    assert_eq!(mock.count_method(METHOD_TERMINAL_SEND), sends_before + 1);
    assert_eq!(
        mgr.session(&sid).unwrap().lifecycle,
        SessionLifecycle::Working
    );
    assert_eq!(
        mgr.session(&sid)
            .unwrap()
            .pending_draft
            .as_ref()
            .unwrap()
            .text,
        "draft-2"
    );

    // 5. cancelled -> preserves draft, no auto-resend
    mock.push_ok(json!({
        "terminal": { "address": "t5", "cwd": wt_canon, "status": { "state": "idle" }, "finished": false }
    }));
    mock.push_rpc_err(-32013, "cancelled", "user cancelled", None);
    let cancelled = mgr.send_input(&sid, "draft-3".to_owned(), None).await;
    assert!(matches!(
        cancelled,
        SendOutcome::Rejected {
            reason: HerdrError::Cancelled { .. },
            draft_preserved: true
        }
    ));
    assert_eq!(
        mgr.session(&sid)
            .unwrap()
            .pending_draft
            .as_ref()
            .unwrap()
            .text,
        "draft-3"
    );

    // 6. terminal.wait timeout -> ended: false (Working, not Done)
    mock.push_ok(json!({
        "ended": false,
        "status": { "state": "working" }
    }));
    let waited = mgr.wait_session(&sid, Some(1000)).await.expect("wait");
    assert!(!waited.ended);
    assert_eq!(
        mgr.session(&sid).unwrap().lifecycle,
        SessionLifecycle::Working
    );
    assert_eq!(mock.count_method(METHOD_TERMINAL_WAIT), 1);

    // 7. not_found and machine_unknown mark session availability while keeping record
    mock.push_rpc_err(-32014, "not_found", "missing terminal", None);
    let missing = mgr.read_output(&sid, None).await.unwrap_err();
    assert!(matches!(missing, HerdrError::TerminalMissing { .. }));
    assert_eq!(
        mgr.session(&sid).unwrap().availability,
        SessionAvailability::TerminalMissing
    );

    mock.push_rpc_err(-32015, "machine_unknown", "unknown machine", None);
    let mach = mgr.read_output(&sid, None).await.unwrap_err();
    assert!(matches!(mach, HerdrError::MachineUnavailable { .. }));
    assert_eq!(
        mgr.session(&sid).unwrap().availability,
        SessionAvailability::MachineUnavailable
    );
}

#[tokio::test]
async fn stop_uses_interrupt_first_and_kill_requires_explicit_confirmation() {
    let temp = TempDir::new().expect("temp dir");
    let paths = temp_kova_paths(&temp);
    let wt = temp.path().join("wt");
    std::fs::create_dir_all(&wt).expect("wt");
    let wt_canon = std::fs::canonicalize(&wt).expect("canon");
    let project_id = ProjectId::from_root(&wt, &paths).expect("project id");
    let wt_id = WorktreeId::from_root(&wt, &paths).expect("wt id");

    let mock = MockHerdrTransport::new();
    mock.push_handshake("core-1", None);
    let mut mgr =
        HerdrSessionManager::new(Arc::clone(&mock), EnvIsolationPolicy::default_blocked());
    assert!(mgr.handshake().await.is_ready());

    mock.push_ok(json!({ "address": "t8" }));
    let sess = mgr
        .start_session(StartSessionRequest {
            project_id,
            worktree_id: wt_id,
            worktree_root: wt,
            cwd: None,
            kind: SessionKind::Shell,
            argv: vec!["/bin/sh".to_owned()],
            env_overrides: BTreeMap::new(),
            name: None,
        })
        .await
        .expect("start");
    let sid = sess.binding.session_id.clone();

    // Default stop uses terminal.interrupt ONLY (never escalates to terminal.kill).
    mock.push_ok(json!({
        "terminal": { "address": "t8", "cwd": wt_canon, "status": { "state": "working" }, "finished": false }
    }));
    mock.push_ok(json!({ "requested": true, "confirmed": false }));
    let outcome = mgr
        .stop_interrupt(&sid, Some(1000))
        .await
        .expect("interrupt");
    assert_eq!(outcome, StopOutcome::StopRequested);
    assert_eq!(mock.count_method(METHOD_TERMINAL_INTERRUPT), 1);
    assert_eq!(mock.count_method(METHOD_TERMINAL_KILL), 0);

    // Mismatched KillConfirmation is rejected before any RPC call.
    let bad_confirm = KillConfirmation {
        session_id: sid.clone(),
        terminal_address: "wrong-addr".to_owned(),
    };
    let err = mgr.stop_kill_confirmed(&bad_confirm).await.unwrap_err();
    assert!(matches!(err, HerdrError::KillConfirmationMismatch { .. }));
    assert_eq!(mock.count_method(METHOD_TERMINAL_KILL), 0);

    // Transport failure during confirmed kill returns StopUnconfirmed and retains binding.
    let good_confirm = KillConfirmation {
        session_id: sid.clone(),
        terminal_address: "t8".to_owned(),
    };
    mock.push_ok(json!({
        "terminal": { "address": "t8", "cwd": wt_canon, "finished": false }
    }));
    mock.push_transport_err("socket closed");
    let unconfirmed = mgr
        .stop_kill_confirmed(&good_confirm)
        .await
        .expect("unconfirmed outcome");
    assert!(matches!(unconfirmed, StopOutcome::StopUnconfirmed { .. }));
    assert!(mgr.session(&sid).is_some());

    // After Core reconnects, confirmed kill succeeds and marks session Finished.
    mock.push_handshake("core-1", None);
    assert!(mgr.handshake().await.is_ready());
    mock.push_ok(json!({
        "terminal": { "address": "t8", "cwd": wt_canon, "finished": false }
    }));
    mock.push_ok(json!({ "killed": true }));
    let killed = mgr
        .stop_kill_confirmed(&good_confirm)
        .await
        .expect("killed");
    assert_eq!(killed, StopOutcome::StopRequested);
    assert_eq!(
        mgr.session(&sid).unwrap().lifecycle,
        SessionLifecycle::Finished
    );
    assert_eq!(mock.count_method(METHOD_TERMINAL_KILL), 2);
}

#[tokio::test]
async fn agent_provider_and_synthetic_env_sentinel_gates_block_unverified_starts() {
    let temp = TempDir::new().expect("temp dir");
    let paths = temp_kova_paths(&temp);
    let wt = temp.path().join("wt");
    std::fs::create_dir_all(&wt).expect("wt");
    let project_id = ProjectId::from_root(&wt, &paths).expect("project id");
    let wt_id = WorktreeId::from_root(&wt, &paths).expect("wt id");

    // 1. Unverified provider template -> ProviderBlocked, zero RPC calls, no fallback.
    let mock = MockHerdrTransport::new();
    mock.push_handshake("core-1", None);
    let mut mgr =
        HerdrSessionManager::new(Arc::clone(&mock), EnvIsolationPolicy::default_blocked());
    assert!(mgr.handshake().await.is_ready());

    let unverified = mgr
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_id.clone(),
            worktree_root: wt.clone(),
            cwd: None,
            kind: SessionKind::Agent(AgentProviderSpec {
                provider: AgentProviderKind::Claude,
                template: None,
                argv: vec!["claude".to_owned()],
                initial_task: None,
                verified_template: false,
            }),
            argv: Vec::new(),
            env_overrides: BTreeMap::new(),
            name: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(unverified, HerdrError::ProviderBlocked { .. }));
    assert_eq!(mock.count_method(METHOD_TERMINAL_RUN), 0);

    // 2. Synthetic inherited-secret sentinel leaked into child env -> EnvIsolationFailed.
    let mut leaked_child_env = BTreeMap::new();
    leaked_child_env.insert(
        "KOVA_TEST_SENTINEL_INHERITED".to_owned(),
        "harmless-sentinel-value".to_owned(),
    );
    let failing_policy =
        EnvIsolationPolicy::from_sentinel_probe("KOVA_TEST_SENTINEL_INHERITED", &leaked_child_env);
    assert!(!failing_policy.is_verified());

    let mock2 = MockHerdrTransport::new();
    mock2.push_handshake("core-1", None);
    let mut mgr2 = HerdrSessionManager::new(Arc::clone(&mock2), failing_policy);
    assert!(mgr2.handshake().await.is_ready());
    let env_blocked = mgr2
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_id.clone(),
            worktree_root: wt.clone(),
            cwd: None,
            kind: SessionKind::Agent(AgentProviderSpec {
                provider: AgentProviderKind::Codex,
                template: Some("codex-verified".to_owned()),
                argv: vec!["codex".to_owned(), "--no-daemon".to_owned()],
                initial_task: None,
                verified_template: true,
            }),
            argv: Vec::new(),
            env_overrides: BTreeMap::new(),
            name: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(env_blocked, HerdrError::EnvIsolationFailed { .. }));
    assert_eq!(mock2.count_method(METHOD_TERMINAL_RUN), 0);

    // 3. Passing sentinel probe: Codex without `--no-daemon` is still blocked; with `--no-daemon` succeeds.
    let clean_child_env = BTreeMap::new();
    let verified_policy =
        EnvIsolationPolicy::from_sentinel_probe("KOVA_TEST_SENTINEL_INHERITED", &clean_child_env);
    assert!(verified_policy.is_verified());

    let mock3 = MockHerdrTransport::new();
    mock3.push_handshake("core-1", None);
    let mut mgr3 = HerdrSessionManager::new(Arc::clone(&mock3), verified_policy);
    assert!(mgr3.handshake().await.is_ready());

    let codex_no_flag = mgr3
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_id.clone(),
            worktree_root: wt.clone(),
            cwd: None,
            kind: SessionKind::Agent(AgentProviderSpec {
                provider: AgentProviderKind::Codex,
                template: Some("codex-verified".to_owned()),
                argv: vec!["codex".to_owned()],
                initial_task: None,
                verified_template: true,
            }),
            argv: Vec::new(),
            env_overrides: BTreeMap::new(),
            name: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(codex_no_flag, HerdrError::ProviderBlocked { .. }));

    // Secret-like env override is rejected even for Shell.
    let mut secret_env = BTreeMap::new();
    secret_env.insert("OPENAI_API_KEY".to_owned(), "sk-test".to_owned());
    let secret_err = mgr3
        .start_session(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: wt_id.clone(),
            worktree_root: wt.clone(),
            cwd: None,
            kind: SessionKind::Shell,
            argv: vec!["/bin/sh".to_owned()],
            env_overrides: secret_env,
            name: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(secret_err, HerdrError::EnvIsolationFailed { .. }));

    // Verified Codex with `--no-daemon` and verified env isolation succeeds.
    mock3.push_ok(json!({
        "address": "t12",
        "first_message": { "sent": true }
    }));
    let started = mgr3
        .start_session(StartSessionRequest {
            project_id,
            worktree_id: wt_id,
            worktree_root: wt,
            cwd: None,
            kind: SessionKind::Agent(AgentProviderSpec {
                provider: AgentProviderKind::Codex,
                template: Some("codex-verified".to_owned()),
                argv: vec!["codex".to_owned(), "--no-daemon".to_owned()],
                initial_task: Some("summarize repo".to_owned()),
                verified_template: true,
            }),
            argv: Vec::new(),
            env_overrides: BTreeMap::new(),
            name: Some("codex-1".to_owned()),
        })
        .await
        .expect("verified agent start");
    assert!(matches!(started.binding.kind, SessionKind::Agent(_)));
    assert!(!started.binding.first_message_unconfirmed);
    assert_eq!(mock3.count_method(METHOD_HELLO), 1);
    assert_eq!(mock3.count_method(METHOD_RPC_DISCOVER), 1);
    assert_eq!(mock3.count_method(METHOD_EVENTS_SUBSCRIBE), 0);
}
