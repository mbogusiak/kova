//! Headless integration tests for Batch Review agent handoff (`KOVA-100`):
//! verifies worktree isolation, diff range remapping, secret-safe payload delivery through
//! `WorktreeUiCoordinator` + `HerdrHostService`, and basket preservation on inactive/error sessions.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::similar_names,
    clippy::too_many_lines,
    reason = "integration tests exercise multi-step async host and boundary scenarios end-to-end"
)]

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use kova_app::herdr::{HerdrCommand, HerdrEvent, HerdrHostService};
use kova_app::worktree_ui::WorktreeUiCoordinator;
use kova_config::KovaPaths;
use kova_core::{ProjectId, WorkspaceContexts, WorktreeContextKey, WorktreeId};
use kova_tools::git::build_file_diff;
use kova_tools::herdr::{
    AgentProviderKind, AgentProviderSpec, BlockedKind, CoreIdentity, EnvIsolationPolicy,
    HerdrError, HerdrTransport, JsonRpcRequest, JsonRpcResponse, QualifiedTerminalRef,
    REQUIRED_CORE_METHODS, SendOutcome, SessionAvailability, SessionBinding, SessionId,
    SessionKind, SessionLifecycle, SessionSnapshot, StartSessionRequest, TransportFuture,
};
use kova_ui::{
    BatchReviewHandoffOutcome, BatchReviewHostCommand, BatchReviewStore,
    DEFAULT_EXCERPT_CONTEXT_LINES, DiffSide, NewReviewComment, ReviewLineRange,
    extract_diff_excerpt, format_handoff_payload,
};
use serde_json::{Value, json};
use tempfile::TempDir;

struct RecordingTransport {
    responses: Mutex<VecDeque<Value>>,
    requests: Mutex<Vec<JsonRpcRequest>>,
}

impl std::fmt::Debug for RecordingTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingTransport").finish_non_exhaustive()
    }
}

