//! Headless integration tests for Crash/Debug-to-Agent handoff (`KOVA-106`) in `kova_ui`:
//! - Contextual `⌘⇧F` (`Cmd+Shift+F` / `Ctrl+Shift+F`) routing: Run/Debug -> `HandoffToAgent`,
//!   outside Run/Debug -> `FindInFiles`.
//! - Distinct `RunFailure` vs normal (non-crash) `DebugState` payload assembly and bounded log tail.
//! - Comprehensive secret redaction (env values, command args, output, DB credentials, variables)
//!   before preview and send.
//! - Preview/confirmation modal state machine (open, cancel, confirm, failure preserves modal).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests assert exact handoff, keymap, and redaction invariants"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use kova_core::{FocusContext, KeyCode, KeyStroke, Modifiers, Platform, ProjectId, WorktreeId};
use kova_ui::keymap::{DispatchContext, DispatchOutcome, KeyDispatchLayer, ShellAction};
use kova_ui::{
    AgentHandoffKeyOutcome, AgentHandoffModalModel, AgentHandoffResult, DebugStateInput,
    DebugUpdate, DebuggerModel, DebuggerStatus, FrameItem, HandoffMode, HandoffPayload,
    HandoffPayloadKind, MAX_HANDOFF_LOG_BYTES, MAX_HANDOFF_LOG_LINES, REDACTED_PLACEHOLDER,
    RunFailureInput, ThreadItem, VariableItem, bound_log_tail, redact_command_args, redact_env_map,
    redact_handoff_text,
};

fn test_paths() -> kova_config::KovaPaths {
    let base = std::env::temp_dir().join(format!("kova-106-ui-ids-{}", std::process::id()));
    kova_config::KovaPaths::from_roots(base.join("cfg"), base.join("data"), base.join("cache"))
        .unwrap()
}

fn pid(name: &str) -> ProjectId {
    let dir = std::env::temp_dir()
        .join(format!("kova-106-ui-ids-{}", std::process::id()))
        .join(name);
    std::fs::create_dir_all(&dir).unwrap();
    ProjectId::from_root(&dir, &test_paths()).unwrap()
}

fn wid(name: &str) -> WorktreeId {
    let dir = std::env::temp_dir()
        .join(format!("kova-106-ui-ids-{}", std::process::id()))
        .join(name);
    std::fs::create_dir_all(&dir).unwrap();
    WorktreeId::from_root(&dir, &test_paths()).unwrap()
}

fn base_ctx(leaf: FocusContext) -> DispatchContext {
    DispatchContext {
        leaf,
        vim_enabled: false,
        editor_read_only: false,
        sql_console_active: false,
        diff_viewer_active: false,
    }
}

#[test]
fn cmd_shift_f_routes_to_handoff_in_run_debug_context_and_find_in_files_outside() {
    let now = Instant::now();

    // macOS: Cmd+Shift+F
    let mut mac = KeyDispatchLayer::new(Platform::MacOs);
    let mac_stroke = KeyStroke::new(
        Modifiers {
            ctrl: false,
            alt: false,
            shift: true,
            meta: true,
        },
        KeyCode::Char('f'),
    );
    assert_eq!(
        mac.dispatch_with_run_debug_context(
            mac_stroke,
            base_ctx(FocusContext::ToolWindow),
            true,
            now
        ),
        DispatchOutcome::Action(ShellAction::HandoffToAgent),
        "Cmd+Shift+F inside Run/Debug context must dispatch HandoffToAgent"
    );
    assert_eq!(
        mac.dispatch_with_run_debug_context(
            mac_stroke,
            base_ctx(FocusContext::EditorText),
            false,
            now
        ),
        DispatchOutcome::Action(ShellAction::FindInFiles),
        "Cmd+Shift+F outside Run/Debug context must keep FindInFiles"
    );
    assert_eq!(
        mac.dispatch(mac_stroke, base_ctx(FocusContext::Workspace), now),
        DispatchOutcome::Action(ShellAction::FindInFiles),
        "Default dispatch preserves FindInFiles outside Run/Debug context"
    );

    // Linux: Ctrl+Shift+F
    let mut linux = KeyDispatchLayer::new(Platform::Linux);
    let linux_stroke = KeyStroke::new(
        Modifiers {
            ctrl: true,
            alt: false,
            shift: true,
            meta: false,
        },
        KeyCode::Char('f'),
    );
    assert_eq!(
        linux.dispatch_with_run_debug_context(
            linux_stroke,
            base_ctx(FocusContext::ToolWindow),
            true,
            now
        ),
        DispatchOutcome::Action(ShellAction::HandoffToAgent),
        "Ctrl+Shift+F inside Run/Debug context must dispatch HandoffToAgent on Linux"
    );
    assert_eq!(
        linux.dispatch_with_run_debug_context(
            linux_stroke,
            base_ctx(FocusContext::EditorText),
            false,
            now
        ),
        DispatchOutcome::Action(ShellAction::FindInFiles),
        "Ctrl+Shift+F outside Run/Debug context must keep FindInFiles on Linux"
    );
}

