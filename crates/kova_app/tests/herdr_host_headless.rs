//! Headless integration tests for `kova_app::herdr::HerdrHostService` (`KOVA-102`).
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::similar_names,
    reason = "integration tests assert exact async host behavior"
)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use kova_app::herdr::{HerdrCommand, HerdrEvent, HerdrHostService};
use kova_config::KovaPaths;
use kova_core::{ActiveWorkspaceContext, ProjectId, WorktreeId};
use kova_tools::herdr::{
    CoreAvailability, EnvIsolationPolicy, HerdrError, HerdrTransport, JsonRpcRequest,
    JsonRpcResponse, REQUIRED_CORE_METHODS, SessionKind, StartSessionRequest, TransportFuture,
    UnavailableTransport,
};
use serde_json::{Value, json};
use tempfile::TempDir;

struct ScriptedTransport {
    responses: Mutex<VecDeque<Value>>,
}

impl std::fmt::Debug for ScriptedTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedTransport").finish_non_exhaustive()
    }
}

impl ScriptedTransport {
    fn with_handshake() -> Arc<Self> {
        let mut responses = VecDeque::new();
        responses.push_back(json!({
            "version": "0.1.23",
            "generation": 1,
            "core_id": "core-host-test"
        }));
        let methods: Vec<Value> = REQUIRED_CORE_METHODS
            .iter()
            .map(|name| json!({ "name": name }))
            .collect();
        responses.push_back(json!({ "methods": methods }));
        Arc::new(Self {
            responses: Mutex::new(responses),
        })
    }

    fn push(&self, value: Value) {
        self.responses.lock().unwrap().push_back(value);
    }
}

impl HerdrTransport for ScriptedTransport {
    fn call(
        &self,
        request: JsonRpcRequest,
    ) -> TransportFuture<'_, Result<JsonRpcResponse, HerdrError>> {
        let next = self.responses.lock().unwrap().pop_front();
        Box::pin(async move {
            match next {
                Some(val) => Ok(JsonRpcResponse::ok(request.id, val)),
                None => Err(HerdrError::CoreUnavailable {
                    reason: "no scripted response".to_owned(),
                }),
            }
        })
    }
}

#[tokio::test]
async fn host_service_preserves_output_across_worktree_switches() {
    let temp = TempDir::new().expect("temp dir");
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .expect("paths");
    let wt_a = temp.path().join("wt_a");
    let wt_b = temp.path().join("wt_b");
    std::fs::create_dir_all(&wt_a).expect("wt_a");
    std::fs::create_dir_all(&wt_b).expect("wt_b");
    let wt_a_canon = std::fs::canonicalize(&wt_a).expect("canon a");
    let wt_b_canon = std::fs::canonicalize(&wt_b).expect("canon b");
    let project_id = ProjectId::from_root(&wt_a, &paths).expect("project id");
    let wt_a_id = WorktreeId::from_root(&wt_a, &paths).expect("wt a id");
    let wt_b_id = WorktreeId::from_root(&wt_b, &paths).expect("wt b id");

    let transport = ScriptedTransport::with_handshake();
    transport.push(json!({ "address": "t1", "name": "shell-a" }));
    transport.push(json!({
        "output": "retained output A\n",
        "next_seq": 3,
        "truncated": false,
        "finished": false
    }));

    let (host, mut events) = HerdrHostService::spawn(
        &tokio::runtime::Handle::current(),
        transport,
        EnvIsolationPolicy::default_blocked(),
    );

    host.send(HerdrCommand::Handshake).expect("send handshake");
    let evt = events.recv().await.expect("avail event");
    assert!(matches!(
        evt,
        HerdrEvent::AvailabilityChanged(CoreAvailability::Ready { .. })
    ));

    host.send(HerdrCommand::StartSession(StartSessionRequest {
        project_id: project_id.clone(),
        worktree_id: wt_a_id.clone(),
        worktree_root: wt_a.clone(),
        cwd: None,
        kind: SessionKind::Shell,
        argv: vec!["/bin/sh".to_owned()],
        env_overrides: BTreeMap::new(),
        name: Some("shell-a".to_owned()),
    }))
    .expect("start session");

    let started = match events.recv().await.expect("started event") {
        HerdrEvent::SessionStarted(Ok(snap)) => snap,
        other => panic!("expected SessionStarted(Ok), got {other:?}"),
    };
    drop(events.recv().await.expect("sessions updated"));

    host.send(HerdrCommand::ReadOutput {
        session_id: started.binding.session_id.clone(),
        max_bytes: None,
    })
    .expect("read output");
    match events.recv().await.expect("output updated") {
        HerdrEvent::OutputUpdated { output, .. } => assert_eq!(output, "retained output A\n"),
        other => panic!("expected OutputUpdated, got {other:?}"),
    }

    // Switch to worktree B, then back to A, and verify A's session still retains its output length.
    host.send(HerdrCommand::SwitchWorktree(ActiveWorkspaceContext {
        project_id: project_id.clone(),
        worktree_id: wt_b_id,
        project_root: wt_a_canon.clone(),
        worktree_root: wt_b_canon,
    }))
    .expect("switch B");
    drop(events.recv().await.expect("active B"));
    match events.recv().await.expect("sessions B") {
        HerdrEvent::SessionsUpdated { sessions, .. } => assert_eq!(sessions.len(), 0),
        other => panic!("expected empty sessions for B, got {other:?}"),
    }

    host.send(HerdrCommand::SwitchWorktree(ActiveWorkspaceContext {
        project_id,
        worktree_id: wt_a_id,
        project_root: wt_a_canon.clone(),
        worktree_root: wt_a_canon,
    }))
    .expect("switch A");
    drop(events.recv().await.expect("active A"));
    match events.recv().await.expect("sessions A") {
        HerdrEvent::SessionsUpdated { sessions, .. } => {
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].output_len, "retained output A\n".len());
        }
        other => panic!("expected sessions for A, got {other:?}"),
    }

    host.shutdown();
}

#[tokio::test]
async fn host_service_reports_explicit_unavailable_core_and_isolates_run_test_debug() {
    let transport = Arc::new(UnavailableTransport::new("hc binary not installed"));
    let (host, mut events) = HerdrHostService::spawn(
        &tokio::runtime::Handle::current(),
        transport,
        EnvIsolationPolicy::default_blocked(),
    );

    host.send(HerdrCommand::Handshake).expect("handshake");
    let evt = events.recv().await.expect("avail event");
    assert!(matches!(
        evt,
        HerdrEvent::AvailabilityChanged(CoreAvailability::Unavailable { .. })
    ));

    // Boundary guardrail: test_runs.rs and debug_sessions.rs must never register Run/Test/Debug
    // child processes as Herdr sessions.
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for rel in ["src/test_runs.rs", "src/debug_sessions.rs"] {
        let source = std::fs::read_to_string(manifest_dir.join(rel)).expect("read host source");
        assert!(
            !source.contains("HerdrHostService") && !source.contains("HerdrSessionManager"),
            "`{rel}` must remain isolated from Herdr sessions"
        );
    }

    host.shutdown();
}