impl RecordingTransport {
    fn with_handshake() -> Arc<Self> {
        let mut responses = VecDeque::new();
        responses.push_back(json!({
            "version": "0.1.23",
            "generation": 1,
            "core_id": "core-batch-review-test"
        }));
        let methods: Vec<Value> = REQUIRED_CORE_METHODS
            .iter()
            .map(|name| json!({ "name": name }))
            .collect();
        responses.push_back(json!({ "methods": methods }));
        Arc::new(Self {
            responses: Mutex::new(responses),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn push(&self, value: Value) {
        self.responses.lock().unwrap().push_back(value);
    }

    fn recorded_requests(&self) -> Vec<JsonRpcRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HerdrTransport for RecordingTransport {
    fn call(
        &self,
        request: JsonRpcRequest,
    ) -> TransportFuture<'_, Result<JsonRpcResponse, HerdrError>> {
        self.requests.lock().unwrap().push(request.clone());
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

fn make_snapshot(
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    root: &Path,
    session_id: &str,
    kind: SessionKind,
    lifecycle: SessionLifecycle,
    availability: SessionAvailability,
) -> SessionSnapshot {
    SessionSnapshot {
        binding: SessionBinding {
            session_id: SessionId::new(session_id),
            project_id: project_id.clone(),
            worktree_id: worktree_id.clone(),
            worktree_root: root.to_path_buf(),
            expected_cwd: root.to_path_buf(),
            kind,
            terminal: QualifiedTerminalRef {
                core: CoreIdentity {
                    machine: None,
                    core_id: "core-batch-review-test".to_owned(),
                    generation: 1,
                },
                address: format!("term-{session_id}"),
            },
            name: Some(session_id.to_owned()),
            spawn_pending: false,
            first_message_unconfirmed: false,
        },
        lifecycle,
        availability,
        output_len: 0,
        pending_draft: None,
    }
}

fn agent_kind() -> SessionKind {
    SessionKind::Agent(AgentProviderSpec {
        provider: AgentProviderKind::Claude,
        template: Some("claude".to_owned()),
        argv: vec!["claude".to_owned()],
        initial_task: None,
        verified_template: true,
    })
}

#[tokio::test]
async fn handoff_delivers_all_n_redacted_comments_to_active_worktree_agent_and_isolates_others() {
    let temp = TempDir::new().expect("temp dir");
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .expect("paths");
    let main_root = temp.path().join("repo-main");
    let linked_root = temp.path().join("repo-task");
    std::fs::create_dir_all(&main_root).expect("main dir");
    std::fs::create_dir_all(&linked_root).expect("linked dir");
    let main_canon = std::fs::canonicalize(&main_root).expect("canon main");
    let linked_canon = std::fs::canonicalize(&linked_root).expect("canon linked");

    let mut contexts = WorkspaceContexts::default();
    let project_id = contexts
        .open_project(&main_canon, &paths)
        .expect("open main project");
    let main_wt_id = WorktreeId::from_root(&main_canon, &paths).expect("main wt id");
    let linked_wt_id = contexts
        .register_worktree(&project_id, &linked_canon, &paths)
        .expect("register linked");

    let transport = RecordingTransport::with_handshake();
    // Response for StartSession (terminal.run)
    transport.push(json!({
        "address": "term-agent-a",
        "name": "Claude"
    }));
    // Response for verify_send_preconditions (terminal.get)
    transport.push(json!({
        "terminal": {
            "address": "term-agent-a",
            "cwd": main_canon.to_string_lossy(),
            "finished": false,
            "status": { "state": "idle" }
        }
    }));
    // Response for terminal.send
    transport.push(json!({ "delivered": true }));

    let (herdr, mut events) = HerdrHostService::spawn(
        &tokio::runtime::Handle::current(),
        Arc::clone(&transport),
        EnvIsolationPolicy::from_sentinel_probe("KOVA_TEST_SENTINEL", &BTreeMap::new()),
    );
    herdr.send(HerdrCommand::Handshake).expect("handshake");
    let _avail = events.recv().await.expect("avail");

    herdr
        .send(HerdrCommand::StartSession(StartSessionRequest {
            project_id: project_id.clone(),
            worktree_id: main_wt_id.clone(),
            worktree_root: main_canon.clone(),
            cwd: Some(main_canon.clone()),
            kind: agent_kind(),
            argv: Vec::new(),
            env_overrides: BTreeMap::new(),
            name: Some("Claude".to_owned()),
        }))
        .expect("start agent");

    let started = match events.recv().await.expect("started") {
        HerdrEvent::SessionStarted(Ok(snap)) => snap,
        other => panic!("expected SessionStarted(Ok), got {other:?}"),
    };
    let sessions_evt = events.recv().await.expect("sessions updated");

    let mut coordinator = WorktreeUiCoordinator::new(contexts, paths);
    coordinator.set_herdr_service(herdr.clone());
    coordinator.apply_herdr_event(&sessions_evt);

    // Build comments in BOTH worktrees; only main is handed off.
    let key_main = WorktreeContextKey::new(project_id.clone(), main_wt_id.clone());
    let key_linked = WorktreeContextKey::new(project_id.clone(), linked_wt_id.clone());
    let mut store = BatchReviewStore::new();
    store.set_active_worktree(key_main.clone());

    let diff = build_file_diff(
        "fn auth() {}\nlet token = \"old\";\n",
        "fn auth() {}\nlet token = \"ghp_1234567890abcdef123456\";\nlet ok = true;\n",
    );
    let excerpt = extract_diff_excerpt(
        &diff,
        DiffSide::New,
        ReviewLineRange::new(2, 3),
        DEFAULT_EXCERPT_CONTEXT_LINES,
    );
    let _ = store
        .add_comment(
            &key_main,
            &NewReviewComment {
                path: "src/auth.rs".to_owned(),
                side: DiffSide::New,
                range: ReviewLineRange::new(2, 3),
                body: "Remove hardcoded secret api_key=my_secret_value_99".to_owned(),
                diff_excerpt: excerpt,
                hunk_index: Some(0),
            },
        )
        .expect("add 1");
    let _ = store
        .add_comment(
            &key_main,
            &NewReviewComment {
                path: "src/lib.rs".to_owned(),
                side: DiffSide::New,
                range: ReviewLineRange::single(10),
                body: "Add unit test for empty payload".to_owned(),
                diff_excerpt: "+10: pub fn parse() {}".to_owned(),
                hunk_index: Some(0),
            },
        )
        .expect("add 2");

    // Add an isolated comment in linked worktree.
    store.set_active_worktree(key_linked.clone());
    let _ = store
        .add_comment(
            &key_linked,
            &NewReviewComment {
                path: "src/other.rs".to_owned(),
                side: DiffSide::New,
                range: ReviewLineRange::single(1),
                body: "Linked worktree note must stay untouched".to_owned(),
                diff_excerpt: String::new(),
                hunk_index: None,
            },
        )
        .expect("add linked");

    // Switch back to main and format + dispatch handoff.
    store.set_active_worktree(key_main.clone());
    let payload = format_handoff_payload(
        &key_main,
        Some("main"),
        &store.state_for(&key_main).expect("main").comments,
    )
    .expect("format payload");
    assert_eq!(payload.comment_count, 2);

    let outcome = coordinator.handle_batch_review_command(BatchReviewHostCommand::HandoffToAgent {
        project_id: project_id.clone(),
        worktree_id: main_wt_id.clone(),
        preferred_session_id: Some(started.binding.session_id.clone()),
        comment_count: payload.comment_count,
        prompt: payload.prompt,
    });
    assert_eq!(
        outcome,
        BatchReviewHandoffOutcome::Delivered {
            project_id: project_id.clone(),
            worktree_id: main_wt_id.clone(),
            session_id: started.binding.session_id.clone(),
            comment_count: 2,
        }
    );

    // Wait for HerdrHostService to execute terminal.send.
    let send_evt = events.recv().await.expect("send completed");
    assert!(
        matches!(
            send_evt,
            HerdrEvent::SendCompleted {
                outcome: SendOutcome::Delivered,
                ..
            }
        ),
        "expected Delivered, got {send_evt:?}"
    );

    // Verify wire request had both comments, diff context, no `force`, and ZERO secrets.
    let recorded = transport.recorded_requests();
    let send_req = recorded
        .iter()
        .find(|r| r.method == "terminal.send")
        .expect("terminal.send called");
    let text = send_req
        .params
        .get("text")
        .and_then(Value::as_str)
        .expect("text param");
    assert!(send_req.params.get("force").is_none());
    assert!(text.contains("2 comments"));
    assert!(text.contains("src/auth.rs:L2-L3"));
    assert!(text.contains("src/lib.rs:L10"));
    assert!(text.contains("Diff context:"));
    assert!(!text.contains("ghp_1234567890abcdef123456"));
    assert!(!text.contains("my_secret_value_99"));
    assert!(!text.contains("Linked worktree note"));

    // Applying outcome clears main's basket and preserves linked's basket.
    store.apply_handoff_outcome(&outcome);
    assert_eq!(store.state_for(&key_main).expect("main").comment_count(), 0);
    assert_eq!(
        store
            .state_for(&key_linked)
            .expect("linked")
            .comment_count(),
        1
    );

    herdr.shutdown();
}

#[tokio::test]
async fn inactive_blocked_shell_or_missing_session_returns_error_without_losing_basket() {
    let temp = TempDir::new().expect("temp dir");
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .expect("paths");
    let main_root = temp.path().join("repo-main");
    let linked_root = temp.path().join("repo-linked");
    std::fs::create_dir_all(&main_root).expect("main dir");
    std::fs::create_dir_all(&linked_root).expect("linked dir");
    let main_canon = std::fs::canonicalize(&main_root).expect("canon main");
    let linked_canon = std::fs::canonicalize(&linked_root).expect("canon linked");

    let mut contexts = WorkspaceContexts::default();
    let project_id = contexts
        .open_project(&main_canon, &paths)
        .expect("open main project");
    let main_wt_id = WorktreeId::from_root(&main_canon, &paths).expect("main wt id");
    let linked_wt_id = contexts
        .register_worktree(&project_id, &linked_canon, &paths)
        .expect("register linked");

    let transport = RecordingTransport::with_handshake();
    let (herdr, _events) = HerdrHostService::spawn(
        &tokio::runtime::Handle::current(),
        transport,
        EnvIsolationPolicy::from_sentinel_probe("KOVA_TEST_SENTINEL", &BTreeMap::new()),
    );

    let mut coordinator = WorktreeUiCoordinator::new(contexts, paths);
    coordinator.set_herdr_service(herdr.clone());

    let key_main = WorktreeContextKey::new(project_id.clone(), main_wt_id.clone());
    let mut store = BatchReviewStore::new();
    store.set_active_worktree(key_main.clone());
    let _ = store
        .add_comment(
            &key_main,
            &NewReviewComment {
                path: "src/a.rs".to_owned(),
                side: DiffSide::New,
                range: ReviewLineRange::single(7),
                body: "Keep this comment safe on error".to_owned(),
                diff_excerpt: "+7: let x = 1;".to_owned(),
                hunk_index: None,
            },
        )
        .expect("add");

    let make_cmd = |store: &BatchReviewStore, preferred: Option<SessionId>| {
        let payload = format_handoff_payload(
            &key_main,
            Some("main"),
            &store.state_for(&key_main).expect("main").comments,
        )
        .expect("payload");
        BatchReviewHostCommand::HandoffToAgent {
            project_id: project_id.clone(),
            worktree_id: main_wt_id.clone(),
            preferred_session_id: preferred,
            comment_count: payload.comment_count,
            prompt: payload.prompt,
        }
    };

    // 1. No agent session at all.
    let outcome = coordinator.handle_batch_review_command(make_cmd(&store, None));
    assert!(matches!(outcome, BatchReviewHandoffOutcome::Failed { .. }));
    store.apply_handoff_outcome(&outcome);
    assert_eq!(store.state_for(&key_main).expect("main").comment_count(), 1);

    // 2. Only a Shell session exists (must NOT send batch review to Shell).
    coordinator.update_sessions(
        project_id.clone(),
        main_wt_id.clone(),
        vec![make_snapshot(
            &project_id,
            &main_wt_id,
            &main_canon,
            "shell-1",
            SessionKind::Shell,
            SessionLifecycle::Idle,
            SessionAvailability::Live,
        )],
    );
    let outcome = coordinator.handle_batch_review_command(make_cmd(&store, None));
    assert!(matches!(outcome, BatchReviewHandoffOutcome::Failed { .. }));
    store.apply_handoff_outcome(&outcome);
    assert_eq!(store.state_for(&key_main).expect("main").comment_count(), 1);

    // 3. Agent session is Finished.
    coordinator.update_sessions(
        project_id.clone(),
        main_wt_id.clone(),
        vec![make_snapshot(
            &project_id,
            &main_wt_id,
            &main_canon,
            "agent-finished",
            agent_kind(),
            SessionLifecycle::Finished,
            SessionAvailability::Live,
        )],
    );
    let outcome = coordinator.handle_batch_review_command(make_cmd(&store, None));
    match &outcome {
        BatchReviewHandoffOutcome::Failed { reason, .. } => {
            assert!(reason.contains("finished"));
        }
        other @ BatchReviewHandoffOutcome::Delivered { .. } => {
            panic!("expected Failed, got {other:?}")
        }
    }
    store.apply_handoff_outcome(&outcome);
    assert_eq!(store.state_for(&key_main).expect("main").comment_count(), 1);

    // 4. Agent session is Blocked awaiting human approval.
    coordinator.update_sessions(
        project_id.clone(),
        main_wt_id.clone(),
        vec![make_snapshot(
            &project_id,
            &main_wt_id,
            &main_canon,
            "agent-blocked",
            agent_kind(),
            SessionLifecycle::Blocked {
                kind: Some(BlockedKind::Permission),
                summary: Some("Run rm -rf?".to_owned()),
            },
            SessionAvailability::Live,
        )],
    );
    let outcome = coordinator.handle_batch_review_command(make_cmd(&store, None));
    match &outcome {
        BatchReviewHandoffOutcome::Failed { reason, .. } => {
            assert!(reason.contains("blocked"));
        }
        other @ BatchReviewHandoffOutcome::Delivered { .. } => {
            panic!("expected Failed, got {other:?}")
        }
    }
    store.apply_handoff_outcome(&outcome);
    assert_eq!(store.state_for(&key_main).expect("main").comment_count(), 1);

    // 5. Agent session is Stale / disconnected.
    coordinator.update_sessions(
        project_id.clone(),
        main_wt_id.clone(),
        vec![make_snapshot(
            &project_id,
            &main_wt_id,
            &main_canon,
            "agent-stale",
            agent_kind(),
            SessionLifecycle::Idle,
            SessionAvailability::Stale,
        )],
    );
    let outcome = coordinator.handle_batch_review_command(make_cmd(&store, None));
    assert!(matches!(outcome, BatchReviewHandoffOutcome::Failed { .. }));
    store.apply_handoff_outcome(&outcome);
    assert_eq!(store.state_for(&key_main).expect("main").comment_count(), 1);

    // 6. Live agent exists ONLY in linked worktree -> main worktree handoff must still fail!
    coordinator.update_sessions(project_id.clone(), main_wt_id.clone(), Vec::new());
    coordinator.update_sessions(
        project_id.clone(),
        linked_wt_id.clone(),
        vec![make_snapshot(
            &project_id,
            &linked_wt_id,
            &linked_canon,
            "agent-linked",
            agent_kind(),
            SessionLifecycle::Idle,
            SessionAvailability::Live,
        )],
    );
    let outcome = coordinator
        .handle_batch_review_command(make_cmd(&store, Some(SessionId::new("agent-linked"))));
    assert!(matches!(outcome, BatchReviewHandoffOutcome::Failed { .. }));
    store.apply_handoff_outcome(&outcome);
    assert_eq!(store.state_for(&key_main).expect("main").comment_count(), 1);

    herdr.shutdown();
}