#[test]
fn run_failure_payload_bounds_log_tail_and_redacts_env_args_output_and_db_credentials() {
    let mut env = BTreeMap::new();
    env.insert("RUST_LOG".to_owned(), "info".to_owned());
    env.insert(
        "DATABASE_URL".to_owned(),
        "postgres://admin:super_secret_db_pw@db.internal:5432/orders".to_owned(),
    );
    env.insert("PGPASSWORD".to_owned(), "pg_secret_999".to_owned());
    env.insert(
        "OPENAI_API_KEY".to_owned(),
        "sk-proj-secretkey1234567890".to_owned(),
    );
    env.insert(
        "SERVICE_ENDPOINT".to_owned(),
        "https://svc:inline_pw_777@api.example.com/v1".to_owned(),
    );

    let mut log_lines: Vec<String> = (1..=120)
        .map(|i| format!("line-{i:03}: processing batch"))
        .collect();
    log_lines.push("ERROR connecting to jdbc:postgresql://user:jdbc_pw_42@localhost:5432/app?password=query_pw_88".to_owned());
    log_lines.push("Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c".to_owned());
    log_lines.push("GitHub token leaked: ghp_1234567890abcdef1234567890abcdef1234".to_owned());
    log_lines.push("AWS key: AKIAIOSFODNN7EXAMPLE".to_owned());
    log_lines.push("-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAs3cr3tkeydata\n-----END RSA PRIVATE KEY-----".to_owned());

    let input = RunFailureInput {
        project_id: pid("proj-alpha"),
        worktree_id: wid("wt-feat-106"),
        project_root: PathBuf::from("/workspace/orders"),
        worktree_root: PathBuf::from("/workspace/.kova-worktrees/orders/feat-106"),
        command_or_profile: "cargo run --profile dev".to_owned(),
        args: vec![
            "--password".to_owned(),
            "arg_pw_next_123".to_owned(),
            "--token=arg_tok_inline_456".to_owned(),
            "-Dspring.datasource.password=jvm_db_pw_789".to_owned(),
            "mysql://root:mysql_pw_321@127.0.0.1:3306/orders".to_owned(),
            "--port".to_owned(),
            "8180".to_owned(),
        ],
        exit_code: Some(101),
        signal: Some("SIGABRT".to_owned()),
        log_lines,
        port: Some(8180),
        env,
    };

    let payload = HandoffPayload::assemble_run_failure(&input);
    assert_eq!(payload.mode, HandoffMode::RunFailure);
    assert!(payload.redaction_count > 0);

    let HandoffPayloadKind::RunFailure(run_payload) = &payload.kind else {
        panic!("expected RunFailure payload kind");
    };
    assert_eq!(run_payload.exit_code, Some(101));
    assert_eq!(run_payload.signal.as_deref(), Some("SIGABRT"));
    assert_eq!(run_payload.port, Some(8180));
    assert_eq!(run_payload.project_root, PathBuf::from("/workspace/orders"));
    assert_eq!(
        run_payload.worktree_root,
        PathBuf::from("/workspace/.kova-worktrees/orders/feat-106")
    );
    assert!(run_payload.log_truncated, "125 log lines must be bounded");
    assert!(run_payload.log_tail.len() <= MAX_HANDOFF_LOG_LINES);
    assert_eq!(
        run_payload.env.get("RUST_LOG").map(String::as_str),
        Some("info")
    );
    assert_eq!(
        run_payload.env.get("DATABASE_URL").map(String::as_str),
        Some(REDACTED_PLACEHOLDER)
    );
    assert_eq!(
        run_payload.env.get("PGPASSWORD").map(String::as_str),
        Some(REDACTED_PLACEHOLDER)
    );

    // Verify zero secret leakage anywhere in the formatted prompt.
    for secret in [
        "super_secret_db_pw",
        "pg_secret_999",
        "sk-proj-secretkey1234567890",
        "inline_pw_777",
        "arg_pw_next_123",
        "arg_tok_inline_456",
        "jvm_db_pw_789",
        "mysql_pw_321",
        "jdbc_pw_42",
        "query_pw_88",
        "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
        "ghp_1234567890abcdef1234567890abcdef1234",
        "AKIAIOSFODNN7EXAMPLE",
        "MIIEowIBAAKCAQEAs3cr3tkeydata",
    ] {
        assert!(
            !payload.formatted_prompt.contains(secret),
            "secret `{secret}` must be redacted before preview/send"
        );
    }
    assert!(payload.formatted_prompt.contains("Port: `8180`"));
    assert!(
        payload
            .formatted_prompt
            .contains("code `101` (signal `SIGABRT`)")
    );
    assert!(payload.formatted_prompt.contains(REDACTED_PLACEHOLDER));
}

