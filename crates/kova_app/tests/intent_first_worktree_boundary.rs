//! Headless `kova_app` boundary tests for KOVA-114:
//! - Pre-start validation in `WorktreeUiCoordinator` rejects branch collisions, unsafe symlink
//!   allowlist paths, secret env overrides, and port offset/port collisions BEFORE creating any
//!   Git worktree or mutating `WorkspaceContexts`.
//! - `inspect_project_for_add` detects stack and `main BASE`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests assert explicit invariants with panic-on-failure"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use kova_app::worktree_ui::{
    WorktreeUiCoordinator, WorktreeUiDispatchOutcome, WorktreeUiError, inspect_project_for_add,
};
use kova_config::KovaPaths;
use kova_core::{BuildSystemKind, WorkspaceContexts};
use kova_ui::{FinishActionKind, WorktreeHostCommand};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git command failed to spawn");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.name", "Kova Test"]);
    git(dir, &["config", "user.email", "kova-test@example.com"]);
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    git(dir, &["add", "Cargo.toml"]);
    git(dir, &["commit", "-m", "initial commit"]);
}

#[test]
fn inspect_project_for_add_detects_stack_and_main_base() {
    let temp = TempDir::new().unwrap();
    let repo_dir = temp.path().join("demo-service");
    init_repo(&repo_dir);

    let preview = inspect_project_for_add(&repo_dir);
    assert_eq!(preview.display_name, "demo-service");
    assert_eq!(preview.stack, BuildSystemKind::Cargo);
    assert_eq!(preview.stack_label, "Cargo");
    assert_eq!(preview.main_base_branch, "main");
    assert_eq!(preview.main_base_badge, "main BASE");
    assert!(preview.is_git_repo);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "end-to-end pre-start boundary validation and cleanup test"
)]
fn coordinator_validates_pre_start_boundaries_before_creating_worktrees() {
    let temp = TempDir::new().unwrap();
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .unwrap();
    let repo_dir = temp.path().join("app-repo");
    init_repo(&repo_dir);
    let shared_sdk = temp.path().join("shared-sdk");
    fs::create_dir_all(&shared_sdk).unwrap();

    let mut coord = WorktreeUiCoordinator::new(WorkspaceContexts::default(), paths);
    let project_id = coord.open_project(&repo_dir).unwrap();

    // 1. Valid creation with agent, symlink allowlist, env overrides, and port offset succeeds.
    let created = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: project_id.clone(),
            branch: "feat/task-one".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: Some("claude".to_owned()),
            symlink_allowlist: vec![shared_sdk.clone()],
            env_overrides: BTreeMap::from([("APP_ENV".to_owned(), "dev".to_owned())]),
            port_offset: Some(15),
            base_port: Some(8080),
        })
        .unwrap();
    let WorktreeUiDispatchOutcome::WorktreeCreated { active, .. } = created else {
        panic!("expected WorktreeCreated");
    };
    let launch_cfg = coord
        .launch_config(&project_id, &active.worktree_id)
        .expect("launch config persisted");
    assert_eq!(launch_cfg.agent_provider.as_deref(), Some("claude"));
    assert_eq!(launch_cfg.port_offset, Some(15));
    assert_eq!(launch_cfg.base_port, Some(8080));
    assert_eq!(
        launch_cfg.env_overrides.get("APP_ENV").map(String::as_str),
        Some("dev")
    );
    assert_eq!(launch_cfg.symlink_allowlist.len(), 1);
    assert_eq!(coord.used_port_offsets(&project_id), vec![15]);

    let worktree_count_before = coord
        .build_worktree_bar_snapshot(&project_id)
        .unwrap()
        .items
        .len();
    assert_eq!(worktree_count_before, 2);

    // 2. Branch collision rejected before Git mutation.
    let err_branch = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: project_id.clone(),
            branch: "feat/task-one".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: BTreeMap::new(),
            port_offset: Some(25),
            base_port: None,
        })
        .unwrap_err();
    assert!(matches!(
        err_branch,
        WorktreeUiError::PreStartValidationFailed { .. }
    ));

    // 3. Unsafe symlink allowlist (traversal or non-existent dir) rejected before Git mutation.
    let err_symlink = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: project_id.clone(),
            branch: "feat/unsafe-symlink".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: vec![PathBuf::from("/tmp/../etc")],
            env_overrides: BTreeMap::new(),
            port_offset: None,
            base_port: None,
        })
        .unwrap_err();
    assert!(matches!(
        err_symlink,
        WorktreeUiError::PreStartValidationFailed { .. }
    ));

    // 4. Secret-bearing env override rejected before Git mutation.
    let err_secret = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: project_id.clone(),
            branch: "feat/secret-env".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: BTreeMap::from([("DB_PASSWORD".to_owned(), "hunter2".to_owned())]),
            port_offset: None,
            base_port: None,
        })
        .unwrap_err();
    assert!(matches!(
        err_secret,
        WorktreeUiError::PreStartValidationFailed { .. }
    ));

    // 5. Port offset collision rejected before Git mutation.
    let err_port = coord
        .handle_command(WorktreeHostCommand::CreateTaskWorktree {
            project_id: project_id.clone(),
            branch: "feat/port-collide".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: None,
            symlink_allowlist: Vec::new(),
            env_overrides: BTreeMap::new(),
            port_offset: Some(15),
            base_port: Some(8080),
        })
        .unwrap_err();
    assert!(matches!(
        err_port,
        WorktreeUiError::PreStartValidationFailed { .. }
    ));

    // Confirm NO rejected attempt created a stray Git worktree.
    assert_eq!(
        coord
            .build_worktree_bar_snapshot(&project_id)
            .unwrap()
            .items
            .len(),
        worktree_count_before
    );

    // 6. Cleaning up the worktree frees its port offset for reuse.
    coord
        .handle_command(WorktreeHostCommand::ExecuteFinish {
            project_id: project_id.clone(),
            worktree_id: active.worktree_id,
            kind: FinishActionKind::CleanupWorktree,
            confirm_dirty: false,
        })
        .unwrap();
    assert_eq!(coord.used_port_offsets(&project_id), Vec::<u16>::new());
}