fn sample_suspended_debugger() -> DebuggerModel {
    let mut debugger = DebuggerModel::default();
    let sid = debugger.session_id();
    debugger.apply(
        sid,
        DebugUpdate::Status(DebuggerStatus::Suspended {
            thread_id: Some(7),
            reason: "breakpoint".to_owned(),
        }),
    );
    debugger.apply(
        sid,
        DebugUpdate::Threads(vec![ThreadItem {
            id: 7,
            name: "main".to_owned(),
        }]),
    );
    debugger.apply(
        sid,
        DebugUpdate::Stack {
            thread_id: 7,
            frames: vec![
                FrameItem {
                    id: 10,
                    name: "OrderService.createOrder".to_owned(),
                    path: Some(PathBuf::from("src/OrderService.java")),
                    line: 42,
                },
                FrameItem {
                    id: 11,
                    name: "OrderController.post".to_owned(),
                    path: Some(PathBuf::from("src/OrderController.java")),
                    line: 19,
                },
            ],
        },
    );
    debugger.apply(
        sid,
        DebugUpdate::Scopes {
            frame_id: 10,
            scopes: vec![
                VariableItem {
                    name: "orderId".to_owned(),
                    value: "\"ORD-42\"".to_owned(),
                    type_name: Some("String".to_owned()),
                    reference: 0,
                    indexed: None,
                    evaluate_name: Some("orderId".to_owned()),
                },
                VariableItem {
                    name: "dbPassword".to_owned(),
                    value: "raw_debug_secret_pw".to_owned(),
                    type_name: Some("String".to_owned()),
                    reference: 0,
                    indexed: None,
                    evaluate_name: Some("dbPassword".to_owned()),
                },
            ],
        },
    );
    debugger.toggle_variable_selection(0);
    debugger.toggle_variable_selection(1);
    debugger
}

#[test]
fn normal_debug_state_payload_uses_distinct_mode_and_carries_selected_frames_and_variables() {
    let debugger = sample_suspended_debugger();

    let wt = wid("wt-debug");
    let req = debugger
        .build_handoff_request(Some(wt.clone()))
        .expect("suspended debugger emits KOVA-104 entry request");

    let input = DebugStateInput::from_debugger_model(
        pid("proj-orders"),
        wt,
        PathBuf::from("/workspace/orders"),
        PathBuf::from("/workspace/.kova-worktrees/orders/wt-debug"),
        &debugger,
        &req,
    );
    let payload = HandoffPayload::assemble_debug_state(&input);

    assert_eq!(payload.mode, HandoffMode::DebugState);
    assert_ne!(payload.mode, HandoffMode::RunFailure);
    assert_eq!(payload.mode.badge_label(), "DEBUG STATE");

    let HandoffPayloadKind::DebugState(dbg) = &payload.kind else {
        panic!("expected DebugState payload kind");
    };
    let source_frame = dbg
        .selected_source_frame
        .as_ref()
        .expect("selected source frame must be populated");
    assert_eq!(source_frame.name, "OrderService.createOrder");
    assert_eq!(source_frame.line, 42);
    assert_eq!(dbg.selected_frames.len(), 1);
    assert_eq!(dbg.selected_variables.len(), 2);
    assert_eq!(
        dbg.selected_variables[0].value.as_deref(),
        Some("\"ORD-42\"")
    );
    assert_eq!(
        dbg.selected_variables[1].value.as_deref(),
        Some(REDACTED_PLACEHOLDER)
    );
    assert!(!payload.formatted_prompt.contains("raw_debug_secret_pw"));
    assert!(
        payload
            .formatted_prompt
            .contains("OrderService.createOrder")
    );
    assert!(payload.formatted_prompt.contains("ORD-42"));
}

#[test]
fn preview_confirmation_modal_inspects_cancels_confirms_and_surfaces_redacted_errors() {
    let payload = HandoffPayload::assemble_run_failure(&RunFailureInput {
        project_id: pid("proj-a"),
        worktree_id: wid("wt-a"),
        project_root: PathBuf::from("/p"),
        worktree_root: PathBuf::from("/p"),
        command_or_profile: "cargo test".to_owned(),
        args: Vec::new(),
        exit_code: Some(1),
        signal: None,
        log_lines: vec!["assertion failed".to_owned()],
        port: None,
        env: BTreeMap::new(),
    });

    let mut modal = AgentHandoffModalModel::new();
    assert!(!modal.is_open());

    modal.open_preview(payload.clone(), Some("Claude".to_owned()));
    assert!(modal.is_open());
    assert_eq!(modal.target_agent_label(), Some("Claude"));
    assert_eq!(
        modal.payload().map(|p| p.mode),
        Some(HandoffMode::RunFailure)
    );

    // Escape cancels without emitting command.
    assert_eq!(modal.handle_key("escape"), AgentHandoffKeyOutcome::Cancel);
    assert!(!modal.is_open());

    // Re-open and confirm with Enter.
    modal.open_preview(payload, Some("Claude".to_owned()));
    let cmd = match modal.handle_key("enter") {
        AgentHandoffKeyOutcome::Confirm(cmd) => cmd,
        other => panic!("expected Confirm outcome, got {other:?}"),
    };
    assert!(modal.is_sending());
    assert_eq!(cmd.payload.worktree_id, wid("wt-a"));

    // Delivery error keeps modal open with redacted actionable error message.
    modal.apply_result(&AgentHandoffResult {
        project_id: pid("proj-a"),
        worktree_id: wid("wt-a"),
        mode: HandoffMode::RunFailure,
        succeeded: false,
        target_session_id: None,
        message: "Herdr unavailable (token=secret_err_token)".to_owned(),
    });
    assert!(modal.is_open());
    assert!(!modal.is_sending());
    let err = modal.error_message().expect("error banner shown");
    assert!(!err.contains("secret_err_token"));
    assert!(err.contains(REDACTED_PLACEHOLDER));

    // Subsequent success closes the modal.
    modal.apply_result(&AgentHandoffResult {
        project_id: pid("proj-a"),
        worktree_id: wid("wt-a"),
        mode: HandoffMode::RunFailure,
        succeeded: true,
        target_session_id: Some("sess-1".to_owned()),
        message: "Delivered".to_owned(),
    });
    assert!(!modal.is_open());
}

#[test]
fn bound_log_tail_enforces_byte_budget_and_redaction_helpers_handle_edge_cases() {
    let big_lines: Vec<String> = (0..100)
        .map(|i| format!("line-{i}: {}", "x".repeat(400)))
        .collect();
    let (tail, truncated) =
        bound_log_tail(&big_lines, MAX_HANDOFF_LOG_LINES, MAX_HANDOFF_LOG_BYTES);
    assert!(truncated);
    let total_bytes: usize = tail.iter().map(|l| l.len() + 1).sum();
    assert!(total_bytes <= MAX_HANDOFF_LOG_BYTES);
    assert!(tail.last().unwrap().starts_with("line-99:"));

    let (clean_args, arg_redactions) = redact_command_args(&[
        "-p".to_owned(),
        "short_pw".to_owned(),
        "--api-key=secret_key_val".to_owned(),
        "--verbose".to_owned(),
    ]);
    assert_eq!(arg_redactions, 2);
    assert_eq!(
        clean_args,
        vec![
            "-p".to_owned(),
            REDACTED_PLACEHOLDER.to_owned(),
            format!("--api-key={REDACTED_PLACEHOLDER}"),
            "--verbose".to_owned(),
        ]
    );

    let mut env = BTreeMap::new();
    env.insert("MYSQL_PWD".to_owned(), "db_pw".to_owned());
    env.insert("SAFE_FLAG".to_owned(), "1".to_owned());
    let (clean_env, env_redactions) = redact_env_map(&env);
    assert_eq!(env_redactions, 1);
    assert_eq!(clean_env["MYSQL_PWD"], REDACTED_PLACEHOLDER);
    assert_eq!(clean_env["SAFE_FLAG"], "1");

    let (clean_text, text_redactions) = redact_handoff_text("DSN=user:pw@tcp(db:3306)/prod");
    assert!(text_redactions >= 1);
    assert!(!clean_text.contains("user:pw"));
}
